//! 源连接器抽象（PLAN.md §5 第一层）+ 生产流程控制。
//!
//! 职责划分：
//! - `SourceConnector`：怎样获取媒体（加入组播/建立 RTSP 会话…）；
//! - `PayloadProber`：媒体是什么格式；
//! - `plan_for(descriptor)`：怎样标准化为统一 HLS。
//!
//! 阶段 2 实现 RtpConnector（`rtp.rs`）；阶段 3 增加 RtspConnector。
//!
//! 线程模型：单一生产线程（连接/探测/推送/总线轮询），pad-added 回调
//! 仅经 channel 转交线程处理；Stop 经 AtomicBool 生效，管线拆除带超时。

pub mod rtp;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crossbeam_channel::{Receiver, Sender};

use crate::ProductionError;
use crate::config::SourceConfig;
use crate::descriptor::SourceDescriptor;

/// HLS 输出目标（由 hls-runtime 会话提供，路径属会话目录）。
#[derive(Debug, Clone)]
pub struct HlsTarget {
    pub playlist_path: PathBuf,
    pub segment_pattern: PathBuf,
    pub spec: crate::descriptor::HlsOutputSpec,
}

/// 生产事件：应用层状态机的驱动源。
#[derive(Debug)]
pub enum ProductionEvent {
    /// 正在建立源连接（组播加入 / RTSP 会话）。
    Connecting,
    /// 已连接，等待首个 RTP 数据。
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

    /// 等待生产线程退出（应在收到 Stopped/Failed 后调用）。
    pub fn join(mut self) {
        if let Some(h) = self.thread.take() {
            let _ = h.join();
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
                    tracing::error!("生产流程失败: {e}");
                    let _ = evt_tx.send(ProductionEvent::Failed(e));
                }
                Err(panic) => {
                    let msg = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "未知 panic".into());
                    tracing::error!("生产流程异常终止: {msg}");
                    let _ = evt_tx.send(ProductionEvent::Failed(
                        ProductionError::PipelineRuntime(format!("内部异常: {msg}")),
                    ));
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
    let SourceConfig::Rtp(rtp_cfg) = cfg;
    let _ = evt_tx.send(ProductionEvent::Connecting);

    let mut conn = rtp::RtpConnector::open(&rtp_cfg, Arc::clone(stop))?;
    let buffered = match conn.connect_and_probe(evt_tx)? {
        rtp::ConnectorResult::Confirmed { buffered_packets } => buffered_packets,
        rtp::ConnectorResult::Stopped => return Ok(()),
    };

    // 探测确认的是容器级描述；编码最终由 tsdemux caps 验证（同一描述符）
    let descriptor = SourceDescriptor::h264_mp2_ts();
    let _plan = crate::plan_for(&descriptor)?;

    let mut pipe = crate::pipeline::NormalizedPipeline::build(&hls, &descriptor)?;
    // 动态 pad 未链接前管线停在 PAUSED 等 preroll：先请求 PLAYING，
    // 推流使 pad 链接、数据流动后再确认 is_playing()。
    pipe.prepare()?;

    let mut pads_started: Option<std::time::Instant> = None;
    let mut descriptor_sent = false;
    let mut running_sent = false;
    let mut playing_deadline: Option<std::time::Instant> = None;

    // 重放缓存 + 实时接收；每包顺带查询 pad 链接状态与总线（pad 链接
    // 本身在 demux 流线程的 pad-added 回调内同步完成）
    let stream_result = conn.replay_and_stream(buffered, |pkt| {
        pipe.push_packet(pkt)?;
        let complete = pipe.poll_link_state()?;
        if complete && !descriptor_sent {
            descriptor_sent = true;
            let _ = evt_tx.send(ProductionEvent::DescriptorReady(descriptor.clone()));
            playing_deadline =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(10));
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
            } else if let Some(dl) = playing_deadline {
                if std::time::Instant::now() > dl {
                    return Err(ProductionError::PipelineRuntime(
                        "pad 链接后等待 PLAYING 超时 (10s)".into(),
                    ));
                }
            }
        }
        pipe.poll_bus()?;
        Ok(())
    });

    // 无论成功/失败/停止，先拆管线再收敛（避免停止死锁）
    pipe.shutdown();
    stream_result
}
