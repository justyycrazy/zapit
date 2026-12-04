//! 源连接器抽象 + 生产流程控制。
//!
//! 职责划分：
//! - `SourceConnector`：怎样获取媒体（加入组播/建立 RTSP 会话…）；
//! - `PayloadProber`：媒体是什么格式；
//! - `plan_for(descriptor)`：怎样标准化为统一 HLS。
//!
//! 实现：RtpConnector（`rtp.rs`）、RtspConnector（`rtsp.rs`）。
//!
//! 线程模型：单一生产线程（连接/探测/推送/总线轮询）；pad-added 回调在
//! 流线程内同步链接并写共享状态；Stop 经 AtomicBool 生效，管线统一拆除。

pub mod rtp;
pub mod rtsp;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::{Receiver, Sender};

use crate::ProductionError;
use crate::config::SourceConfig;
use crate::descriptor::SourceDescriptor;

/// pad 链接完成后等待管线进入 PLAYING 的窗口。
///
/// 中途加入组播/RTSP 的首个视频 buffer 通常不是 IDR：管线在 h264parse 前
/// 丢弃首个 SPS 之前的帧（见 pipeline.rs），因此等待时长 ≈ 一个 GOP。
/// IPTV 编码器最坏 GOP 典型 10s，15s = 最坏 GOP + 余量。超时报错（真坏流
/// 不无限等）。
const PLAYING_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// 观察停止标志（生产线程循环轮询）。
pub(crate) fn stop_requested(stop: &Arc<AtomicBool>) -> bool {
    stop.load(Ordering::Acquire)
}

/// HLS 输出目标（由 hls-runtime 会话提供，路径属会话目录）。
#[derive(Clone)]
pub struct HlsTarget {
    pub playlist_path: PathBuf,
    pub segment_pattern: PathBuf,
    pub spec: crate::descriptor::HlsOutputSpec,
}

impl std::fmt::Debug for HlsTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsTarget")
            .field("playlist_path", &"<redacted>")
            .field("segment_pattern", &"<redacted>")
            .field("spec", &self.spec)
            .finish()
    }
}

/// 生产事件：应用层状态机的驱动源。
#[derive(Debug)]
pub enum ProductionEvent {
    /// 正在建立源连接（组播加入 / RTSP 会话）。
    Connecting,
    /// RTSP 专用：DESCRIBE/SETUP/PLAY 协商中（RTP 路径跳过）。
    Negotiating,
    /// 已连接/PLAY 已发，等待实际 RTP 数据。
    WaitingForMedia,
    /// 收到首个数据包。
    FirstData,
    /// 容器探测确认，进入标准化管线构建。
    ProbingPayload,
    /// 编码验证完成（tsdemux caps），源描述就绪。
    DescriptorReady(SourceDescriptor),
    /// 标准化管线运行中（HLS 正在产出）。
    Running,
    /// 生产失败（错误分类见 ProductionError）。
    Failed(ProductionError),
    /// 用户请求停止后正常收敛。
    Stopped,
}

/// 生产流程句柄：事件通道 + 停止开关 + 线程收敛。
pub struct ProductionHandle {
    /// 事件接收端（应用层轮询）。
    pub events: Receiver<ProductionEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ProductionHandle {
    /// 请求停止（幂等；生产线程随后完成管线拆除并发出 `Stopped`）。
    pub fn stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
    }

    /// 生产线程是否已实际退出。
    pub fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
    }

    /// 等待生产线程退出（应在收到 Stopped/Failed 后调用）。
    pub fn join(mut self) {
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }

    /// 有界等待生产线程；超时返回 false 并分离句柄，调用方必须接受分离语义。
    pub fn join_with_timeout(self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while !self.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if self.is_finished() {
            self.join();
            true
        } else {
            false
        }
    }
}

/// 启动生产流程：连接 → 探测 → 标准化管线 → HLS 产出。
///
/// 事件经通道推送给应用层状态机；停止经 `ProductionHandle.stop()`（幂等）。
pub fn start_production(
    cfg: SourceConfig,
    hls: HlsTarget,
) -> Result<ProductionHandle, ProductionError> {
    crate::ensure_gstreamer()?;
    crate::pipeline::ensure_output_paths(&hls)?;

    let (evt_tx, evt_rx) = crossbeam_channel::unbounded::<ProductionEvent>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("media-production".into())
        .spawn(move || {
            // 兜底：线程内任何 panic 转为 Failed 事件，不让事件通道静默断开
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_production(cfg, hls, &evt_tx, &stop_thread)
            }));
            match result {
                Ok(Ok(())) => {
                    let _ = evt_tx.send(ProductionEvent::Stopped);
                }
                Ok(Err(e)) => {
                    let e = e.redacted();
                    diagnostics::diag_error!("生产流程失败: {e}");
                    let _ = evt_tx.send(ProductionEvent::Failed(e));
                }
                Err(panic) => {
                    let msg = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "未知 panic".into());
                    diagnostics::diag_error!("生产流程异常终止: {msg}");
                    let error = ProductionError::PipelineRuntime("内部错误".into());
                    let _ = evt_tx.send(ProductionEvent::Failed(error));
                }
            }
        })
        .map_err(|e| ProductionError::PipelineBuild(format!("生产线程启动失败: {e}")))?;

    Ok(ProductionHandle {
        events: evt_rx,
        stop,
        thread: Some(thread),
    })
}

fn run_production(
    cfg: SourceConfig,
    hls: HlsTarget,
    evt_tx: &Sender<ProductionEvent>,
    stop: &Arc<AtomicBool>,
) -> Result<(), ProductionError> {
    match cfg {
        SourceConfig::Rtp(rtp_cfg) => run_rtp_production(rtp_cfg, hls, evt_tx, stop),
        SourceConfig::Rtsp(rtsp_cfg) => run_rtsp_production(rtsp_cfg, hls, evt_tx, stop),
    }
}

/// RTP 组播/单播生产：连接 → 探测 → 标准化管线。
fn run_rtp_production(
    rtp_cfg: crate::config::RtpSourceConfig,
    hls: HlsTarget,
    evt_tx: &Sender<ProductionEvent>,
    stop: &Arc<AtomicBool>,
) -> Result<(), ProductionError> {
    let _ = evt_tx.send(ProductionEvent::Connecting);

    let mut conn = rtp::RtpConnector::open(&rtp_cfg, Arc::clone(stop))?;
    let buffered = match conn.connect_and_probe(evt_tx)? {
        rtp::ConnectorResult::Confirmed { buffered_packets } => buffered_packets,
        rtp::ConnectorResult::Stopped => return Ok(()),
    };

    // 探测确认的是容器级描述；编码最终由 tsdemux caps 验证（同一描述符）
    let descriptor = SourceDescriptor::h264_mp2_ts();
    let _plan = crate::plan_for(&descriptor)?;

    let mut pipe = crate::pipeline::NormalizedPipeline::build(
        &hls,
        &descriptor,
        &crate::pipeline::PipelineSource::RtpAppSrc,
    )?;
    // 动态 pad 未链接前管线停在 PAUSED 等 preroll：先请求 PLAYING，
    // 推流使 pad 链接、数据流动后再确认 is_playing()。
    pipe.prepare()?;

    let mut pads_started: Option<std::time::Instant> = None;
    let mut descriptor_sent = false;
    let mut running_sent = false;
    let mut playing_deadline: Option<std::time::Instant> = None;

    // 重放缓存 + 实时接收；每包顺带查询 pad 链接状态与总线（pad 链接
    // 本身在 demux 流线程的 pad-added 回调内同步完成）
    let stream_result = conn.replay_and_stream(
        buffered,
        |pkt| {
            pipe.push_packet(pkt)?;
            let complete = pipe.poll_link_state()?;
            if complete && !descriptor_sent {
                descriptor_sent = true;
                // 音频编码以 tsdemux caps 现场确认为准（hint 可能是 MP2，
                // 实际为 AAC-in-TS 的流经此修正）
                let mut confirmed = descriptor.clone();
                if let Some(audio) = pipe.confirmed_ts_audio() {
                    confirmed.audio = audio;
                }
                let _ = evt_tx.send(ProductionEvent::DescriptorReady(confirmed));
                playing_deadline = Some(std::time::Instant::now() + PLAYING_WAIT);
            }
            if !descriptor_sent {
                let started = pads_started.get_or_insert(std::time::Instant::now());
                if crate::pipeline::NormalizedPipeline::pads_deadline_reached(*started) {
                    return Err(ProductionError::MissingStreams);
                }
            } else if !running_sent {
                if pipe.is_playing() {
                    running_sent = true;
                    let _ = evt_tx.send(ProductionEvent::Running);
                } else if let Some(dl) = playing_deadline
                    && std::time::Instant::now() > dl
                {
                    return Err(ProductionError::PipelineRuntime("媒体流启动超时".into()));
                }
            }
            pipe.poll_bus()?;
            Ok(())
        },
        || {
            pipe.poll_bus()?;
            Ok(())
        },
    );

    // 无论成功/失败/停止，先拆管线再收敛（避免停止死锁）
    pipe.shutdown();
    stream_result
}

/// RTSP 单播生产：rtspsrc 会话 → tsdemux → 标准化（与 RTP 共同尾部）。
///
/// 事件映射：Connecting → Negotiating（DESCRIBE/SETUP/PLAY）
/// → WaitingForMedia（PLAY 已发，等待 RTP）→ DescriptorReady → Running。
/// PLAY 成功不视为媒体就绪：无数据经 rtspsrc timeout 与本地兜底双保险。
fn run_rtsp_production(
    rtsp_cfg: crate::config::RtspSourceConfig,
    hls: HlsTarget,
    evt_tx: &Sender<ProductionEvent>,
    stop: &Arc<AtomicBool>,
) -> Result<(), ProductionError> {
    let _ = evt_tx.send(ProductionEvent::Connecting);
    diagnostics::diag_info!("RTSP 连接: {}", rtsp_cfg.display());

    // 形态判定推迟到动态 pad 链接完成（TS 或 ES 由 SDP/负载决定）；
    // 描述符由实际形态派生，plan_for 做最终规格校验。
    let pipeline_descriptor = SourceDescriptor::h264_mp2_ts(); // tsdemux 回调的验证 hint
    let mut pipe = crate::pipeline::NormalizedPipeline::build(
        &hls,
        &pipeline_descriptor,
        &crate::pipeline::PipelineSource::Rtsp(rtsp_cfg.clone()),
    )?;
    let _ = evt_tx.send(ProductionEvent::Negotiating);
    pipe.prepare()?;
    // PLAY 已发出：等待实际 RTP 数据（显式区分于协商阶段）
    let _ = evt_tx.send(ProductionEvent::WaitingForMedia);

    let media_timeout = rtsp_cfg.media_timeout;
    let mut pads_started: Option<std::time::Instant> = None;
    let mut descriptor_sent = false;
    let mut running_sent = false;
    let mut playing_deadline: Option<std::time::Instant> = None;

    let poll_result = (|| -> Result<(), ProductionError> {
        loop {
            if crate::source::stop_requested(stop) {
                return Ok(());
            }
            let complete = pipe.poll_link_state()?;
            if complete && !descriptor_sent {
                descriptor_sent = true;
                // 形态决定描述符（TS: H264+MP2/AAC；ES: H264+AAC），plan_for 校验规格；
                // TS 的音频编码以 tsdemux caps 现场确认为准
                let shape = pipe.completed_shape()?;
                let mut descriptor = shape.descriptor();
                if shape == crate::pipeline::MediaShape::MpegTsInRtp
                    && let Some(audio) = pipe.confirmed_ts_audio()
                {
                    descriptor.audio = audio;
                }
                let _plan = crate::plan_for(&descriptor)?;
                let _ = evt_tx.send(ProductionEvent::DescriptorReady(descriptor.clone()));
                playing_deadline = Some(std::time::Instant::now() + PLAYING_WAIT);
            }
            if !descriptor_sent {
                // 无媒体兜底：pad 未出现（first_pad_seen=false）→ PLAY 无 RTP；
                // pad 出现但不齐（部分流）→ 缺少必要流信息
                let started = pads_started.get_or_insert(std::time::Instant::now());
                if crate::pipeline::NormalizedPipeline::pads_deadline_reached(*started) {
                    return if pipe.first_pad_seen() {
                        Err(ProductionError::MissingStreams)
                    } else {
                        Err(ProductionError::PlayNoMedia(
                            media_timeout.as_secs().max(15),
                        ))
                    };
                }
            } else if !running_sent {
                if pipe.is_playing() {
                    running_sent = true;
                    let _ = evt_tx.send(ProductionEvent::Running);
                } else if let Some(dl) = playing_deadline
                    && std::time::Instant::now() > dl
                {
                    return Err(ProductionError::PipelineRuntime("媒体流启动超时".into()));
                }
            }
            if running_sent && pipe.media_idle() > media_timeout {
                return Err(ProductionError::RtspTimeout(format!(
                    "超过 {}s 未收到 RTP 媒体数据",
                    media_timeout.as_secs().max(1)
                )));
            }
            pipe.poll_bus_rtsp(descriptor_sent, media_timeout)?;
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    })();

    // 拆除管线（rtspsrc 经 set_state(NULL) 发送 TEARDOWN）
    pipe.shutdown();
    // 出站错误统一脱敏（rtspsrc 调试文本可能含完整 location）
    poll_result.map_err(ProductionError::redacted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_target_debug_redacts_paths() {
        let target = HlsTarget {
            playlist_path: PathBuf::from(r"C:\Users\private\session\index.m3u8"),
            segment_pattern: PathBuf::from(r"C:\Users\private\session\seg%05d.ts"),
            spec: crate::descriptor::HlsOutputSpec::default(),
        };
        let debug = format!("{target:?}");
        assert!(!debug.contains("private"));
        assert!(!debug.contains("index.m3u8"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn join_with_timeout_does_not_wait_for_stuck_thread() {
        let (_events, receiver) = crossbeam_channel::unbounded();
        let handle = ProductionHandle {
            events: receiver,
            stop: Arc::new(AtomicBool::new(false)),
            thread: Some(
                std::thread::Builder::new()
                    .name("join-timeout-test".into())
                    .spawn(|| std::thread::sleep(std::time::Duration::from_secs(2)))
                    .expect("创建测试线程"),
            ),
        };
        let started = std::time::Instant::now();
        assert!(!handle.join_with_timeout(std::time::Duration::from_millis(20)));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn join_with_timeout_joins_finished_thread() {
        let (_events, receiver) = crossbeam_channel::unbounded();
        let handle = ProductionHandle {
            events: receiver,
            stop: Arc::new(AtomicBool::new(false)),
            thread: Some(std::thread::spawn(|| {})),
        };
        assert!(handle.join_with_timeout(std::time::Duration::from_secs(1)));
    }
}
