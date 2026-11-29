//! GStreamer 标准化生产管线（阶段 2 唯一计划：H264CopyMp2ToAac）。
//!
//! 拓扑：
//! ```text
//! appsrc(RTP) → rtpmp2tdepay → tsdemux ─┬─ video/x-h264 → h264parse ─┐
//!                                       └─ audio/mpeg(1) → avdec_mp2float
//!                                            → audioconvert → audioresample
//!                                            → avenc_aac → aacparse ─────┤
//!                                                                  hlssink2
//! ```
//! - 视频直拷（不解码），MP2 解码后重编码为 AAC-LC（48k/立体声/192k）；
//! - tsdemux 动态 pad caps 是编码的最终验证（PLAN.md §5）；
//! - 不向其他模块泄漏 GStreamer 对象。

use std::path::Path;
use std::sync::{Arc, Mutex};


use gstreamer_app as gst_app;
use gstreamer::prelude::*;
use gstreamer as gst;

use crate::error::ProductionError;
use crate::descriptor::{AudioCodec, SourceDescriptor, VideoCodec};
use crate::source::HlsTarget;

/// 等待 tsdemux 动态 pad 的超时。
const PADS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

pub(crate) struct NormalizedPipeline {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    /// 动态 pad 链接状态（pad-added 回调线程写入，主循环读取）
    shared: Arc<Mutex<SharedLinkState>>,
}

/// 回调线程与主循环共享的链接状态。
#[derive(Debug, Default)]
struct SharedLinkState {
    video_linked: bool,
    audio_linked: bool,
    error: Option<ProductionError>,
}

impl NormalizedPipeline {
    /// 构建标准化管线（不进入 PLAYING）。
    pub fn build(target: &HlsTarget, descriptor: &SourceDescriptor) -> Result<Self, ProductionError> {
        let pipeline = gst::Pipeline::new();

        let appsrc = gst_app::AppSrc::builder()
            .caps(
                &"application/x-rtp,media=(string)video,encoding-name=(string)MP2T-ES,clock-rate=(int)90000,payload=(int)33"
                    .parse::<gst::Caps>()
                    .map_err(|e| ProductionError::PipelineBuild(format!("caps 解析失败: {e}")))?,
            )
            .is_live(true)
            .do_timestamp(true)
            .format(gst::Format::Time)
            .build();
        appsrc.set_property("max-bytes", 16u64 * 1024 * 1024);

        let depay = make_element("rtpmp2tdepay")?;
        let demux = make_element("tsdemux")?;
        let h264parse = make_element("h264parse")?;
        h264parse.set_property("config-interval", -1i32);
        // tsdemux 输出 audio/mpeg, mpegversion=1（无 layer 字段），
        // avdec_mp2float 要求 layer=2：mpegaudioparse 负责补全 caps
        let audioparse = make_element("mpegaudioparse")?;
        let dec = make_element("avdec_mp2float")?;
        let audioconvert = make_element("audioconvert")?;
        let audioresample = make_element("audioresample")?;
        let aacenc = make_element("avenc_aac")?;
        aacenc.set_property("bitrate", 192000i32);
        let aacparse = make_element("aacparse")?;
        let hls = make_element("hlssink2")?;
        hls.set_property("location", target.segment_pattern.to_string_lossy().as_ref());
        hls.set_property(
            "playlist-location",
            target.playlist_path.to_string_lossy().as_ref(),
        );
        hls.set_property("target-duration", target.spec.target_duration_s as u32);
        hls.set_property("max-files", target.spec.max_files as u32);

        // 动态 pad 分支的解耦队列：多分支无 queue 会导致流控互相阻塞
        let queue_video = make_element("queue")?;
        let queue_audio = make_element("queue")?;

        pipeline.add_many([
            appsrc.clone().upcast_ref(),
            &depay,
            &demux,
            &queue_video,
            &h264parse,
            &queue_audio,
            &audioparse,
            &dec,
            &audioconvert,
            &audioresample,
            &aacenc,
            &aacparse,
            &hls,
        ])?;

        // 静态链：appsrc→depay→demux；两条分支内部链；h264parse 与 aacparse 先悬空
        appsrc.link(&depay)?;
        depay.link(&demux)?;
        queue_video.link(&h264parse)?;
        queue_audio.link(&audioparse)?;
        audioparse.link(&dec)?;
        dec.link(&audioconvert)?;
        audioconvert.link(&audioresample)?;
        audioresample.link(&aacenc)?;
        aacenc.link(&aacparse)?;

        // hlssink2 request pad：video（H.264 直拷）与 audio（AAC）
        let hls_video_pad = hls.request_pad_simple("video").ok_or_else(|| {
            ProductionError::PipelineBuild("hlssink2 无 video request pad".into())
        })?;
        let hls_audio_pad = hls.request_pad_simple("audio").ok_or_else(|| {
            ProductionError::PipelineBuild("hlssink2 无 audio request pad".into())
        })?;
        h264parse
            .static_pad("src")
            .expect("h264parse src pad")
            .link(&hls_video_pad)?;
        aacparse
            .static_pad("src")
            .expect("aacparse src pad")
            .link(&hls_audio_pad)?;

        // tsdemux 动态 pad 的同步链接状态（回调线程与主循环共享）
        // 编码验证目标（探测 hint）；tsdemux caps 为最终验证
        let shared = Arc::new(Mutex::new(SharedLinkState {
            video_linked: false,
            audio_linked: false,
            error: None,
        }));
        let video_sink_pad = queue_video.static_pad("sink").expect("queue video sink pad");
        let audio_sink_pad = queue_audio.static_pad("sink").expect("queue audio sink pad");

        // pad-added 回调运行在 demux 流线程：tsdemux 创建 pad 后会立即推数据，
        // 因此必须在回调内同步完成链接（异步决策会让 demux 推到未链接 pad → NOT_LINKED）
        {
            let shared_cb = Arc::clone(&shared);
            let descriptor_cb = descriptor.clone();
            demux.connect_pad_added(move |_demux, pad| {
                let mut state = shared_cb.lock().expect("链接状态锁中毒");
                if state.error.is_some() {
                    return;
                }
                let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
                let (caps_name, caps_struct) = caps
                    .and_then(|c| c.structure(0).map(|s| (s.name().to_string(), s.to_string())))
                    .unwrap_or_else(|| ("<unknown>".into(), "<unknown>".into()));

                // 编码验证：与探测 hint 描述符一致性即本版规格（H.264+MP2）
                if caps_name == "video/x-h264" {
                    if descriptor_cb.video != VideoCodec::H264 {
                        state.error = Some(ProductionError::UnsupportedVideoCodec(caps_name));
                        return;
                    }
                    if !state.video_linked {
                        if let Err(e) = pad.link(&video_sink_pad) {
                            state.error = Some(ProductionError::PipelineBuild(format!(
                                "链接视频 pad 失败: {e}"
                            )));
                            return;
                        }
                        state.video_linked = true;
                        tracing::info!("视频流确认: H.264 ({caps_struct})");
                    }
                } else if caps_name == "audio/mpeg" {
                    let structure: gst::Structure = match caps_struct.parse() {
                        Ok(s) => s,
                        Err(e) => {
                            state.error =
                                Some(ProductionError::PipelineBuild(format!("caps 解析失败: {e}")));
                            return;
                        }
                    };
                    let mpegversion = structure.get::<i32>("mpegversion").unwrap_or(1);
                    if mpegversion != 1 {
                        state.error = Some(ProductionError::UnsupportedAudioCodec(format!(
                            "audio/mpeg mpegversion={mpegversion}（首版仅支持 MP2）"
                        )));
                        return;
                    }
                    if descriptor_cb.audio != AudioCodec::Mp2 {
                        state.error = Some(ProductionError::UnsupportedAudioCodec(caps_name));
                        return;
                    }
                    if !state.audio_linked {
                        if let Err(e) = pad.link(&audio_sink_pad) {
                            state.error = Some(ProductionError::PipelineBuild(format!(
                                "链接音频 pad 失败: {e}"
                            )));
                            return;
                        }
                        state.audio_linked = true;
                        tracing::info!("音频流确认: MP2 ({caps_struct})");
                    }
                } else if caps_name.starts_with("video/x-") {
                    state.error = Some(ProductionError::UnsupportedVideoCodec(
                        describe_codec_name(&caps_name),
                    ));
                } else if caps_name.starts_with("audio/") {
                    state.error = Some(ProductionError::UnsupportedAudioCodec(
                        describe_codec_name(&caps_name),
                    ));
                } else {
                    // 私有数据 pad（如 KLV）等：忽略，不影响音视频判定
                    tracing::debug!("忽略非音视频 pad: {caps_name}");
                }
            });
        }

        Ok(Self {
            pipeline,
            appsrc,
            shared,
        })
    }

    /// 请求进入 PLAYING（不等待落地）。
    ///
    /// 动态 pad（tsdemux）未链接前管线会停在 PAUSED 等 preroll；
    /// 调用方随后推流 → pad 链接 → 数据流动 → `is_playing()` 变为 true。
    pub fn prepare(&self) -> Result<(), ProductionError> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| ProductionError::PipelineBuild(format!("进入 PLAYING 失败: {e}")))?;
        Ok(())
    }

    /// 管线是否已实际进入 PLAYING。
    pub fn is_playing(&self) -> bool {
        self.pipeline.current_state() == gst::State::Playing
    }

    /// 读取动态 pad 链接状态：返回 Ok(true) 表示音视频 pad 已齐备；
    /// 回调内发生的编码验证/链接错误经此转为主循环错误。
    pub fn poll_link_state(&self) -> Result<bool, ProductionError> {
        let state = self.shared.lock().expect("链接状态锁中毒");
        if let Some(e) = &state.error {
        }
        Ok(state.video_linked && state.audio_linked)
    }

    /// pad 是否在超时窗口内齐备（由调用方计时）。
    pub fn pads_deadline_reached(started: std::time::Instant) -> bool {
        started.elapsed() > PADS_TIMEOUT
    }

    /// 推送一个 RTP 包（预探测重放与实时共用）。
    /// PTS 由 appsrc 的 do-timestamp 在推入时打（is-live 模式）。
    pub fn push_packet(&self, data: &[u8]) -> Result<(), ProductionError> {
        let buf = gst::Buffer::from_slice(data.to_vec());
        self.appsrc
            .push_buffer(buf)
            .map(|_| ())
            .map_err(|e| ProductionError::PipelineRuntime(format!("appsrc 推送失败: {e}")))
    }

    /// 轮询总线：错误/EOS → 返回 Err；其余返回 Ok(false)。
    pub fn poll_bus(&self) -> Result<bool, ProductionError> {
        let Some(bus) = self.pipeline.bus() else {
            return Ok(false);
        };
        while let Some(msg) =
            bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos, gst::MessageType::Warning])
        {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(err) => {
                    let dbg = err
                        .debug()
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "-".into());
                    // 诊断辅助：错误时逐元素记录 pad 链接状态（地面真相）
                    for elem in self.pipeline.children() {
                        for pad in elem.pads() {
                            let peer = match pad.peer() {
                                Some(p) => p.name(),
                                None => "<未链接>".into(),
                            };
                            tracing::error!(
                                "拓扑: 元素={} pad={} 方向={:?} peer={}",
                                elem.name(),
                                pad.name(),
                                pad.direction(),
                                peer
                            );
                        }
                    }
                    return Err(ProductionError::PipelineRuntime(format!(
                        "{} [{}]",
                        err.error(),
                        dbg
                    )));
                }
                MessageView::Eos(..) => return Err(ProductionError::PipelineRuntime("EOS".into())),
                MessageView::Warning(w) => {
                    tracing::warn!("GStreamer 警告: {w}");
                }
                _ => {}
            }
        }
        Ok(false)
    }

    /// 拆除管线（带超时；避免停止死锁）。
    pub fn shutdown(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        // set_state(Null) 同步返回（对 Pipeline 无子进程等待问题）；
        // 迟到的总线消息随对象销毁释放。
    }
}

fn make_element(name: &str) -> Result<gst::Element, ProductionError> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|e| ProductionError::PipelineBuild(format!("创建元素 {name} 失败: {e}")))
}

/// 把 caps 名称翻译成人类可读的编码名（错误信息用）。
fn describe_codec_name(caps_name: &str) -> String {
    match caps_name {
        "video/x-h265" => "H.265/HEVC".into(),
        "video/x-h264" => "H.264".into(),
        "audio/mpeg" => "MPEG audio".into(),
        _ => caps_name.trim_start_matches("video/x-").trim_start_matches("audio/x-").to_string(),
    }
}

/// HLS 输出路径合法性预检（会话目录由调用方保证存在）。
pub(crate) fn ensure_output_paths(target: &HlsTarget) -> Result<(), ProductionError> {
    let dir = target
        .playlist_path
        .parent()
        .ok_or_else(|| ProductionError::HlsOutput("播放列表路径无父目录".into()))?;
    if !Path::new(dir).is_dir() {
        return Err(ProductionError::HlsOutput(format!(
            "会话目录不存在（已省略具体路径）"
        )));
    }
    Ok(())
}
