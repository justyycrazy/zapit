//! GStreamer 标准化生产管线（H264CopyMp2ToAac；RTP 与 RTSP 两种源头）。
//!
//! 拓扑（共同尾部）：
//! ```text
//! [RTP]  appsrc(RTP) → rtpmp2tdepay ─┐
//! [RTSP] rtspsrc（内部协商/解复用）─┤→ tsdemux ─┬─ video/x-h264 → h264parse ─────────┐
//!                                    │           ├─ audio/mpeg(1)=MP2 → avdec_mp2float
//!                                    │           │    → audioconvert → audioresample
//!                                    │           │    → capsfilter(48k/2ch) → avenc_aac
//!                                    │           │    → aacparse ─────────────────────┤
//!                                    │           └─ audio/mpeg(4)=AAC → aacparse_ts：
//!                                    │                达标(LC/48k/2ch) 直通 ────────────┤
//!                                    │                否则 → avdec_aac → 转码链(48k/2ch)┤
//!                                    │                                                 ↓
//!                                    │                                              funnel_a
//!                                    │                                                 ↓
//!                                    │                                              hlssink2
//! ```
//! - 视频直拷（不解码），MP2 解码后重编码为 AAC-LC（48k/立体声/192k；
//!   48k/2ch 经 capsfilter 强制；TS/ES 中的 AAC 条件归一：达标直通、否则转码）；
//! - tsdemux 动态 pad caps 是编码的最终验证；
//! - rtspsrc 负责 DESCRIBE/SETUP/PLAY、SDP、Transport、Session/Keepalive；
//!   拆除时 set_state(NULL) 触发 TEARDOWN；
//! - RTSP 支持 MP2T over RTP，以及 H.264 + AAC elementary streams over RTP；
//!   不支持的 RTP 负载或编码返回结构化错误；
//! - 不向其他模块泄漏 GStreamer 对象。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_rtsp::glib;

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
    rtsp_pad_handler: Option<(gst::Element, glib::SignalHandlerId)>,
    activity_epoch: Instant,
    last_rtp_activity_ms: Arc<AtomicU64>,
}

/// RTSP 路径回调所需的元素/pad 引用（从尾部接线阶段传递给回调连接阶段）。
/// 音频 funnel（funnel_a）已静态预接线，无需经回调传递。
struct RtspPadCtx {
    /// ES 视频前置 parse（nal→au 聚合；depay 输出链接到它的 sink）
    h264parse_es: gst::Element,
    aacparse_es: gst::Element,
    demux_sink: gst::Pad,
    pad_sinks: Arc<Mutex<Vec<gst::Element>>>,
}

/// 把无法处理的 pad 兜底到 fakesink（防 NOT_LINKED 总线崩溃）。
/// fakesink 归还池复用（保留在管线中直到 shutdown）。
fn sink_to_fakesink(pad_sinks: &Mutex<Vec<gst::Element>>, pad: &gst::Pad, caps_name: &str) {
    let mut sinks = pad_sinks.lock().expect("pad sink 锁中毒");
    if let Some(sink) = sinks.pop() {
        let sink_pad = sink.static_pad("sink").expect("fakesink sink pad");
        if pad.link(&sink_pad).is_ok() {
            diagnostics::diag_debug!("RTSP pad 已兜底到 fakesink: {caps_name}");
        }
        sinks.push(sink); // 归还复用
    }
}

/// 已完成的媒体形态（决定 Descriptor 与标准化计划）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaShape {
    /// RTP/MPEG-TS：H.264 + MP2 或 AAC（TS 内解复用，音频经 caps 确认）。
    MpegTsInRtp,
    /// RTSP ES 直推：H.264 + AAC（各自独立 RTP 流）。
    RtpEsH264Aac,
}

/// 回调线程与主循环共享的链接状态。
#[derive(Debug, Default)]
struct SharedLinkState {
    /// TS 形态：tsdemux 输出的视频/音频 pad 已链接。
    ts_video_linked: bool,
    ts_audio_linked: bool,
    /// TS 形态：pad-added 由 caps 确认的音频编码（MP2 / AAC）。
    ts_audio_codec: Option<AudioCodec>,
    /// AAC-in-TS 分支决策已做出（达标直通 / 未达标转码，仅决策一次）。
    aac_branch_decided: bool,
    /// TS 视频 SPS 门控：已放过首个含 SPS 的 buffer（之前的帧全部丢弃）。
    ts_video_sps_seen: bool,
    /// 视频最近一次 PTS/DTS 双有效帧的时间差（ns）——PTS 缺失 AU 的 PTS 归一用。
    video_delta_ns: i64,
    /// ES 形态：rtph264depay / rtpmp4gdepay 链路已建立。
    es_video_linked: bool,
    es_audio_linked: bool,
    /// 任一动态 pad 已出现（RTSP 路径区分“PLAY 后无数据”与“数据不完整”）
    first_pad_seen: bool,
    error: Option<ProductionError>,
}

impl SharedLinkState {
    /// 完成的媒体形态：TS 双流齐备，或 ES 双流齐备。
    fn completed_shape(&self) -> Option<MediaShape> {
        if self.ts_video_linked && self.ts_audio_linked {
            Some(MediaShape::MpegTsInRtp)
        } else if self.es_video_linked && self.es_audio_linked {
            Some(MediaShape::RtpEsH264Aac)
        } else {
            None
        }
    }
}

impl MediaShape {
    pub(crate) fn descriptor(self) -> SourceDescriptor {
        match self {
            MediaShape::MpegTsInRtp => SourceDescriptor::h264_mp2_ts(),
            MediaShape::RtpEsH264Aac => SourceDescriptor::h264_aac_es(),
        }
    }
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
        let shared = Arc::new(Mutex::new(SharedLinkState::default()));
        let activity_epoch = Instant::now();
        let last_rtp_activity_ms = Arc::new(AtomicU64::new(0));

        // ---- 源头 ----
        let mut appsrc_opt: Option<gst_app::AppSrc> = None;
        let demux: gst::Element;
        let mut rtsp_elem: Option<gst::Element> = None;
        match source {
            PipelineSource::RtpAppSrc => {
                let appsrc = gst_app::AppSrc::builder()
                    .caps(
                        &"application/x-rtp,media=(string)video,encoding-name=(string)MP2T-ES,clock-rate=(int)90000,payload=(int)33"
                            .parse::<gst::Caps>()
                            .map_err(|e| {
                                diagnostics::diag_error!("RTP appsrc caps 解析失败: {e}");
                                ProductionError::PipelineBuild("内部错误".into())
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
                // UDP 无数据时回退 TCP 的等待窗口（µs），不是运行期媒体看门狗。
                rtsp.set_property("timeout", cfg.media_timeout.as_micros() as u64);
                // TCP 建连上限（µs）；retry 属性实际控制 RTP 端口分配重试，不能用于此处。
                rtsp.set_property("tcp-timeout", cfg.media_timeout.as_micros() as u64);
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
                if let Some(parts) = crate::util::split_rtsp_url_parts(&cfg.url)
                    && !parts.query.is_empty()
                {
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

                // 兜底 fakesink 池在尾部构建后创建（见下方 RTSP 回调连接处）
                rtsp_elem = Some(rtsp);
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
        // 统一规格落地：转码路径输出固定 48kHz/立体声。avenc_aac 无采样率/
        // 声道属性，协商默认随源（44.1k/单声道会原样编出）——用 capsfilter
        // 在 resample 之后强制，由 audioconvert/audioresample 完成实际变换。
        let audio_spec = make_element("capsfilter")?;
        audio_spec.set_property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("rate", 48000i32)
                .field("channels", 2i32)
                .build(),
        );
        let aacenc = make_element("avenc_aac")?;
        aacenc.set_property("bitrate", 192000i32);
        let aacparse = make_element("aacparse")?;
        let hls = make_element("hlssink2")?;
        hls.set_property(
            "location",
            target.segment_pattern.to_string_lossy().as_ref(),
        );
        hls.set_property(
            "playlist-location",
            target.playlist_path.to_string_lossy().as_ref(),
        );
        hls.set_property("target-duration", target.spec.target_duration_s);
        hls.set_property("max-files", target.spec.max_files);

        // 动态 pad 分支的解耦队列：多分支无 queue 会导致流控互相阻塞。
        // 两个队列都必须放开 time/buffers 限制、以字节约束内存：
        // hlssink2 内部 mpegtsmux 是聚合器，视频 pad 首帧（经 SPS 门控后
        // 的 IDR）到达前不消费音频；音频反压经 queue_audio 回传到 tsdemux
        // （单线程顺序推 pad）→ 视频数据进不来 → IDR 永远到不了 → 活锁
        // （真实源实测：默认 1s 限制下 2/3 概率卡死）。32MB ≈ 8Mbps × 32s，
        // 远大于任何 GOP；真坏流填满后照常走 PLAYING 超时报错，内存有界。
        let queue_video = make_element("queue")?;
        let queue_audio = make_element("queue")?;
        for q in [&queue_video, &queue_audio] {
            q.set_property("max-size-buffers", 0u32);
            q.set_property("max-size-time", 0u64);
            q.set_property("max-size-bytes", 32u32 * 1024 * 1024);
        }

        pipeline.add_many([
            &queue_video,
            &h264parse,
            &queue_audio,
            &audioparse,
            &dec,
            &audioconvert,
            &audioresample,
            &audio_spec,
            &aacenc,
            &aacparse,
            &hls,
        ])?;

        queue_audio.link(&audioparse)?;
        audioparse.link(&dec)?;
        dec.link(&audioconvert)?;
        audioconvert.link(&audioresample)?;
        audioresample.link(&audio_spec)?;
        audio_spec.link(&aacenc)?;
        aacenc.link(&aacparse)?;

        // hlssink2 request pad：video（H.264 直拷）与 audio（AAC）
        let hls_video_pad = hls.request_pad_simple("video").ok_or_else(|| {
            diagnostics::diag_error!("hlssink2 缺少 video request pad");
            ProductionError::PipelineBuild("内部错误".into())
        })?;
        let hls_audio_pad = hls.request_pad_simple("audio").ok_or_else(|| {
            diagnostics::diag_error!("hlssink2 缺少 audio request pad");
            ProductionError::PipelineBuild("内部错误".into())
        })?;
        h264parse
            .static_pad("src")
            .expect("h264parse src pad")
            .link(&hls_video_pad)?;

        // ---- 分片边界保护：补齐 PTS 缺失 AU 的时间戳 ----
        // 部分编码器把多帧打包进单个 PES（PES 头只有一对 PTS/DTS），h264parse
        // 拆分为逐 AU 输出时，首个 AU 携带 PES 时间戳，后续 AU 只有 DTS 没有
        // PTS（GstBaseParse 拆帧语义）。splitmuxsink 对 PTS 缺失的 buffer 以
        // running_time_dts = MIN(PTS, DTS) = 无效参入状态机：跳过"等待 DTS 越
        // 过下个 GOP 起点 PTS"的闸门提前进入 WAITING_GOP_COLLECT，又在
        // check_completed_gop 的 DTS 守卫处带着 WAITING 状态返回，下一个视频
        // buffer 即触发 g_assert(!ctx->is_reference) 直接 abort（真实源 100%
        // 复现；仅 B 帧延迟 Δ>0 的源触发，Δ=0 的源首帧即可在
        // check_completed_gop 内安全入睡）。按最近一次双有效帧的差值 Δ 补
        // PTS=DTS+Δ：恒定 Δ 流得到精确显示时间轴；Δ=0 流 PTS=DTS 与 muxer
        // 缺 PTS 的缺省语义一致；Δ 跳变流（真实重排）保证 PTS 不缺——
        // 补齐必须无条件，否则 Δ 恰滚到 0 时闸门再次失效。全源扫描
        // （268 源）实测 8 源崩溃，修复后 8/8 稳定出片。
        {
            let shared_ts = Arc::clone(&shared);
            h264parse
                .static_pad("src")
                .expect("h264parse src pad")
                .add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
                    let Some(buf) = info.buffer_mut() else {
                        return gstreamer::PadProbeReturn::Ok;
                    };
                    let mut st = shared_ts.lock().expect("链接状态锁中毒");
                    if let Some(pts) = video_pts_normalized(
                        buf.pts().map(|t| t.nseconds()),
                        buf.dts().map(|t| t.nseconds()),
                        &mut st.video_delta_ns,
                    ) {
                        buf.make_mut().set_pts(gst::ClockTime::from_nseconds(pts));
                    }
                    gstreamer::PadProbeReturn::Ok
                });
        }

        // 音频汇聚 funnel：MP2 转码链 / AAC 直通与转码链 / ES 音频分支共用
        // hlssink2.audio（同一时刻只有一条支路承载数据，funnel 合并入口；
        // 空闲支路不产数据，互不干扰——ES 形态已验证该模式）
        let funnel_a = make_element("funnel")?;
        pipeline.add(&funnel_a)?;
        funnel_a
            .static_pad("src")
            .expect("funnel_a src pad")
            .link(&hls_audio_pad)?;
        aacparse.static_pad("src").expect("aacparse src pad").link(
            &funnel_a
                .request_pad_simple("sink_%u")
                .expect("funnel_a sink"),
        )?;

        // ---- TS 形态 AAC 音频分支（caps 驱动）----
        // 达标（AAC-LC 48kHz/立体声）→ 直通；否则 → 本链解码转码归一。
        // 决策点在 aacparse_ts 解析出首个 ADTS 头后的协商 caps
        // （含 base-profile/rate/channels），在 notify::caps 内一次性决策。
        // 队列约束同 queue_video/queue_audio（见上方说明）：AAC 每帧约
        // 21ms，默认 1s 限制只能缓冲 ~47 帧，aggregator 等视频首帧期间
        // 迅速填满并反压 tsdemux。
        let queue_aac = make_element("queue")?;
        queue_aac.set_property("max-size-buffers", 0u32);
        queue_aac.set_property("max-size-time", 0u64);
        queue_aac.set_property("max-size-bytes", 32u32 * 1024 * 1024);
        let aacparse_ts = make_element("aacparse")?;
        let avdec_aac = make_element("avdec_aac")?;
        let audioconvert_aac = make_element("audioconvert")?;
        let audioresample_aac = make_element("audioresample")?;
        let capsfilter_aac = make_element("capsfilter")?;
        capsfilter_aac.set_property(
            "caps",
            "audio/x-raw,rate=(int)48000,channels=(int)2"
                .parse::<gst::Caps>()
                .expect("AAC 转码 caps"),
        );
        let avenc_aac_ts = make_element("avenc_aac")?;
        avenc_aac_ts.set_property("bitrate", 192000i32);
        let aacparse_aacout = make_element("aacparse")?;
        pipeline.add_many([
            &queue_aac,
            &aacparse_ts,
            &avdec_aac,
            &audioconvert_aac,
            &audioresample_aac,
            &capsfilter_aac,
            &avenc_aac_ts,
            &aacparse_aacout,
        ])?;
        queue_aac.link(&aacparse_ts)?;
        avdec_aac.link(&audioconvert_aac)?;
        audioconvert_aac.link(&audioresample_aac)?;
        audioresample_aac.link(&capsfilter_aac)?;
        capsfilter_aac.link(&avenc_aac_ts)?;
        avenc_aac_ts.link(&aacparse_aacout)?;
        aacparse_aacout
            .static_pad("src")
            .expect("aacparse_aacout src pad")
            .link(
                &funnel_a
                    .request_pad_simple("sink_%u")
                    .expect("funnel_a sink"),
            )?;

        // AAC 分支决策（TS 与 ES 路径共用，见 install_aac_branch_decision）
        install_aac_branch_decision(
            &aacparse_ts.static_pad("src").expect("aacparse_ts src pad"),
            &shared,
            &funnel_a,
            &avdec_aac,
            "AAC-in-TS",
        );

        // 视频入口按源头接线；音频出口已统一收敛到 funnel_a：
        // - RTP：queue_video → h264parse
        // - RTSP：queue_video → funnel_v → h264parse；ES 分支亦汇入
        //   funnel_v/funnel_a（funnel 让 TS 形态与 ES 形态共用 hlssink2 分支）
        let mut rtsp_ctx: Option<RtspPadCtx> = None;
        match source {
            PipelineSource::RtpAppSrc => {
                queue_video.link(&h264parse)?;
            }
            PipelineSource::Rtsp(_) => {
                let funnel_v = make_element("funnel")?;
                // ES 视频前置 parse + AU 对齐强制：rtph264depay 输出 alignment=nal
                // 的逐 NAL buffer（多 slice 编码器每帧 ~4 个 slice NAL）。若不强制
                // AU 对齐，caps 协商保持 nal 透传，产生两类故障（真实源实测）：
                // 1. 每帧拆成多个 mini-PES，其中非首 slice 的 PES 无 PTS——mpv/
                //    ffmpeg TS demux 层对时间戳无效的包直接丢弃 → 解码器永久缺
                //    slice → 画面只渲染 slice 1（顶部条带）+ 涂抹；
                // 2. 逐 slice buffer 的 DELTA_UNIT 标志不可靠 → hlssink2(splitmuxsink)
                //    分段切点落在任意帧，段首非 IDR → 播放端中途加入最长 1 个
                //    GOP 无法解码。
                // capsfilter 强制 alignment=au 后：h264parse 聚合同帧 slice 为一个
                // AU buffer（一个 PES=一帧、PTS 完整、SPS/PPS 并入 IDR），splitmux
                // 按关键帧切段。离线验证：聚合输出逐 slice NAL 与源逐字节一致
                // （140/140），PES 序列严格递增。
                let h264parse_es = make_element("h264parse")?;
                let es_au_filter = make_element("capsfilter")?;
                es_au_filter.set_property(
                    "caps",
                    "video/x-h264,alignment=au,stream-format=byte-stream"
                        .parse::<gst::Caps>()
                        .expect("ES AU caps"),
                );
                // ES 音频条件归一（与 TS 路径同一机制）。rtpmp4gdepay 输出
                // raw AAC（非 ADTS）：aacparse_es 必须在协商前就知道下游要
                // ADTS 才会转换格式，因此 aacparse_es → adts_filter 静态预链接；
                // 决策点放在 queue_es_audio.src（caps 已是 ADTS 且字段齐全）。
                // queue_es_audio 的必要性：hlssink2 聚合器在视频首帧前不消费
                // 音频，无 queue 时反压直达 rtspsrc（单线程顺序推 pad）→
                // 视频首帧永远到不了（同 TS 路径的活锁机理）。
                let aacparse_es = make_element("aacparse")?;
                let adts_filter = make_element("capsfilter")?;
                adts_filter.set_property(
                    "caps",
                    "audio/mpeg,mpegversion=4,stream-format=adts"
                        .parse::<gst::Caps>()
                        .expect("adts caps"),
                );
                let queue_es_audio = make_element("queue")?;
                queue_es_audio.set_property("max-size-buffers", 0u32);
                queue_es_audio.set_property("max-size-time", 0u64);
                queue_es_audio.set_property("max-size-bytes", 32u32 * 1024 * 1024);
                pipeline.add_many([
                    &h264parse_es,
                    &es_au_filter,
                    &funnel_v,
                    &aacparse_es,
                    &adts_filter,
                    &queue_es_audio,
                ])?;

                h264parse_es
                    .static_pad("src")
                    .expect("h264parse_es src pad")
                    .link(&es_au_filter.static_pad("sink").expect("es_au_filter sink"))?;
                es_au_filter
                    .static_pad("src")
                    .expect("es_au_filter src pad")
                    .link(
                        &funnel_v
                            .request_pad_simple("sink_%u")
                            .expect("funnel_v sink"),
                    )?;

                queue_video
                    .static_pad("src")
                    .expect("queue_video src")
                    .link(
                        &funnel_v
                            .request_pad_simple("sink_%u")
                            .expect("funnel_v sink"),
                    )?;
                funnel_v
                    .static_pad("src")
                    .expect("funnel_v src pad")
                    .link(&h264parse.static_pad("sink").expect("h264parse sink"))?;
                aacparse_es
                    .static_pad("src")
                    .expect("aacparse_es src pad")
                    .link(&adts_filter.static_pad("sink").expect("adts_filter sink"))?;
                adts_filter
                    .static_pad("src")
                    .expect("adts_filter src pad")
                    .link(
                        &queue_es_audio
                            .static_pad("sink")
                            .expect("queue_es_audio sink"),
                    )?;
                install_aac_branch_decision(
                    &queue_es_audio
                        .static_pad("src")
                        .expect("queue_es_audio src pad"),
                    &shared,
                    &funnel_a,
                    &avdec_aac,
                    "AAC-ES",
                );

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

                rtsp_ctx = Some(RtspPadCtx {
                    h264parse_es,
                    aacparse_es, // 注意：aacparse_es.sink 由回调链接 rtpmp4gdepay.src
                    demux_sink: demux.static_pad("sink").expect("tsdemux sink pad"),
                    pad_sinks: Arc::new(Mutex::new(pad_sinks)),
                });
            }
        }

        // tsdemux 动态 pad 回调使用上方已创建的 shared 状态
        let video_sink_pad = queue_video
            .static_pad("sink")
            .expect("queue video sink pad");
        let audio_sink_pad = queue_audio
            .static_pad("sink")
            .expect("queue audio sink pad");
        let aac_ts_sink_pad = queue_aac.static_pad("sink").expect("queue aac sink pad");

        // ---- RTSP 专属：rtspsrc 动态 pad 回调（流线程，同步链接）----
        // funnel 已在上方接线：两条形态分支共用 hlssink2 分支。
        let mut rtsp_pad_handler = None;
        if let (Some(rtsp), Some(ctx)) = (rtsp_elem.as_ref(), rtsp_ctx.as_ref()) {
            let shared_cb = Arc::clone(&shared);
            let pipeline_cb = pipeline.downgrade();
            let activity_cb = Arc::clone(&last_rtp_activity_ms);
            let demux_sink = ctx.demux_sink.clone();
            let h264parse_es = ctx.h264parse_es.clone();
            let aacparse_es = ctx.aacparse_es.clone();
            let pad_sinks = Arc::clone(&ctx.pad_sinks);
            let handler = rtsp.connect_pad_added(move |_src, pad| {
                let mut state = shared_cb.lock().expect("链接状态锁中毒");
                state.first_pad_seen = true;
                let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
                let structure = caps.and_then(|c| c.structure(0).map(|s| s.to_owned()));
                let caps_name = structure
                    .as_ref()
                    .map(|s| s.name().to_string())
                    .unwrap_or_else(|| "<unknown>".into());
                let encoding = structure
                    .as_ref()
                    .and_then(|s| s.get::<String>("encoding-name").ok())
                    .unwrap_or_default();
                diagnostics::diag_info!("RTSP pad: {caps_name} (encoding={encoding})");

                if caps_name == "application/x-rtp" {
                    let activity = Arc::clone(&activity_cb);
                    let _ = pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
                        let elapsed = u64::try_from(activity_epoch.elapsed().as_millis())
                            .unwrap_or(u64::MAX)
                            .max(1);
                        activity.store(elapsed, Ordering::Release);
                        gstreamer::PadProbeReturn::Ok
                    });
                }
                if caps_name != "application/x-rtp" || state.error.is_some() {
                    // RTCP 等非数据 pad / 已有结构化错误：兜底吞掉防 NOT_LINKED
                    sink_to_fakesink(&pad_sinks, pad, &caps_name);
                    return;
                }

                // 按 encoding 就地创建对应 depay 并接入对应形态分支
                let (factory, branch): (&str, &str) = match encoding.as_str() {
                    "MP2T" | "MP2T-ES" => ("rtpmp2tdepay", "ts"),
                    "H264" => ("rtph264depay", "es-video"),
                    "MPEG4-GENERIC" => ("rtpmp4gdepay", "es-audio"),
                    other => {
                        if other.starts_with("H26") {
                            state.error = Some(ProductionError::UnsupportedVideoCodec(
                                describe_codec_name(&format!("video/x-{}", other.to_lowercase())),
                            ));
                        } else {
                            diagnostics::diag_error!("不支持的 RTP 负载: encoding-name={other}");
                            state.error = Some(ProductionError::UnsupportedContainer(
                                "RTP 负载类型不受支持".into(),
                            ));
                        }
                        sink_to_fakesink(&pad_sinks, pad, &caps_name);
                        return;
                    }
                };

                let depay = match gst::ElementFactory::make(factory).build() {
                    Ok(d) => d,
                    Err(e) => {
                        diagnostics::diag_error!("创建 RTSP depay 元素 {factory} 失败: {e}");
                        state.error = Some(ProductionError::PipelineBuild("媒体组件缺失".into()));
                        sink_to_fakesink(&pad_sinks, pad, &caps_name);
                        return;
                    }
                };
                let Some(pipeline) = pipeline_cb.upgrade() else {
                    return;
                };
                if let Err(e) = pipeline.add(&depay) {
                    diagnostics::diag_error!("添加 depay 元素 {factory} 失败: {e}");
                    state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
                    sink_to_fakesink(&pad_sinks, pad, &caps_name);
                    return;
                }

                let depay_sink = depay.static_pad("sink").expect("depay sink pad");
                let depay_src = depay.static_pad("src").expect("depay src pad");
                // ES 视频 SPS 门控（同 TS 路径）：rtph264depay 输出逐 NAL buffer
                // （alignment=nal），h264parse_es 同样存在"首 buffer 无 SPS 永久
                // 停滞"缺陷。rtph264depay 在首个 IDR 前也会输出非 IDR 的 NAL，
                // 这里丢弃首个含 SPS 的 buffer 之前的所有帧。
                if branch == "es-video" {
                    let shared_gate = Arc::clone(&shared_cb);
                    let _ = depay_src.add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
                        let has_sps = info
                            .buffer()
                            .map(|b| buffer_contains_sps(b))
                            .unwrap_or(false);
                        let mut st = shared_gate.lock().expect("链接状态锁中毒");
                        if !st.ts_video_sps_seen {
                            if !has_sps {
                                return gstreamer::PadProbeReturn::Drop;
                            }
                            st.ts_video_sps_seen = true;
                            diagnostics::diag_info!("ES 视频 SPS 门控放行: 首个含 SPS 的 NAL");
                        }
                        gstreamer::PadProbeReturn::Ok
                    });
                }
                let linked = pad.link(&depay_sink).is_ok()
                    && match branch {
                        "ts" => depay_src.link(&demux_sink).is_ok(),
                        "es-video" => depay_src
                            .link(&h264parse_es.static_pad("sink").expect("h264parse_es sink"))
                            .is_ok(),
                        "es-audio" => depay_src
                            .link(&aacparse_es.static_pad("sink").expect("aacparse_es sink"))
                            .is_ok(),
                        _ => false,
                    };
                if !linked {
                    diagnostics::diag_error!("链接 RTSP RTP pad → {factory}（{branch} 分支）失败");
                    state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
                    sink_to_fakesink(&pad_sinks, pad, &caps_name);
                    return;
                }
                // 元素已加入 PLAYING 管线：状态需同步
                if let Err(e) = depay.sync_state_with_parent() {
                    diagnostics::diag_error!("depay 状态同步失败: {e}");
                    state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
                    sink_to_fakesink(&pad_sinks, pad, &caps_name);
                    return;
                }

                match branch {
                    "ts" => diagnostics::diag_info!("RTSP 流确认: MPEG-TS over RTP ({encoding})"),
                    "es-video" => {
                        state.es_video_linked = true;
                        diagnostics::diag_info!("视频流确认: H.264 ES (rtph264depay)");
                    }
                    "es-audio" => {
                        state.es_audio_linked = true;
                        diagnostics::diag_info!("音频流确认: AAC ES (rtpmp4gdepay)");
                    }
                    _ => {}
                }
            });
            rtsp_pad_handler = Some((rtsp.clone(), handler));
        }

        // pad-added 回调运行在 demux 流线程：tsdemux 创建 pad 后会立即推数据，
        // 因此必须在回调内同步完成链接（异步决策会让 demux 推到未链接 pad → NOT_LINKED）。
        // 音频编码由 caps 现场确认（Mp2/Aac），描述符 hint 不做先行门控。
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
                    .and_then(|c| {
                        c.structure(0)
                            .map(|s| (s.name().to_string(), s.to_string()))
                    })
                    .unwrap_or_else(|| ("<unknown>".into(), "<unknown>".into()));

                // 编码验证：视频要求 H.264；音频编码由 caps 现场确认
                if caps_name == "video/x-h264" {
                    if descriptor_cb.video != VideoCodec::H264 {
                        diagnostics::diag_error!("视频编码不一致: caps={caps_name}");
                        state.error = Some(ProductionError::UnsupportedVideoCodec(
                            describe_codec_name(&caps_name),
                        ));
                        return;
                    }
                    if !state.ts_video_linked {
                        // SPS 门控：h264parse 在 byte-stream 输入 + AVC 输出协商下，
                        // 若首个 buffer 不含 SPS，会丢弃全部 slice 并永久停止消费
                        // （即使 SPS 在 1-2 帧后随 IDR 到来也不恢复——真实源实测，
                        // GStreamer 1.28 h264parse 缺陷）。中途加入组播的首帧几乎
                        // 总是非 IDR，因此在 h264parse 前丢弃首个含 SPS 的 buffer
                        // 之前的所有帧（标准播放器行为：从关键帧起播）。
                        let shared_gate = Arc::clone(&shared_cb);
                        let _ = pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, info| {
                            let has_sps = info
                                .buffer()
                                .map(|b| buffer_contains_sps(b))
                                .unwrap_or(false);
                            let mut st = shared_gate.lock().expect("链接状态锁中毒");
                            if !st.ts_video_sps_seen {
                                if !has_sps {
                                    return gstreamer::PadProbeReturn::Drop;
                                }
                                st.ts_video_sps_seen = true;
                                diagnostics::diag_info!("视频 SPS 门控放行: 首个含 SPS 的 AU");
                            }
                            gstreamer::PadProbeReturn::Ok
                        });
                        if let Err(e) = pad.link(&video_sink_pad) {
                            diagnostics::diag_error!("链接视频 pad 失败: {e}");
                            state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
                            return;
                        }
                        state.ts_video_linked = true;
                        diagnostics::diag_info!("视频流确认: H.264 ({caps_struct})");
                    }
                } else if caps_name == "audio/mpeg" {
                    let structure: gst::Structure = match caps_struct.parse() {
                        Ok(s) => s,
                        Err(e) => {
                            diagnostics::diag_error!("音频 caps 解析失败: {e}");
                            state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
                            return;
                        }
                    };
                    let mpegversion = structure.get::<i32>("mpegversion").unwrap_or(1);
                    if mpegversion != 1 && mpegversion != 4 {
                        diagnostics::diag_error!(
                            "不支持的音频编码: audio/mpeg mpegversion={mpegversion}"
                        );
                        state.error = Some(ProductionError::UnsupportedAudioCodec(
                            describe_codec_name(&caps_name),
                        ));
                        return;
                    }
                    // 音频编码由 caps 最终确认（描述符 hint 不再先行门控）：
                    // mpegversion=1 → MP2 转码链；mpegversion=4 → AAC 链
                    // （直通/转码由 aacparse_ts 的协商 caps 再行决策）
                    if !state.ts_audio_linked {
                        let (dst_pad, codec, codec_name) = if mpegversion == 1 {
                            (audio_sink_pad.clone(), AudioCodec::Mp2, "MP2")
                        } else {
                            (aac_ts_sink_pad.clone(), AudioCodec::Aac, "AAC")
                        };
                        if let Err(e) = pad.link(&dst_pad) {
                            diagnostics::diag_error!("链接音频 pad 失败: {e}");
                            state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
                            return;
                        }
                        state.ts_audio_linked = true;
                        state.ts_audio_codec = Some(codec);
                        diagnostics::diag_info!("音频流确认: {codec_name} ({caps_struct})");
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
                    diagnostics::diag_debug!("忽略非音视频 pad: {caps_name}");
                }
            });
        }

        Ok(Self {
            pipeline,
            appsrc: appsrc_opt,
            shared,
            rtsp_pad_handler,
            activity_epoch,
            last_rtp_activity_ms,
        })
    }

    /// 请求进入 PLAYING（不等待落地）。
    ///
    /// 动态 pad（tsdemux）未链接前管线会停在 PAUSED 等 preroll；
    /// 调用方随后推流 → pad 链接 → 数据流动 → `is_playing()` 变为 true。
    pub fn prepare(&self) -> Result<(), ProductionError> {
        self.pipeline.set_state(gst::State::Playing).map_err(|e| {
            diagnostics::diag_error!("媒体管线进入 PLAYING 失败: {e}");
            ProductionError::PipelineBuild("媒体流启动失败".into())
        })?;
        Ok(())
    }

    /// 管线是否已实际进入 PLAYING。
    pub fn is_playing(&self) -> bool {
        self.pipeline.current_state() == gst::State::Playing
    }

    /// 读取动态 pad 链接状态：返回 Ok(true) 表示某一形态的音视频 pad 已齐备；
    /// 回调内发生的编码验证/链接错误经此转为主循环错误。
    pub fn poll_link_state(&self) -> Result<bool, ProductionError> {
        let state = self.shared.lock().expect("链接状态锁中毒");
        if let Some(e) = &state.error {
            return Err(e.clone());
        }
        Ok(state.completed_shape().is_some())
    }

    /// 已完成的媒体形态（ poll_link_state 为 true 后调用）。
    pub fn completed_shape(&self) -> Result<MediaShape, ProductionError> {
        let state = self.shared.lock().expect("链接状态锁中毒");
        if let Some(e) = &state.error {
            return Err(e.clone());
        }
        state.completed_shape().ok_or_else(|| {
            diagnostics::diag_error!("链接完成后媒体形态缺失");
            ProductionError::PipelineRuntime("内部错误".into())
        })
    }

    /// TS 形态经 caps 确认的音频编码（pad-added 判定；未确认时为 None）。
    /// 描述符 hint 在 caps 前不反映真实编码，事件侧应以本值为准。
    pub fn confirmed_ts_audio(&self) -> Option<AudioCodec> {
        self.shared.lock().expect("链接状态锁中毒").ts_audio_codec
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
            diagnostics::diag_error!("RTP 路径推送时 appsrc 缺失");
            return Err(ProductionError::PipelineRuntime("内部错误".into()));
        };
        let buf = gst::Buffer::from_slice(data.to_vec());
        appsrc.push_buffer(buf).map(|_| ()).map_err(|e| {
            diagnostics::diag_error!("appsrc 推送失败: {e}");
            ProductionError::PipelineRuntime("媒体流中断".into())
        })
    }

    pub fn media_idle(&self) -> Duration {
        let last_ms = self.last_rtp_activity_ms.load(Ordering::Acquire);
        if last_ms == 0 {
            self.activity_epoch.elapsed()
        } else {
            self.activity_epoch
                .elapsed()
                .saturating_sub(Duration::from_millis(last_ms))
        }
    }

    /// 轮询总线：错误/EOS → 返回 Err；其余返回 Ok(false)。
    pub fn poll_bus(&self) -> Result<bool, ProductionError> {
        self.poll_bus_impl(None)
    }

    pub fn poll_bus_rtsp(
        &self,
        streams_established: bool,
        media_timeout: Duration,
    ) -> Result<bool, ProductionError> {
        self.poll_bus_impl(Some((streams_established, media_timeout)))
    }

    fn poll_bus_impl(&self, rtsp: Option<(bool, Duration)>) -> Result<bool, ProductionError> {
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
                    let error = err.error();
                    let dbg = err
                        .debug()
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "-".into());
                    let text = format!("{error} [{dbg}]");
                    // hlssink2 滚动删除旧分片失败（如被杀毒/索引瞬时占用）：
                    // 后果仅是旧分片残留（m3u8 已不引用），对播放无影响——
                    // 降级为告警、会话继续；其余总线错误仍致命
                    if is_fragment_delete_failure(&text) {
                        diagnostics::diag_warn!("hlssink2 旧分片删除失败（降级，会话继续）");
                        continue;
                    }
                    // 原始错误文本（含 GStreamer 调试信息）只进日志，不进用户可见错误
                    diagnostics::diag_error!(
                        "GStreamer 总线错误: {}",
                        crate::util::redact_diagnostic_text(&text)
                    );
                    if let Some((streams_established, media_timeout)) = rtsp {
                        let domain = error.domain();
                        let domain_name = domain.as_str().to_string();
                        return Err(crate::source::rtsp::classify_rtsp_error_details(
                            &text,
                            Some(domain_name.as_str()),
                            Some(error.code()),
                            streams_established,
                            media_timeout,
                        ));
                    }
                    if text.contains("Failed to write fragment") {
                        return Err(ProductionError::HlsOutput("本地分片写入失败".into()));
                    }
                    return Err(ProductionError::PipelineRuntime("媒体流错误".into()));
                }
                MessageView::Eos(..) => {
                    if rtsp.is_some() {
                        return Err(ProductionError::RtspSession("媒体流已结束".into()));
                    }
                    return Err(ProductionError::PipelineRuntime("媒体流已结束".into()));
                }
                MessageView::Warning(w) => {
                    diagnostics::diag_warn!(
                        "GStreamer 警告: {}",
                        crate::util::redact_diagnostic_text(&w.to_string())
                    );
                }
                _ => {}
            }
        }
        Ok(false)
    }

    /// 拆除管线（避免停止死锁）。
    /// RTSP 路径：set_state(NULL) 会让 rtspsrc 发送 TEARDOWN。
    pub fn shutdown(&mut self) {
        if let Some((rtsp, handler)) = self.rtsp_pad_handler.take() {
            rtsp.disconnect(handler);
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Drop for NormalizedPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// hlssink2 滚动删除旧分片失败的错误特征。上游无结构化错误码，只能按
/// 文本匹配；该失败的后果仅是旧分片残留（m3u8 已不引用），对播放无影响。
fn is_fragment_delete_failure(text: &str) -> bool {
    text.contains("Failed to delete fragment file")
}

/// AAC caps 是否满足统一输出规格（AAC-LC / 48kHz / 立体声）。
///
/// 字段缺失按未达标处理（转码兜底是安全默认）。ADTS 的 profile 字段理论
/// 上不排除"LC 核心 + 隐式 SBR"的 HE-AAC 伪装成 LC，但 caps 声明 48k
/// 输出率的情形与之罕见共存，按 caps 判定。
fn aac_caps_conforming(s: &gst::StructureRef) -> bool {
    s.name() == "audio/mpeg"
        && s.get::<String>("base-profile").as_deref() == Ok("lc")
        && s.get::<i32>("rate") == Ok(48000)
        && s.get::<i32>("channels") == Ok(2)
}

/// 安装 AAC 条件归一决策（TS 与 ES 路径共用）。
///
/// `src_pad` 是决策点的 src pad（aacparse 或其后的 queue）：caps 到达后
/// 判定——达标 → 直通汇入 `funnel_a`（request pad）；否则 → 喂给
/// `transcode_sink`（avdec_aac）走转码链归一。决策只发生一次（caps 可能
/// 重设，须防重复链接）；链接失败经共享状态转为主循环错误。
fn install_aac_branch_decision(
    src_pad: &gst::Pad,
    shared: &Arc<Mutex<SharedLinkState>>,
    funnel_a: &gst::Element,
    transcode_sink: &gst::Element,
    label: &'static str,
) {
    let shared_aac = Arc::clone(shared);
    let funnel_a_el = funnel_a.clone();
    let transcode_sink_pad = transcode_sink
        .static_pad("sink")
        .expect("avdec_aac sink pad");
    src_pad.connect_notify(Some("caps"), move |pad, _| {
        let Some(caps) = pad.current_caps() else {
            return;
        };
        let mut state = shared_aac.lock().expect("链接状态锁中毒");
        if state.aac_branch_decided {
            return;
        }
        let Some(s) = caps.structure(0) else {
            return;
        };
        let conforming = aac_caps_conforming(s);
        state.aac_branch_decided = true;
        let result = if conforming {
            match funnel_a_el.request_pad_simple("sink_%u") {
                Some(dp) => pad.link(&dp).map(|_| ()),
                None => Err(gst::PadLinkError::WrongHierarchy),
            }
        } else {
            pad.link(&transcode_sink_pad).map(|_| ())
        };
        match result {
            Ok(()) => diagnostics::diag_info!(
                "{label} 分支决策: {} ({caps})",
                if conforming { "直通" } else { "转码归一" }
            ),
            Err(e) => {
                diagnostics::diag_error!("{label} 分支链接失败: {e:?}");
                state.error = Some(ProductionError::PipelineBuild("内部错误".into()));
            }
        }
    });
}

/// H.264 byte-stream AU 是否含 SPS NAL（type 7）。
fn buffer_contains_sps(buffer: &gst::BufferRef) -> bool {
    buffer
        .map_readable()
        .map(|map| bytes_contain_sps(map.as_slice()))
        .unwrap_or(false)
}

/// 扫描全部起始码（3 字节 `00 00 01` 或 4 字节 `00 00 00 01`）找 SPS NAL。
///
/// 不只看首个 NAL：广播流的 IDR AU 通常为 `[AUD, SPS, PPS, SEI…, IDR]`，
/// SPS 不在首位。起始码后的 NAL 头字节低 5 位为 nal_unit_type；不依赖
/// SPS 内容合法性。
fn bytes_contain_sps(d: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 {
            if d[i + 2] == 1 {
                if d[i + 3] & 0x1F == 7 {
                    return true;
                }
                i += 4;
                continue;
            }
            if i + 5 <= d.len() && d[i + 2] == 0 && d[i + 3] == 1 {
                if d[i + 4] & 0x1F == 7 {
                    return true;
                }
                i += 5;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// 视频时间戳归一：PTS 缺失的 AU 按最近一次双有效帧的差值 Δ 补 PTS=DTS+Δ。
///
/// 返回应写入的 PTS（None = 保持原值不动）。语义（splitmuxsink 断言崩溃
/// 修复的核心，见 build 内"分片边界保护"注释）：
/// - PTS/DTS 双有效：更新 Δ（仅接受 Δ≥0；PTS<DTS 属非法时间轴，忽略）；
/// - 仅 DTS：**无条件**返回 `DTS + max(Δ,0)`——PTS=DTS 与 muxer 缺 PTS 的
///   缺省语义一致；若允许 Δ=0 时不补，Δ 在 0 与 GOP 延迟间跳变的流会在
///   Δ 恰滚到 0 时令 splitmuxsink 的 DTS 闸门再次失效而崩溃；
/// - 两者皆缺：不动（无时间信息可依据）。
fn video_pts_normalized(pts: Option<u64>, dts: Option<u64>, delta: &mut i64) -> Option<u64> {
    match (pts, dts) {
        (Some(p), Some(d)) => {
            let new_delta = p.wrapping_sub(d) as i64;
            if new_delta >= 0 {
                *delta = new_delta;
            }
            None
        }
        (None, Some(d)) => Some(d.wrapping_add((*delta).max(0) as u64)),
        _ => None,
    }
}

fn make_element(name: &str) -> Result<gst::Element, ProductionError> {
    gst::ElementFactory::make(name).build().map_err(|e| {
        diagnostics::diag_error!("创建 GStreamer 元素 {name} 失败: {e}");
        ProductionError::PipelineBuild("媒体组件缺失".into())
    })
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
    diagnostics::diag_debug!(
        "RTSP 请求缺 query，重写 URI: {}",
        crate::util::sanitize_rtsp_url(&uri_str)
    );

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
    diagnostics::diag_debug!("RTSP URI 重写完成");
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
        return Err(ProductionError::HlsOutput("会话目录不存在".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        NormalizedPipeline, bytes_contain_sps, is_fragment_delete_failure, video_pts_normalized,
    };

    #[test]
    #[ignore = "需要本机 GStreamer：RTSP 管线销毁回归"]
    fn rtsp_pipeline_releases_after_shutdown() {
        use crate::config::RtspSourceConfig;
        use crate::descriptor::{HlsOutputSpec, SourceDescriptor};
        use crate::source::HlsTarget;
        use gstreamer::prelude::*;

        crate::ensure_gstreamer().expect("GStreamer 初始化");
        let dir = std::env::temp_dir().join(format!("zapit-pipeline-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        let target = HlsTarget {
            playlist_path: dir.join("index.m3u8"),
            segment_pattern: dir.join("seg%05d.ts"),
            spec: HlsOutputSpec::default(),
        };
        let config =
            RtspSourceConfig::from_rtsp_url("rtsp://127.0.0.1:554/stream").expect("合法 RTSP 配置");
        let mut pipeline = NormalizedPipeline::build(
            &target,
            &SourceDescriptor::h264_mp2_ts(),
            &super::PipelineSource::Rtsp(config),
        )
        .expect("构建 RTSP 管线");
        let pipeline_weak = pipeline.pipeline.downgrade();
        let rtsp_weak = pipeline
            .rtsp_pad_handler
            .as_ref()
            .expect("RTSP handler")
            .0
            .downgrade();

        pipeline.shutdown();
        drop(pipeline);

        assert!(pipeline_weak.upgrade().is_none(), "pipeline 仍被引用");
        assert!(rtsp_weak.upgrade().is_none(), "rtspsrc 仍被引用");
        std::fs::remove_dir_all(&dir).expect("清理测试目录");
    }

    #[test]
    fn matches_fragment_delete_failure_and_only_that() {
        let sample = "Failed to delete fragment file 'C:\\x\\seg00000.ts': \
                      Error removing file: Invalid argument. \
                      [../ext/hls/gsthlssink2.c(483): gst_hls_sink2_handle_message ()]";
        assert!(is_fragment_delete_failure(sample));
        assert!(!is_fragment_delete_failure(
            "Internal data stream error. [gstbasesrc.c]"
        ));
        assert!(!is_fragment_delete_failure(
            "Failed to write fragment file 'C:\\x\\seg00006.ts' [gsthlssink2.c]"
        ));
    }

    fn au(nal_types: &[u8]) -> Vec<u8> {
        // 每 NAL 用 4 字节起始码，后跟 type 头字节与 2 字节占位
        let mut v = Vec::new();
        for &t in nal_types {
            v.extend_from_slice(&[0, 0, 0, 1, t, 0xAA, 0xBB]);
        }
        v
    }

    #[test]
    fn sps_detection_scans_all_nals_and_start_code_lengths() {
        // 非 IDR AU（AUD+SEI+slice）：无 SPS
        assert!(!bytes_contain_sps(&au(&[0x09, 0x06, 0x61])));
        // IDR au：SPS 在第 2 位（CCTV3 实测形态 [AUD,SPS,PPS,SPS,PPS,SEI,SEI,IDR]）
        assert!(bytes_contain_sps(&au(&[
            0x09, 0x67, 0x68, 0x67, 0x68, 0x06, 0x06, 0x65
        ])));
        // SPS 在首位
        assert!(bytes_contain_sps(&au(&[0x67, 0x68, 0x65])));
        // 3 字节起始码
        assert!(bytes_contain_sps(&[0, 0, 1, 0x09, 0, 0, 1, 0x67, 0]));
        // type 7 但 nal_ref_idc 不同（0x27 = ref_idc 1, type 7）
        assert!(bytes_contain_sps(&au(&[0x09, 0x27])));
        // type 8 PPS / type 5 IDR 不算 SPS
        assert!(!bytes_contain_sps(&au(&[0x68, 0x65])));
        // 过短 buffer
        assert!(!bytes_contain_sps(&[0, 0]));
    }

    #[test]
    fn video_pts_normalization_fills_missing_pts_with_tracked_delta() {
        // 双有效帧：更新 Δ（B 帧延迟 40ms），不产生写入
        let mut delta = 0i64;
        assert_eq!(
            video_pts_normalized(Some(2_000_000), Some(1_000_000), &mut delta),
            None
        );
        assert_eq!(delta, 1_000_000);
        // 仅 DTS：无条件补 PTS=DTS+Δ（湖北卫视形态：拆帧后第二帧缺 PTS）
        assert_eq!(
            video_pts_normalized(None, Some(1_500_000), &mut delta),
            Some(2_500_000)
        );
        // Δ=0（CCTV1 形态）：仍补 PTS=DTS（无条件是修复关键——Δ 跳变流
        // 会在 Δ 恰滚到 0 时令 splitmuxsink 的 DTS 闸门再次失效）
        let mut delta0 = 0i64;
        assert_eq!(
            video_pts_normalized(None, Some(900_000), &mut delta0),
            Some(900_000)
        );
        // 双有效但 PTS<DTS（非法时间轴）：Δ 保持原值不更新
        let mut delta = 40_000_000i64;
        assert_eq!(
            video_pts_normalized(Some(1_000_000), Some(2_000_000), &mut delta),
            None
        );
        assert_eq!(delta, 40_000_000);
        // 两者皆缺：不动
        assert_eq!(video_pts_normalized(None, None, &mut delta), None);
    }
}
