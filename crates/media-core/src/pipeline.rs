//! GStreamer 标准化生产管线（阶段 3 计划：H264CopyMp2ToAac；RTP 与 RTSP 两种源头）。
//!
//! 拓扑（共同尾部）：
//! ```text
//! [RTP]  appsrc(RTP) → rtpmp2tdepay ─┐
//! [RTSP] rtspsrc（内部协商/解复用）─┤→ tsdemux ─┬─ video/x-h264 → h264parse ─┐
//!                                    │           └─ audio/mpeg(1) → avdec_mp2float
//!                                    │                → audioconvert → audioresample
//!                                    │                → avenc_aac → aacparse ─────┤
//!                                    │                                      hlssink2
//! ```
//! - 视频直拷（不解码），MP2 解码后重编码为 AAC-LC（48k/立体声/192k）；
//! - tsdemux 动态 pad caps 是编码的最终验证（PLAN.md §5）；
//! - rtspsrc 负责 DESCRIBE/SETUP/PLAY、SDP、Transport、Session/Keepalive；
//!   拆除时 set_state(NULL) 触发 TEARDOWN；
//! - RTSP 源头输出 video/mpegts（MP2T over RTP，rtspsrc 内部解负载）；
//!   若 SDP/负载为 H.264 ES 直推 → 明确报错（首版不支持）；
//! - 不向其他模块泄漏 GStreamer 对象。

use std::path::Path;
use std::sync::{Arc, Mutex};

use gstreamer::prelude::*;
use gstreamer as gst;
use gstreamer_rtsp::glib;
use gstreamer_app as gst_app;

use crate::config::{RtspSourceConfig, TransportMode};
use crate::descriptor::{AudioCodec, SourceDescriptor, VideoCodec};
use crate::error::ProductionError;
use crate::source::HlsTarget;

/// 等待 tsdemux 动态 pad 的超时。
const PADS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// 管线源头变体（SourceConnector 注册表的管线映射）。
#[derive(Debug, Clone)]
pub enum PipelineSource {
    /// RTP：外部 UDP 接收经 appsrc 注入。
    RtpAppSrc,
    /// RTSP：rtspsrc 进程内会话管理。
    Rtsp(RtspSourceConfig),
}

pub(crate) struct NormalizedPipeline {
    pipeline: gst::Pipeline,
    /// 仅 RtpAppSrc 路径存在（RTSP 路径由 rtspsrc 自行供流）。
    appsrc: Option<gst_app::AppSrc>,
    /// 动态 pad 链接状态（pad-added 回调线程写入，主循环读取）。
    shared: Arc<Mutex<SharedLinkState>>,
}

/// 回调线程与主循环共享的链接状态。
#[derive(Debug, Default)]
struct SharedLinkState {
    video_linked: bool,
    audio_linked: bool,
    /// 任一动态 pad 已出现（RTSP 路径区分“PLAY 后无数据”与“数据不完整”）
    first_pad_seen: bool,
    error: Option<ProductionError>,
}

impl NormalizedPipeline {
    /// 构建标准化管线（不进入 PLAYING）。
    pub fn build(
        target: &HlsTarget,
        descriptor: &SourceDescriptor,
        source: &PipelineSource,
    ) -> Result<Self, ProductionError> {
        let pipeline = gst::Pipeline::new();

        // 动态 pad 链接状态（源头与 tsdemux 两级回调线程写入，主循环读取）
        let shared = Arc::new(Mutex::new(SharedLinkState {
            video_linked: false,
            audio_linked: false,
            first_pad_seen: false,
            error: None,
        }));

        // ---- 源头 ----
        let mut appsrc_opt: Option<gst_app::AppSrc> = None;
        let demux: gst::Element;
        match source {
            PipelineSource::RtpAppSrc => {
                let appsrc = gst_app::AppSrc::builder()
                    .caps(
                        &"application/x-rtp,media=(string)video,encoding-name=(string)MP2T-ES,clock-rate=(int)90000,payload=(int)33"
                            .parse::<gst::Caps>()
                            .map_err(|e| {
                                ProductionError::PipelineBuild(format!("caps 解析失败: {e}"))
                            })?,
                    )
                    .is_live(true)
                    .do_timestamp(true)
                    .format(gst::Format::Time)
                    .build();
                appsrc.set_property("max-bytes", 16u64 * 1024 * 1024);

                let depay = make_element("rtpmp2tdepay")?;
                demux = make_element("tsdemux")?;
                pipeline.add_many([appsrc.clone().upcast_ref(), &depay, &demux])?;
                appsrc.link(&depay)?;
                depay.link(&demux)?;
                appsrc_opt = Some(appsrc);
            }
            PipelineSource::Rtsp(cfg) => {
                use gstreamer_rtsp::RTSPLowerTrans;
                let rtsp = make_element("rtspsrc")?;
                rtsp.set_property("location", cfg.url.as_str());
                // 协议 flags：Auto 允许 UDP+TCP（服务器协商）；Tcp 强制 interleaved；
                // Udp 强制独立 RTP/RTCP UDP 传输
                let protocols = match cfg.transport {
                    TransportMode::Auto => RTSPLowerTrans::UDP | RTSPLowerTrans::TCP,
                    TransportMode::Tcp => RTSPLowerTrans::TCP,
                    TransportMode::Udp => RTSPLowerTrans::UDP,
                };
                rtsp.set_property("protocols", protocols);
                // 数据不活动看门狗（µs）；超时发布总线错误（文本含 timeout）
                rtsp.set_property("timeout", cfg.media_timeout.as_micros() as u64);
                // 连接失败快速浮出（默认重试过多会长时间静默）
                rtsp.set_property("retry", 2u32);
                // 认证凭据：服务器 401 时 rtspsrc 无法交互询问（VLC 可弹窗），
                // 经 user-id/user-pw 显式传入；不进 URL、不落日志
                if let Some(id) = &cfg.user_id {
                    rtsp.set_property("user-id", id.as_str());
                }
                if let Some(pw) = &cfg.user_pw {
                    rtsp.set_property("user-pw", pw.as_str());
                }
                // 会话 keepalive 默认开启（do-rtsp-keepalive=true）
                demux = make_element("tsdemux")?;
                pipeline.add_many([&rtsp, &demux])?;

                // token 型服务的 SETUP URL 兼容：SDP 相对 control（trackID=N）
                // 与带 query 的 location 拼接时，rtspsrc 会丢失 /最后路径段 与
                // 整个 query（实测：/live/test?token=x → SETUP 变 /live/trackID=0
                // → 401）。经 before-send 信号在发送前重写请求 URI：
                // 原始 abspath + "/" + control 段 + "?" + 原 query。
                // （VLC/live555 对带 query 的 URL 有等价的兼容处理。）
                if let Some(parts) = crate::util::split_rtsp_url_parts(&cfg.url) {
                    if !parts.query.is_empty() {
                        let parts = Arc::new(parts);
                        rtsp.connect_closure(
                            "before-send",
                            false,
                            gstreamer_rtsp::glib::closure!(
                                move |_src: &gst::Element,
                                      msg: &gstreamer_rtsp::rtsp_message::RTSPMessage|
                                      -> bool {
                                    rewrite_request_uri(&parts, msg)
                                }
                            ),
                        );
                    }
                }

                // 兜底 fakesink：rtspsrc 不支持/忽略的 pad 也必须被链接，
                // 否则 rtspsrc 推数据到未链接 pad 会以 NOT_LINKED 总线错误
                // 抢在结构化错误之前（异步 pad 无法撤销链接决策）
                let mut pad_sinks: Vec<gst::Element> = Vec::new();
                for _ in 0..4 {
                    let sink = make_element("fakesink")?;
                    sink.set_property("sync", false);
                    sink.set_property("async", false);
                    pipeline.add(&sink)?;
                    pad_sinks.push(sink);
                }
                let pad_sinks = Arc::new(Mutex::new(pad_sinks));

                // rtspsrc 动态 pad 输出原始 RTP（application/x-rtp + encoding-name），
                // 解负载由本管线负责：MP2T 就地挂 rtpmp2tdepay 接入 tsdemux；
                // 其余 encoding 记录结构化错误并兜底 fakesink。
                // 回调在流线程执行：pad 出现后立即推数据，必须同步完成链接。
                let shared_cb = Arc::clone(&shared);
                let pipeline_cb = pipeline.clone();
                let demux_sink = demux.static_pad("sink").expect("tsdemux sink pad");
                rtsp.connect_pad_added(move |_src, pad| {
                    let mut state = shared_cb.lock().expect("链接状态锁中毒");
                    state.first_pad_seen = true;
                    let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
                    let structure = caps.and_then(|c| c.structure(0).map(|s| s.to_owned()));
                    let caps_name = structure
                        .as_ref()
                        .map(|s| s.name().to_string())
                        .unwrap_or_else(|| "<unknown>".into());
                    tracing::info!("RTSP pad: {caps_name}");

                    // MP2T over RTP：就地创建 depay 接入 tsdemux（受支持的唯一形态）
                    if caps_name == "application/x-rtp" && state.error.is_none() {
                        let encoding = structure
                            .as_ref()
                            .and_then(|s| s.get::<String>("encoding-name").ok())
                            .unwrap_or_default();
                        if encoding == "MP2T" || encoding == "MP2T-ES" {
                            tracing::info!("RTSP 流确认: MPEG-TS over RTP ({encoding})");
                            let depay = match gst::ElementFactory::make("rtpmp2tdepay")
                                .build()
                            {
                                Ok(d) => d,
                                Err(e) => {
                                    state.error = Some(ProductionError::PipelineBuild(
                                        format!("创建 rtpmp2tdepay 失败: {e}"),
                                    ));
                                    return;
                                }
                            };
                            if let Err(e) = pipeline_cb.add(&depay) {
                                state.error = Some(ProductionError::PipelineBuild(format!(
                                    "添加 depay 失败: {e}"
                                )));
                                return;
                            }
                            let depay_sink =
                                depay.static_pad("sink").expect("depay sink pad");
                            let depay_src =
                                depay.static_pad("src").expect("depay src pad");
                            if pad.link(&depay_sink).is_ok()
                                && depay_src.link(&demux_sink).is_ok()
                            {
                                // 元素状态跟随管线（已 PLAYING 中加入需同步）
                                if let Err(e) =
                                    depay.sync_state_with_parent()
                                {
                                    state.error =
                                        Some(ProductionError::PipelineBuild(format!(
                                            "depay 状态同步失败: {e}"
                                        )));
                                }
                                return;
                            }
                            state.error = Some(ProductionError::PipelineBuild(
                                "链接 RTSP RTP pad → depay → tsdemux 失败".into(),
                            ));
                            return;
                        }
                        // 非 MP2T 的 RTP 负载：按 encoding 分类报错
                        if encoding.starts_with("H26") {
                            state.error = Some(ProductionError::UnsupportedVideoCodec(format!(
                                "{} (RTSP 直推 elementary stream，首版仅支持 RTP/MPEG-TS)",
                                describe_codec_name(&format!("video/x-{}", encoding.to_lowercase()))
                            )));
                        } else {
                            state.error = Some(ProductionError::UnsupportedContainer(format!(
                                "RTP 负载 encoding-name={encoding}（首版仅支持 MP2T）"
                            )));
                        }
                    }

                    // 非 RTP pad 或已记录错误：兜底 fakesink 防 NOT_LINKED 总线崩溃
                    let mut sinks = pad_sinks.lock().expect("pad sink 锁中毒");
                    if let Some(sink) = sinks.pop() {
                        let sink_pad = sink.static_pad("sink").expect("fakesink sink pad");
                        if pad.link(&sink_pad).is_ok() {
                            tracing::debug!("RTSP pad 已兜底到 fakesink: {caps_name}");
                        }
                        sinks.push(sink); // 归还复用（保留在管线中直到 shutdown）
                    }
                });
            }
        }

        // ---- 共同尾部 ----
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

        // tsdemux 动态 pad 回调使用上方已创建的 shared 状态
        let video_sink_pad = queue_video.static_pad("sink").expect("queue video sink pad");
        let audio_sink_pad = queue_audio.static_pad("sink").expect("queue audio sink pad");

        // pad-added 回调运行在 demux 流线程：tsdemux 创建 pad 后会立即推数据，
        // 因此必须在回调内同步完成链接（异步决策会让 demux 推到未链接 pad → NOT_LINKED）
        {
            let shared_cb = Arc::clone(&shared);
            let descriptor_cb = descriptor.clone();
            demux.connect_pad_added(move |_demux, pad| {
                let mut state = shared_cb.lock().expect("链接状态锁中毒");
                state.first_pad_seen = true;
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
                            state.error = Some(ProductionError::PipelineBuild(format!(
                                "caps 解析失败: {e}"
                            )));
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
            appsrc: appsrc_opt,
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
            return Err(e.clone());
        }
        Ok(state.video_linked && state.audio_linked)
    }

    /// 任一动态 pad 是否已出现（RTSP：区分 PLAY 后无数据 vs 数据不完整）。
    pub fn first_pad_seen(&self) -> bool {
        self.shared.lock().expect("链接状态锁中毒").first_pad_seen
    }

    /// pad 是否在超时窗口内齐备（由调用方计时）。
    pub fn pads_deadline_reached(started: std::time::Instant) -> bool {
        started.elapsed() > PADS_TIMEOUT
    }

    /// 推送一个 RTP 包（仅 RtpAppSrc 路径）。
    /// PTS 由 appsrc 的 do-timestamp 在推入时打（is-live 模式）。
    pub fn push_packet(&self, data: &[u8]) -> Result<(), ProductionError> {
        let Some(appsrc) = &self.appsrc else {
            return Err(ProductionError::PipelineRuntime(
                "RTSP 路径不支持 appsrc 推送".into(),
            ));
        };
        let buf = gst::Buffer::from_slice(data.to_vec());
        appsrc
            .push_buffer(buf)
            .map(|_| ())
            .map_err(|e| ProductionError::PipelineRuntime(format!("appsrc 推送失败: {e}")))
    }

    /// 轮询总线：错误/EOS → 返回 Err；其余返回 Ok(false)。
    pub fn poll_bus(&self) -> Result<bool, ProductionError> {
        let Some(bus) = self.pipeline.bus() else {
            return Ok(false);
        };
        while let Some(msg) = bus.pop_filtered(&[
            gst::MessageType::Error,
            gst::MessageType::Eos,
            gst::MessageType::Warning,
        ]) {
            use gst::MessageView;
            match msg.view() {
                MessageView::Error(err) => {
                    let dbg = err
                        .debug()
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "-".into());
                    return Err(ProductionError::PipelineRuntime(format!(
                        "{} [{}]",
                        err.error(),
                        dbg
                    )));
                }
                MessageView::Eos(..) => {
                    return Err(ProductionError::PipelineRuntime("EOS".into()));
                }
                MessageView::Warning(w) => {
                    tracing::warn!("GStreamer 警告: {w}");
                }
                _ => {}
            }
        }
        Ok(false)
    }

    /// 拆除管线（避免停止死锁）。
    /// RTSP 路径：set_state(NULL) 会让 rtspsrc 发送 TEARDOWN。
    pub fn shutdown(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        // 迟到的总线消息随对象销毁释放。
    }
}

fn make_element(name: &str) -> Result<gst::Element, ProductionError> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|e| ProductionError::PipelineBuild(format!("创建元素 {name} 失败: {e}")))
}

/// before-send 回调：请求 URI 缺 query 时重写为
/// `原始 abspath + "/" + control 段 + "?" + 原 query`。
///
/// # SAFETY（unsafe 边界：GstRTSPMessage 内部字段的受控改写）
/// - `GstRTSPMessage.type_data` 是 union，仅当 `type_ == MSG_REQUEST` 时
///   读 `request.uri`；uri 由消息持有（g_malloc 分配）；
/// - 替换串用 g_malloc 分配（与 glib 释放器匹配），旧串 g_free 释放；
/// - 重写仅在 `msg` 无 query 且原始 location 有 query 时发生；
///   其他请求（DESCRIBE/PLAY/keepalive 均带 query）原样放行。
fn rewrite_request_uri(
    parts: &crate::util::RtspUrlParts,
    msg: &gstreamer_rtsp::rtsp_message::RTSPMessage,
) -> bool {
    use gstreamer_rtsp::ffi;
    use gstreamer_rtsp::glib::translate::ToGlibPtr;

    let raw: *mut ffi::GstRTSPMessage = msg.to_glib_none().0;
    // SAFETY：raw 指向消息内部结构，仅读 type_ 与请求分支的 uri 字段
    let (msg_type, uri_ptr) = unsafe { ((*raw).type_, (*raw).type_data.request.uri) };
    // 仅处理请求消息（响应/数据消息直接放行）
    if msg_type != ffi::GST_RTSP_MESSAGE_REQUEST {
        return true;
    }
    if uri_ptr.is_null() {
        return true;
    }
    let uri_str = unsafe { std::ffi::CStr::from_ptr(uri_ptr).to_string_lossy() };
    if uri_str.contains('?') {
        return true; // 已带 query（DESCRIBE/PLAY/keepalive）——放行
    }
    tracing::debug!("RTSP 请求缺 query，重写 URI: {}", uri_str);

    // 从消息 URI 提取 control 段（去掉原目录前缀后的剩余路径）
    let hostport = uri_str
        .strip_prefix("rtsp://")
        .unwrap_or(&uri_str)
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    let msg_path = format!(
        "/{}",
        uri_str
            .strip_prefix("rtsp://")
            .unwrap_or(&uri_str)
            .strip_prefix(&hostport)
            .unwrap_or("")
            .trim_start_matches('/')
    );
    let suffix = msg_path
        .strip_prefix(&parts.dir)
        .unwrap_or_else(|| msg_path.rsplit('/').next().unwrap_or(""));

    // 重组：原始 abspath + "/" + suffix + "?" + query
    let new_path = if suffix.is_empty() {
        parts.abspath.clone()
    } else {
        format!("{}/{suffix}", parts.abspath)
    };
    let new_uri = if parts.query.is_empty() {
        format!("rtsp://{hostport}{new_path}")
    } else {
        format!("rtsp://{hostport}{new_path}?{}", parts.query)
    };

    // SAFETY：uri 为消息持有的 g_malloc 字符串；替换串用 g_malloc 分配
    // （与 glib 释放器匹配），旧串 g_free 释放。
    unsafe {
        let bytes = new_uri.as_bytes();
        let p = gstreamer_rtsp::glib::ffi::g_malloc(bytes.len() + 1) as *mut std::ffi::c_char;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        *p.add(bytes.len()) = 0;
        let old = (*raw).type_data.request.uri;
        (*raw).type_data.request.uri = p;
        if !old.is_null() {
            gstreamer_rtsp::glib::ffi::g_free(old as *mut std::ffi::c_void);
        }
    }
    tracing::debug!("RTSP URI 重写完成（新值已省略 query 内容）");
    true
}

/// 把 caps 名称翻译成人类可读的编码名（错误信息用）。
fn describe_codec_name(caps_name: &str) -> String {
    match caps_name {
        "video/x-h265" => "H.265/HEVC".into(),
        "video/x-h264" => "H.264".into(),
        "audio/mpeg" => "MPEG audio".into(),
        _ => caps_name
            .trim_start_matches("video/x-")
            .trim_start_matches("audio/x-")
            .to_string(),
    }
}

/// HLS 输出路径合法性预检（会话目录由调用方保证存在）。
pub(crate) fn ensure_output_paths(target: &HlsTarget) -> Result<(), ProductionError> {
    let dir = target
        .playlist_path
        .parent()
        .ok_or_else(|| ProductionError::HlsOutput("播放列表路径无父目录".into()))?;
    if !Path::new(dir).is_dir() {
        return Err(ProductionError::HlsOutput("会话目录不存在（已省略具体路径）".into()));
    }
    Ok(())
}
