//! RtpConnector：组播加入/退出、RTP 接收、预探测缓存与重放、超时与停止。

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use socket2::{Domain, Protocol, Socket, Type};

use crate::ProductionEvent;
use crate::config::RtpSourceConfig;
use crate::error::ProductionError;
use crate::probe::{PayloadProber, ProbeOutcome, RtpMpegTsProber};

/// 接收循环的单次读取超时（用于周期性检查停止标志）。
const RECV_TICK: Duration = Duration::from_millis(200);
/// 预探测缓存上限（包数；512 包 ≈ 700KB，重放窗口约 0.5–2s）。
const PREPROBE_MAX_PACKETS: usize = 512;

/// RTP 连接器：持有 socket 与探测状态，驱动“接收 → 探测 → 重放”循环。
pub struct RtpConnector {
    socket: UdpSocket,
    cfg: RtpSourceConfig,
    stop: Arc<AtomicBool>,
    prober: RtpMpegTsProber,
    buffer: Vec<Vec<u8>>,
    /// 连接建立时刻（首包超时基准）。
    opened_at: Instant,
}

impl RtpConnector {
    /// 绑定端口并加入组播（组播地址时）。
    pub fn open(cfg: &RtpSourceConfig, stop: Arc<AtomicBool>) -> Result<Self, ProductionError> {
        let socket = bind_socket(cfg)?;
        if cfg.is_multicast() {
            join_multicast(&socket, cfg)?;
        }
        Ok(Self {
            socket,
            cfg: cfg.clone(),
            stop,
            prober: RtpMpegTsProber::with_payload_mode(cfg.payload_mode),
            buffer: Vec::with_capacity(64),
            opened_at: Instant::now(),
        })
    }

    /// 连接/探测主循环：
    /// - 首包前事件 `WaitingForMedia`，超时 → `ReceiveTimeout`；
    /// - 首包 → `FirstData`；探测确认 → `ProbingPayload` + `ConnectorOutput`；
    /// - 拒绝 → `Failed`。返回缓存供管线重放。
    pub fn connect_and_probe(
        &mut self,
        events: &Sender<ProductionEvent>,
    ) -> Result<ConnectorResult, ProductionError> {
        events.send(ProductionEvent::WaitingForMedia).map_err(|_| {
            diagnostics::diag_error!("RTP 事件通道关闭");
            ProductionError::PipelineRuntime("内部错误".into())
        })?;

        let mut first_at: Option<Instant> = None;
        let mut buf = [0u8; 65536];
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Ok(ConnectorResult::Stopped);
            }
            match self.socket.recv_from(&mut buf) {
                Ok((n, _from)) => {
                    if first_at.is_none() {
                        first_at = Some(Instant::now());
                        let _ = events.send(ProductionEvent::FirstData);
                    }
                    let packet = buf[..n].to_vec();
                    match self.prober.observe(&packet) {
                        ProbeOutcome::Undecided => {
                            self.buffer.push(packet);
                            if self.buffer.len() > PREPROBE_MAX_PACKETS {
                                self.buffer.remove(0);
                            }
                        }
                        ProbeOutcome::Confirmed => {
                            let _ = events.send(ProductionEvent::ProbingPayload);
                            self.buffer.push(packet);
                            return Ok(ConnectorResult::Confirmed {
                                buffered_packets: std::mem::take(&mut self.buffer),
                            });
                        }
                        ProbeOutcome::Rejected(e) => {
                            self.buffer.clear();
                            return Err(e);
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // 首包超时判定
                    if first_at.is_none() {
                        // 未收到任何数据：从 open 起等待 cfg.receive_timeout
                        // （首包前的超时由 deadline_elapsed 按 opened_at 判定）
                        if self.deadline_elapsed() {
                            return Err(ProductionError::ReceiveTimeout(
                                self.cfg.receive_timeout.as_secs().max(1),
                            ));
                        }
                    } else {
                        // 已有数据但探测未决：给一个宽松的探测超时（30s 无结论视为失败）
                        if first_at.is_some_and(|t| t.elapsed() > Duration::from_secs(30)) {
                            return Err(ProductionError::TsStructureInvalid(256));
                        }
                    }
                }
                Err(e) => {
                    // WSAECONNRESET 等网络错误：单播对端不可达时可能发生，忽略继续
                    diagnostics::diag_debug!("UDP recv 错误（忽略）: {e}");
                }
            }
        }
    }

    /// 进入重放/实时推送模式：把缓存包回放给 `push`，随后持续接收实时包。
    /// 返回 Err 表示运行期错误；Ok(()) 仅在 stop 时返回。
    pub fn replay_and_stream(
        &mut self,
        buffered: Vec<Vec<u8>>,
        mut push: impl FnMut(&[u8]) -> Result<(), ProductionError>,
        mut idle: impl FnMut() -> Result<(), ProductionError>,
    ) -> Result<(), ProductionError> {
        for pkt in &buffered {
            if self.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            push(pkt)?;
        }
        let mut last_packet = Instant::now();
        let mut buf = [0u8; 65536];
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            match self.socket.recv_from(&mut buf) {
                Ok((n, _)) => {
                    last_packet = Instant::now();
                    push(&buf[..n])?;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    idle()?;
                }
                Err(e) => {
                    diagnostics::diag_debug!("UDP recv 错误（忽略）: {e}");
                    idle()?;
                }
            }
            if last_packet.elapsed() >= self.cfg.media_timeout {
                return Err(ProductionError::ReceiveTimeout(
                    self.cfg.media_timeout.as_secs().max(1),
                ));
            }
        }
    }

    fn deadline_elapsed(&self) -> bool {
        // open() 起等待超过 receive_timeout 仍无首包 → 超时
        self.opened_at.elapsed() >= self.cfg.receive_timeout
    }
}

pub enum ConnectorResult {
    /// 探测确认：返回预探测缓存。
    Confirmed { buffered_packets: Vec<Vec<u8>> },
    /// 用户请求停止。
    Stopped,
}

/// 绑定接收 socket。
///
/// 端口复用（SO_REUSEADDR）由 `reuse_addr` 决定：组播默认开启——同机多个
/// 接收者（如两个实例同看一组）可绑同一端口，各自收到完整数据；单播默认
/// 关闭——同端口已有接收者时绑定立即失败，而不是两边都"正常"却只有一边
/// 收到数据（单播只会投递给其中一个接收者）。std 在 Windows 上不提供
/// 这个选项，故经 socket2 创建 socket。
fn bind_socket(cfg: &RtpSourceConfig) -> Result<UdpSocket, ProductionError> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| ProductionError::UdpBind(e.to_string()))?;
    if cfg.reuse_addr {
        socket
            .set_reuse_address(true)
            .map_err(|e| ProductionError::UdpBind(e.to_string()))?;
    }
    let bind_ip = match cfg.addr.ip() {
        std::net::IpAddr::V4(_) if cfg.is_multicast() => Ipv4Addr::UNSPECIFIED,
        std::net::IpAddr::V4(addr) => addr,
        std::net::IpAddr::V6(_) => {
            return Err(ProductionError::InvalidConfig(
                "RTP 当前仅支持 IPv4 地址".into(),
            ));
        }
    };
    let bind_addr = SocketAddr::new(bind_ip.into(), cfg.addr.port());
    socket
        .bind(&bind_addr.into())
        .map_err(|e| ProductionError::UdpBind(e.to_string()))?;
    socket
        .set_read_timeout(Some(RECV_TICK))
        .map_err(|e| ProductionError::UdpBind(e.to_string()))?;
    Ok(socket.into())
}

/// 加入组播组（可选指定本地接口）。
fn join_multicast(socket: &UdpSocket, cfg: &RtpSourceConfig) -> Result<(), ProductionError> {
    let group = match cfg.addr.ip() {
        std::net::IpAddr::V4(v4) => v4,
        std::net::IpAddr::V6(_) => {
            return Err(ProductionError::InvalidConfig(
                "组播仅支持 IPv4（IPv6 属后续扩展）".into(),
            ));
        }
    };
    let iface: Ipv4Addr = match cfg.interface {
        Some(IpAddr::V4(v4)) => v4,
        Some(other) => {
            return Err(ProductionError::InvalidConfig(format!(
                "组播接口需为 IPv4 地址: {other}"
            )));
        }
        None => Ipv4Addr::UNSPECIFIED, // 任意接口（系统默认路由）
    };
    socket
        .join_multicast_v4(&group, &iface)
        .map_err(|e| ProductionError::MulticastJoin(format!("{e}")))?;
    // 本机回环接收（模拟源同机发送时必需）
    let _ = socket.set_multicast_loop_v4(true);
    diagnostics::diag_info!(
        "已加入组播 {group}:{port}（接口 {iface}）",
        port = cfg.addr.port()
    );
    Ok(())
}

use std::net::IpAddr;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PayloadMode;

    fn cfg(addr: &str, reuse_addr: bool) -> RtpSourceConfig {
        RtpSourceConfig {
            addr: addr.parse().expect("合法地址"),
            interface: None,
            payload_mode: PayloadMode::Auto,
            receive_timeout: Duration::from_secs(10),
            media_timeout: Duration::from_secs(12),
            reuse_addr,
        }
    }

    /// 首个接收者绑端口 0 由系统分配，避免与其他测试进程抢固定端口；
    /// 返回 (首个接收者, 同端口同复用设置的第二个配置)。
    fn first_receiver(reuse_addr: bool) -> (UdpSocket, RtpSourceConfig) {
        let first = bind_socket(&cfg("0.0.0.0:0", reuse_addr)).expect("首个接收者绑定");
        let port = first.local_addr().expect("本地地址").port();
        (first, cfg(&format!("239.255.42.42:{port}"), reuse_addr))
    }

    #[test]
    fn reuse_lets_two_receivers_bind_same_port() {
        let (_first, second) = first_receiver(true);
        assert!(
            bind_socket(&second).is_ok(),
            "复用时第二个接收者应能绑定同一端口"
        );
    }

    #[test]
    fn no_reuse_rejects_second_receiver_on_same_port() {
        let (_first, second) = first_receiver(false);
        match bind_socket(&second) {
            Err(ProductionError::UdpBind(_)) => {}
            other => panic!("不复用时第二个接收者应绑定失败，实际: {other:?}"),
        }
    }

    #[test]
    fn streaming_times_out_when_packets_stop() {
        let mut config = cfg("127.0.0.1:0", false);
        config.media_timeout = Duration::from_millis(100);
        let mut connector =
            RtpConnector::open(&config, Arc::new(AtomicBool::new(false))).expect("打开 RTP 接收器");
        let result = connector.replay_and_stream(Vec::new(), |_| Ok(()), || Ok(()));
        assert!(matches!(result, Err(ProductionError::ReceiveTimeout(_))));
    }
}
