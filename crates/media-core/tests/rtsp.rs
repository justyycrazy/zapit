//! 集成测试：本地模拟 RTSP 服务 → media-core RTSP 生产链。
//!
//! 运行条件：本机 GStreamer。用例一律标 `#[ignore]`——默认 `cargo test`
//! 只编译不运行（不虚报通过），用例清单由脚本自动枚举。**请用
//! `scripts/run_gated_tests.sh` 运行**（逐用例独立进程）——整套房在
//! 单进程内运行会挂死/堆损坏（见 docs/BUILD.md 已知问题 2）。
//!
//! 覆盖矩阵：
//! - TCP 成功（真实 gst-rtsp-server，MP2T 工厂）→ 全链 HLS + 停止
//! - Auto 成功（同服务器，默认协商）
//! - 视频-only H.264 ES（真实服务器）→ MissingStreams 精确分类
//! - 连接拒绝（无监听端口）
//! - Transport 不支持（假服务器 SETUP → 461）
//! - PLAY 成功但无 RTP（假服务器握手后静默）
//! - 401 认证失败 → AuthFailed 分类（独立凭据输入）
//! - 多 slice ES AU 对齐回归（x264enc sliced-threads，锁定 ad2df18）
//! - 规格归一化回归（44.1kHz/单声道 MP2 源 → 输出 AAC 48k/立体声）
//! - TS 中 AAC 条件归一：达标（LC/48k/2ch）直通；非达标（44.1k/单声道）转码归一
//! - ES 中 AAC 条件归一：达标直通；非达标转码归一（与 TS 同一机制）
//! - ES 视频 SPS 门控：长 GOP 中途加入时放行（depay 从 SDP 注入 SPS）
//! - 稳健性回归：hlssink2 旧分片删除失败 → 降级为告警，会话存活
//! - 认证失败（假服务器始终 401）
//!
//! 真实 RTSP 服务测试须在获得确认后单独进行。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use media_core::config::{RtspSourceConfig, SourceConfig, TransportMode};
use media_core::error::ProductionError;
use media_core::{AudioCodec, HlsOutputSpec, HlsTarget, ProductionEvent, start_production};

fn init_logging() {
    use gstreamer::glib::prelude::StaticType as _;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(true)
        .try_init();
    // 经 media_core 初始化：它先把 GST_PLUGIN_SYSTEM_PATH 指向 build.rs 定向
    // 复制的插件目录（隔离全量系统插件目录里会损坏堆的 gstpython.dll），
    // 再执行 GStreamer 初始化。
    media_core::ensure_gstreamer().expect("gstreamer init");
    // 向默认注册表补注册 appsrc/appsink 元素工厂。产品经
    // gst_app::AppSrc::builder（库 GType 直接实例化）不需要插件注册，
    // 但本文件的 in-process gst-rtsp-server 以
    // gst_element_factory_make("appsink") 创建 TCP 推流 sink，需要
    // factory——用官方 gst_element_register(NULL 插件) 补注册 gst_app
    // 库类型，避免为此随产品分发 gstapp.dll（同一份 C 实现，仅补
    // 注册入口）。
    gstreamer::Element::register(
        None::<&gstreamer::Plugin>,
        "appsrc",
        gstreamer::Rank::PRIMARY,
        gstreamer_app::AppSrc::static_type(),
    )
    .expect("补注册 appsrc 元素工厂");
    gstreamer::Element::register(
        None::<&gstreamer::Plugin>,
        "appsink",
        gstreamer::Rank::PRIMARY,
        gstreamer_app::AppSink::static_type(),
    )
    .expect("补注册 appsink 元素工厂");
}

/// 选一个本地空闲端口。用 **TCP** 探测：gst-rtsp-server 监听的是 TCP
/// 控制信道，UDP 空闲不代表同一号 TCP 空闲。pick→close→bind 之间仍有
/// 被抢占窗口，由 `spawn_rtsp_server` 的重试兜底。
fn pick_free_tcp_port() -> u16 {
    let s = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定随机 TCP 端口");
    s.local_addr().expect("读取端口").port()
}

// ==================== 真实 gst-rtsp-server 模拟源 ====================

/// MP2T 工厂（H.264 + MP2 封装进 MPEG-TS，贴近受支持格式）。
const MP2T_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! \
    h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay name=pay0 pt=33 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_mp2 bitrate=128000 ! mux. )";

const PAUSABLE_MP2T_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! \
    h264parse config-interval=-1 ! mpegtsmux name=mux ! valve name=media_valve drop=false ! \
    rtpmp2tpay name=pay0 pt=33 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_mp2 bitrate=128000 ! mux. )";

/// H.264 ES 视频-only 工厂（无音频：验证 ES 形态缺流的诊断路径）。
const H264_ES_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=400000 ! \
    rtph264pay name=pay0 pt=96 )";

/// AAC-in-TS 工厂（AAC-LC 48kHz/立体声：达标 → 直通分支）。
const MP2T_LAUNCH_AAC: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! \
    h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay name=pay0 pt=33 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! mux. )";

/// 非达标 AAC-in-TS 工厂（44.1kHz/单声道 → 转码归一分支）。
const MP2T_LAUNCH_AAC_44K_MONO: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! \
    h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay name=pay0 pt=33 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=44100,channels=1 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! mux. )";

/// 44.1kHz/单声道 MP2 工厂：规格归一化回归的非 48k/非立体声输入形态。
const MP2T_LAUNCH_44K_MONO: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! \
    h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay name=pay0 pt=33 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=44100,channels=1 ! \
    audioconvert ! avenc_mp2 bitrate=128000 ! mux. )";

/// 在本地线程启动 gst-rtsp-server，返回 (端口, 主循环句柄)。
/// 随机端口存在被系统抢占的窗口（pick→close→bind 之间），attach 失败时
/// 换新端口重试。
fn spawn_rtsp_server(launch: &str) -> (u16, gstreamer::glib::MainLoop) {
    use gstreamer_rtsp_server::prelude::*;

    for _ in 0..10 {
        let server = gstreamer_rtsp_server::RTSPServer::new();
        server.set_address("127.0.0.1");
        let mounts = server.mount_points().expect("挂载点");
        let factory = gstreamer_rtsp_server::RTSPMediaFactory::new();
        factory.set_launch(launch);
        factory.set_shared(true);
        mounts.add_factory("/stream", factory);

        let port = pick_free_tcp_port();
        server.set_service(&port.to_string());

        let main_loop = gstreamer::glib::MainLoop::new(None, false);
        let ctx = main_loop.context();
        if server.attach(Some(&ctx)).is_err() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let ml = main_loop.clone();
        std::thread::Builder::new()
            .name("rtsp-sim-server".into())
            .spawn(move || ml.run())
            .expect("启动服务线程");
        return (port, main_loop);
    }
    panic!("spawn_rtsp_server: attach 重试超时（端口持续被占）");
}

fn spawn_pausable_rtsp_server() -> (
    u16,
    gstreamer::glib::MainLoop,
    std::sync::Arc<std::sync::Mutex<Option<gstreamer::Element>>>,
) {
    use gstreamer_rtsp_server::prelude::*;

    let valve = std::sync::Arc::new(std::sync::Mutex::new(None));
    for _ in 0..10 {
        let server = gstreamer_rtsp_server::RTSPServer::new();
        server.set_address("127.0.0.1");
        let mounts = server.mount_points().expect("挂载点");
        let factory = gstreamer_rtsp_server::RTSPMediaFactory::new();
        factory.set_launch(PAUSABLE_MP2T_LAUNCH);
        factory.set_shared(true);
        let valve_slot = std::sync::Arc::clone(&valve);
        factory.connect_media_constructed(move |_factory, media| {
            let element = media.element();
            let Ok(pipeline) = element.dynamic_cast::<gstreamer::Bin>() else {
                return;
            };
            let media_valve = pipeline.by_name("media_valve").expect("media_valve");
            *valve_slot.lock().expect("valve 锁") = Some(media_valve);
        });
        mounts.add_factory("/stream", factory);

        let port = pick_free_tcp_port();
        server.set_service(&port.to_string());
        let main_loop = gstreamer::glib::MainLoop::new(None, false);
        if server.attach(Some(&main_loop.context())).is_err() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let ml = main_loop.clone();
        std::thread::Builder::new()
            .name("rtsp-pausable-server".into())
            .spawn(move || {
                let _keep_alive = server;
                ml.run();
            })
            .expect("启动服务线程");
        return (port, main_loop, valve);
    }
    panic!("spawn_pausable_rtsp_server: attach 重试超时");
}

// ==================== 假 RTSP 服务器（负路径） ====================

#[derive(Debug, Clone, Copy, PartialEq)]
enum FakeMode {
    /// 全部响应 401（认证失败）
    Auth,
    /// SETUP 响应 461（Transport 不支持）
    TransportDeny,
    /// 正常握手到 PLAY 后静默（无 RTP 数据）
    PlaySilent,
}

struct FakeRequest {
    method: String,
    cseq: String,
}

fn read_rtsp_request(stream: &mut TcpStream) -> Option<FakeRequest> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    // 读到 \r\n\r\n 为止（请求头结束）
    loop {
        match stream.read(&mut byte) {
            Ok(1) => {
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    break;
                }
                if buf.len() > 16 * 1024 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    let first = lines.next()?;
    let method = first.split_whitespace().next()?.to_string();
    let cseq = lines
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("CSeq")
                .then(|| v.trim().to_string())
        })
        .next()
        .unwrap_or_else(|| "0".into());
    Some(FakeRequest { method, cseq })
}

fn rtsp_response(status: &str, cseq: &str, extra: &str, body: &str) -> Vec<u8> {
    format!(
        "RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{extra}Content-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes()
}

fn sdp_body() -> String {
    // payload 33 = MP2T（静态分配，无需 rtpmap）；port 0 = interleaved 由 SETUP 决定
    "v=0\r\n\
     o=- 123 1 IN IP4 127.0.0.1\r\n\
     s=FakeRTSP\r\n\
     m=video 0 RTP/AVP 33\r\n\
     c=IN IP4 0.0.0.0\r\n\
     a=control:stream0\r\n"
        .to_string()
}

fn handle_fake_conn(mut stream: TcpStream, mode: FakeMode) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    loop {
        let Some(req) = read_rtsp_request(&mut stream) else {
            return;
        };
        let resp: Vec<u8> = match (mode, req.method.as_str()) {
            (FakeMode::Auth, _) => rtsp_response(
                "401 Unauthorized",
                &req.cseq,
                "WWW-Authenticate: Basic realm=\"zapit\"\r\n",
                "",
            ),
            (FakeMode::TransportDeny, "SETUP") => {
                rtsp_response("461 Unsupported transport", &req.cseq, "", "")
            }
            (_, "OPTIONS") => rtsp_response(
                "200 OK",
                &req.cseq,
                "Public: OPTIONS, DESCRIBE, SETUP, TEARDOWN, PLAY, PAUSE\r\n",
                "",
            ),
            (_, "DESCRIBE") => rtsp_response(
                "200 OK",
                &req.cseq,
                "Content-Type: application/sdp\r\n",
                &sdp_body(),
            ),
            (_, "SETUP") => rtsp_response(
                "200 OK",
                &req.cseq,
                "Session: 12345678;timeout=30\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n",
                "",
            ),
            (_, "PLAY") => rtsp_response("200 OK", &req.cseq, "Session: 12345678\r\n", ""),
            (_, "TEARDOWN") => rtsp_response("200 OK", &req.cseq, "", ""),
            (_, _) => rtsp_response("200 OK", &req.cseq, "", ""),
        };
        if stream.write_all(&resp).is_err() {
            return;
        }
    }
}

fn spawn_fake_server(mode: FakeMode) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定假服务器端口");
    let port = listener.local_addr().expect("端口").port();
    std::thread::Builder::new()
        .name("fake-rtsp".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => {
                        let _ = std::thread::Builder::new()
                            .name("fake-rtsp-conn".into())
                            .spawn(move || handle_fake_conn(s, mode));
                    }
                    Err(_) => return,
                }
            }
        })
        .expect("启动假服务器线程");
    port
}

// ==================== 测试辅助 ====================

struct EventOutcome {
    descriptor: bool,
    running: bool,
    stopped: bool,
    failed: Option<ProductionError>,
}

fn rtsp_config(port: u16, transport: TransportMode, media_timeout: Duration) -> SourceConfig {
    SourceConfig::Rtsp(RtspSourceConfig {
        url: format!("rtsp://127.0.0.1:{port}/stream"),
        transport,
        payload_mode: Default::default(),
        media_timeout,
        user_id: None,
        user_pw: None,
    })
}

fn hls_target(dir: &std::path::Path) -> HlsTarget {
    HlsTarget {
        playlist_path: dir.join("index.m3u8"),
        segment_pattern: dir.join("seg%05d.ts"),
        spec: HlsOutputSpec::default(),
    }
}

fn hls_ready(dir: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("index.m3u8")) else {
        return false;
    };
    text.lines().map(str::trim).any(|l| {
        !l.is_empty() && !l.starts_with('#') && {
            dir.join(l).metadata().map(|m| m.len() > 0).unwrap_or(false)
        }
    })
}

/// 轮询事件直至断言条件满足或超时。
fn wait_events(
    handle: &media_core::ProductionHandle,
    deadline: Instant,
    mut on_event: impl FnMut(&ProductionEvent) -> bool,
) {
    while Instant::now() < deadline {
        match handle.events.try_recv() {
            Ok(ev) => {
                eprintln!("[事件] {ev:?}");
                if on_event(&ev) {
                    return;
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

// ==================== TS 中 AAC：条件归一 ====================

/// AAC-in-TS 全链用例骨架：跑通生产后断言描述符音频编码与输出分片规格。
fn run_aac_ts_case(case_id: &str, launch: &str, expect_spec: (i32, i32)) {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(launch);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-{case_id}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut running = false;
    let mut audio_codec = None;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::DescriptorReady(d) => {
            audio_codec = Some(d.audio);
            false
        }
        ProductionEvent::Running => {
            running = true;
            true
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(running, "{case_id}: 未达 Running: {failed:?}");
    assert_eq!(
        audio_codec,
        Some(AudioCodec::Aac),
        "{case_id}: 描述符音频编码应为 AAC（caps 现场确认）"
    );

    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir), "{case_id}: HLS 未就绪");

    handle.stop();
    let stop_deadline = Instant::now() + Duration::from_secs(15);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        match handle.events.try_recv() {
            Ok(ProductionEvent::Stopped) => {
                stopped = true;
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(stopped, "{case_id}: 停止后未收到 Stopped");

    let segment = last_segment(&dir).expect("无分片");
    let (rate, channels) =
        probe_aac_spec(&segment).expect("分片内未解析到带 rate/channels 的音频 caps");
    assert_eq!((rate, channels), expect_spec, "{case_id}: 输出音频规格不符");

    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_aac_ts_passthrough() {
    // AAC-LC 48k/2ch 源：达标 → 直通分支（输出规格与源一致）
    run_aac_ts_case("aacts-pass", MP2T_LAUNCH_AAC, (48000, 2));
    eprintln!("PASS: AAC-in-TS 达标源直通（描述符 AAC + 48k/2ch）");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_aac_ts_transcoded() {
    // 44.1kHz/单声道 AAC 源：未达标 → 转码归一分支（输出必须为 48k/2ch；
    // 若误走直通，输出将是 44100/1，断言即失败）
    run_aac_ts_case("aacts-trans", MP2T_LAUNCH_AAC_44K_MONO, (48000, 2));
    eprintln!("PASS: AAC-in-TS 非达标源转码归一（44100/1 → 48k/2ch）");
}

// ==================== 规格归一化回归 ====================

/// 播放列表中最后一个分片（写入最完整）的路径。
fn last_segment(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let text = std::fs::read_to_string(dir.join("index.m3u8")).ok()?;
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|name| dir.join(name))
}

/// 重放一个 MPEG-TS 分片，实测音频输出 (采样率, 声道数)。
/// 经 filesrc → tsdemux → queue → aacparse → fakesink（视频 → fakesink
/// 兜底），在 aacparse 输出侧 sink pad 上捕获协商 caps——aacparse 解析
/// ADTS 头后会在 caps 给出 rate/channels。不引入 pbutils 依赖，也不扩
/// 插件白名单（filesrc/typefind 为白名单内既有元件）。
fn probe_aac_spec(segment: &std::path::Path) -> Option<(i32, i32)> {
    use gstreamer::prelude::*;
    use std::sync::{Arc, Mutex};

    let pipeline = gstreamer::Pipeline::new();
    let src = gstreamer::ElementFactory::make("filesrc")
        .name("spec-probe-src")
        .property("location", segment.to_string_lossy().to_string())
        .build()
        .ok()?;
    let demux = gstreamer::ElementFactory::make("tsdemux")
        .name("spec-probe-demux")
        .build()
        .ok()?;
    let audio_queue = gstreamer::ElementFactory::make("queue").build().ok()?;
    let video_queue = gstreamer::ElementFactory::make("queue").build().ok()?;
    let aacparse = gstreamer::ElementFactory::make("aacparse").build().ok()?;
    let audio_sink = gstreamer::ElementFactory::make("fakesink").build().ok()?;
    let video_sink = gstreamer::ElementFactory::make("fakesink").build().ok()?;
    audio_sink.set_property("sync", false);
    video_sink.set_property("sync", false);

    pipeline.add(&src).ok()?;
    pipeline.add(&demux).ok()?;
    pipeline.add(&audio_queue).ok()?;
    pipeline.add(&video_queue).ok()?;
    pipeline.add(&aacparse).ok()?;
    pipeline.add(&audio_sink).ok()?;
    pipeline.add(&video_sink).ok()?;
    src.link(&demux).ok()?;
    audio_queue.link(&aacparse).ok()?;
    aacparse.link(&audio_sink).ok()?;
    video_queue.link(&video_sink).ok()?;

    // tsdemux 动态 pad：音频 → 解析链；其余（视频）→ 队列 → fakesink 兜底。
    // 两支都必须经 queue：tsdemux 单线程顺序推 pad，直连 fakesink 会在
    // 预滚 push 上阻塞、饿死另一支（与生产管线拓扑同一约束）
    demux.connect_pad_added(move |_d, pad| {
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let is_audio = caps.iter().any(|s| s.name().starts_with("audio"));
        let sink = if is_audio {
            audio_queue.static_pad("sink")
        } else {
            video_queue.static_pad("sink")
        };
        if let Some(sink) = sink {
            let _ = pad.link(&sink);
        }
    });

    // 在 aacparse 输出侧 sink pad 上捕获协商 caps（含解析出的 rate/channels）
    let found: Arc<Mutex<Option<(i32, i32)>>> = Arc::new(Mutex::new(None));
    let sink_pad = audio_sink.static_pad("sink")?;
    let found_capture = found.clone();
    sink_pad.connect_notify(Some("caps"), move |pad, _| {
        if let Some(caps) = pad.current_caps()
            && let Some(s) = caps.structure(0)
            && let (Ok(rate), Ok(channels)) = (s.get::<i32>("rate"), s.get::<i32>("channels"))
        {
            *found_capture.lock().expect("caps 锁") = Some((rate, channels));
        }
    });

    pipeline.set_state(gstreamer::State::Playing).ok()?;

    let deadline = Instant::now() + Duration::from_secs(15);
    let result = loop {
        if let Some(spec) = *found.lock().expect("caps 锁") {
            break Some(spec);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = pipeline.set_state(gstreamer::State::Null);
    result
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_mp2_44100_mono_normalized() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(MP2T_LAUNCH_44K_MONO);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-44k-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut running = false;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Running => {
            running = true;
            true
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(running, "未达 Running: {failed:?}");

    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir), "HLS 未就绪");

    // 先停生产再探测：探针会持打开分片文件，与 hlssink2 滚动删除并发
    // 会撞文件锁（Windows 上表现为删除报错），且探测只需文件不需活流
    handle.stop();
    let stop_deadline = Instant::now() + Duration::from_secs(15);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        match handle.events.try_recv() {
            Ok(ProductionEvent::Stopped) => {
                stopped = true;
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(stopped, "停止后未收到 Stopped");

    // 核心断言：44.1kHz/单声道 MP2 源 → 输出 AAC 必须归一化 48kHz/立体声
    let segment = last_segment(&dir).expect("无分片");
    let (rate, channels) =
        probe_aac_spec(&segment).expect("分片内未解析到带 rate/channels 的音频 caps");
    assert_eq!(rate, 48000, "采样率未归一化（capsfilter 未生效？）");
    assert_eq!(channels, 2, "声道未归一化（capsfilter 未生效？）");

    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    eprintln!("PASS: 44.1k/单声道 MP2 → AAC 48k/立体声（规格归一化）");
}

// ==================== 稳健性：分片删除失败不杀会话 ====================

#[cfg(windows)]
#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_fragment_delete_survives() {
    use std::os::windows::fs::OpenOptionsExt;

    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(MP2T_LAUNCH);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-delfail-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut running = false;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Running => {
            running = true;
            true
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(running, "未达 Running: {failed:?}");

    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir), "HLS 未就绪");

    // 以"允许读写、不允许删除"的共享模式持有最旧分片——等价于
    // 杀毒/索引器在滚动删除时刻的瞬时占用（Rust std 默认共享含
    // DELETE，须显式收紧才能复现删除失败）
    let oldest = dir.join("seg00000.ts");
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1 | 0x2)
        .open(&oldest)
        .expect("打开最旧分片（占用句柄）");

    // 跨过滚动删除触发点：seg00006 出现意味着 seg00005 已收尾、
    // 对 seg00000 的删除尝试必然已发生。断言会话未被误杀、持续产出
    let window = Instant::now() + Duration::from_secs(35);
    let mut failed_during_window = None;
    while Instant::now() < window {
        match handle.events.try_recv() {
            Ok(ProductionEvent::Failed(e)) => {
                failed_during_window = Some(e);
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
        if dir.join("seg00006.ts").exists() {
            break;
        }
    }
    drop(holder);
    assert!(
        failed_during_window.is_none(),
        "分片删除失败被误判为致命错误: {:?}",
        failed_during_window
    );
    assert!(
        oldest.exists(),
        "seg00000 已被删除——未真正复现删除失败，降级路径未被覆盖"
    );
    assert!(
        dir.join("seg00005.ts").exists(),
        "滚动删除窗口内未产出第 6 片，会话疑似停滞"
    );

    handle.stop();
    let stop_deadline = Instant::now() + Duration::from_secs(15);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        match handle.events.try_recv() {
            Ok(ProductionEvent::Stopped) => {
                stopped = true;
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(stopped, "停止后未收到 Stopped");
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    eprintln!("PASS: 旧分片删除失败降级为告警，会话存活并持续产出");
}

// ==================== 正路径：TCP 成功 → 全链 ====================

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_tcp_full_chain() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(MP2T_LAUNCH);

    let dir = std::env::temp_dir().join(format!("zapit-rtsp-itest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut outcome = EventOutcome {
        descriptor: false,
        running: false,
        stopped: false,
        failed: None,
    };
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::DescriptorReady(_) => {
            outcome.descriptor = true;
            false
        }
        ProductionEvent::Running => {
            outcome.running = true;
            false
        }
        ProductionEvent::Failed(e) => {
            outcome.failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(outcome.failed.is_none(), "生产失败: {:?}", outcome.failed);
    assert!(outcome.descriptor, "未收到 DescriptorReady");
    assert!(outcome.running, "未收到 Running");
    // HLS 就绪
    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir), "HLS 未就绪");

    // TEARDOWN/停止收敛
    handle.stop();
    let stop_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < stop_deadline {
        match handle.events.try_recv() {
            Ok(ProductionEvent::Stopped) => {
                outcome.stopped = true;
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(outcome.stopped, "停止后未收到 Stopped（TEARDOWN 收敛）");
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    eprintln!("PASS: RTSP/TCP → HLS 全链（Descriptor/Running/HLS/停止收敛）");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_media_timeout_after_running() {
    use gstreamer::prelude::*;

    init_logging();
    let (port, loop_, valve) = spawn_pausable_rtsp_server();
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-drop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");
    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(2)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let mut running = false;
    wait_events(&handle, Instant::now() + Duration::from_secs(45), |ev| {
        if matches!(ev, ProductionEvent::Running) {
            running = true;
            true
        } else {
            false
        }
    });
    assert!(running, "初始媒体未达 Running");
    let mut media_valve = None;
    for _ in 0..50 {
        if let Some(value) = valve.lock().expect("valve 锁").take() {
            media_valve = Some(value);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let media_valve = media_valve.expect("媒体 valve");
    media_valve.set_property("drop", true);

    let mut failed = None;
    wait_events(&handle, Instant::now() + Duration::from_secs(10), |ev| {
        if let ProductionEvent::Failed(error) = ev {
            failed = Some(error.clone());
            true
        } else {
            false
        }
    });
    assert!(
        matches!(failed, Some(ProductionError::RtspTimeout(_))),
        "媒体中断分类不符: {failed:?}"
    );
    handle.stop();
    handle.join();
    std::fs::remove_dir_all(&dir).expect("生产销毁后应可删除会话目录");
    loop_.quit();
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_auto_negotiates() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(MP2T_LAUNCH);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-auto-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Auto, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut ok = false;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Running => {
            ok = true;
            true
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(ok, "Auto 未达 Running: {failed:?}");
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    eprintln!("PASS: RTSP/Auto 协商 → Running");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_udp_mode_explicit() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(MP2T_LAUNCH);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-udp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Udp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut ok = false;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Running => {
            ok = true;
            true
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    assert!(ok, "受控环回 UDP 未达 Running: {failed:?}");
    eprintln!("PASS: RTSP/UDP 显式模式 → Running");
}

/// H.264+AAC ES 工厂（RTSP ES 直推：两条独立 RTP 流，非 MPEG-TS）。
const H264_AAC_ES_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 ! \
    rtph264pay name=pay0 pt=96 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! rtpmp4gpay name=pay1 pt=97 )";

/// 非达标 AAC ES 工厂（44.1kHz/单声道 → 转码归一分支）。
const H264_AAC_ES_LAUNCH_44K_MONO: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 ! \
    rtph264pay name=pay0 pt=96 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=44100,channels=1 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! rtpmp4gpay name=pay1 pt=97 )";

/// 长 GOP（10s）且流内不重复 SPS 的 ES 工厂：模拟真实 RTSP 源——SDP 带
/// sprop-parameter-sets，流内仅首个 IDR 前有 SPS。验证 ES 视频 SPS 门控
/// 在"加入点远离 IDR"时仍能放行（rtph264depay 从 SDP codec_data 注入 SPS）。
const H264_AAC_ES_LAUNCH_LONG_GOP: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=250 ! \
    rtph264pay name=pay0 pt=96 config-interval=0 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! rtpmp4gpay name=pay1 pt=97 )";

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_es_h264_aac_full_chain() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(H264_AAC_ES_LAUNCH);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-es-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut descriptor_audio = None;
    let mut running = false;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::DescriptorReady(d) => {
            descriptor_audio = Some(d.audio);
            false
        }
        ProductionEvent::Running => {
            running = true;
            false
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(failed.is_none(), "生产失败: {failed:?}");
    assert_eq!(
        descriptor_audio,
        Some(media_core::AudioCodec::Aac),
        "ES 形态描述符音频应为 AAC"
    );
    assert!(running, "未达 Running");
    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir), "HLS 未就绪");
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    eprintln!("PASS: RTSP ES（H264+AAC）→ HLS 全链");
}

// ==================== ES 音频条件归一 ====================

/// ES 全链用例骨架：跑通生产后断言描述符音频编码与输出分片规格。
fn run_es_aac_case(case_id: &str, launch: &str, expect_spec: (i32, i32)) {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(launch);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-{case_id}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut running = false;
    let mut audio_codec = None;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::DescriptorReady(d) => {
            audio_codec = Some(d.audio);
            false
        }
        ProductionEvent::Running => {
            running = true;
            true
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(running, "{case_id}: 未达 Running: {failed:?}");
    assert_eq!(
        audio_codec,
        Some(AudioCodec::Aac),
        "{case_id}: 描述符音频应为 AAC"
    );

    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir), "{case_id}: HLS 未就绪");

    handle.stop();
    let stop_deadline = Instant::now() + Duration::from_secs(15);
    let mut stopped = false;
    while Instant::now() < stop_deadline {
        match handle.events.try_recv() {
            Ok(ProductionEvent::Stopped) => {
                stopped = true;
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    assert!(stopped, "{case_id}: 停止后未收到 Stopped");

    let segment = last_segment(&dir).expect("无分片");
    let (rate, channels) =
        probe_aac_spec(&segment).expect("分片内未解析到带 rate/channels 的音频 caps");
    assert_eq!((rate, channels), expect_spec, "{case_id}: 输出音频规格不符");

    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_es_aac_passthrough() {
    // AAC-LC 48k/2ch ES 源：达标 → 直通分支（输出规格与源一致）
    run_es_aac_case("es-pass", H264_AAC_ES_LAUNCH, (48000, 2));
    eprintln!("PASS: ES 达标源直通（描述符 AAC + 48k/2ch）");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_es_aac_transcoded() {
    // 44.1kHz/单声道 ES 源：未达标 → 转码归一分支（输出必须为 48k/2ch；
    // 若误走直通，输出将是 44100/1，断言即失败）
    run_es_aac_case("es-trans", H264_AAC_ES_LAUNCH_44K_MONO, (48000, 2));
    eprintln!("PASS: ES 非达标源转码归一（44100/1 → 48k/2ch）");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_es_video_sps_gate_mid_join() {
    // 验证 ES 视频 SPS 门控在"中途加入"时放行：长 GOP（10s）+ 流内不重复
    // SPS，第二个客户端在媒体运行 >11s 后接入（距上一个 IDR 边界 ~1s，
    // 距下一个 ~9s）。门控须依靠 rtph264depay 从 SDP codec_data 注入的
    // SPS 放行；若它误丢所有 buffer，第二个会话撞 15s PLAYING 超时。
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(H264_AAC_ES_LAUNCH_LONG_GOP);

    // 会话 A：首个客户端，让 shared 媒体创建并跑到中途
    let dir_a = std::env::temp_dir().join(format!("zapit-rtsp-midjoin-a-{}", std::process::id()));
    std::fs::create_dir_all(&dir_a).expect("目录 A");
    let a = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir_a),
    )
    .expect("启动 A");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut a_running = false;
    wait_events(&a, deadline, |ev| match ev {
        ProductionEvent::Running => {
            a_running = true;
            true
        }
        ProductionEvent::Failed(e) => {
            panic!("会话 A 失败: {e}");
        }
        _ => false,
    });
    assert!(a_running, "会话 A 未达 Running");

    // 让媒体跨过一个 IDR 边界后再接入 B：此时 B 的加入点距上一个 IDR ~1s
    std::thread::sleep(Duration::from_secs(11));

    // 会话 B：中途加入同一 shared 媒体
    let dir_b = std::env::temp_dir().join(format!("zapit-rtsp-midjoin-b-{}", std::process::id()));
    std::fs::create_dir_all(&dir_b).expect("目录 B");
    let b = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir_b),
    )
    .expect("启动 B");
    let b_start = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut b_running = false;
    let mut b_failed = None;
    wait_events(&b, deadline, |ev| match ev {
        ProductionEvent::Running => {
            b_running = true;
            true
        }
        ProductionEvent::Failed(e) => {
            b_failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(b_failed.is_none(), "中途加入会话 B 失败: {b_failed:?}");
    assert!(b_running, "中途加入会话 B 未达 Running");
    let elapsed = b_start.elapsed();
    // 门控放行不应等到下一个 IDR（~9s 后）——depay 注入 SPS 后应即时放行
    assert!(
        elapsed < Duration::from_secs(8),
        "中途加入耗时 {elapsed:?}，疑似门控等到了下一个 IDR 才放行"
    );

    let ready_at = Instant::now() + Duration::from_secs(20);
    while Instant::now() < ready_at && !hls_ready(&dir_b) {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(hls_ready(&dir_b), "会话 B HLS 未就绪");

    a.stop();
    b.stop();
    a.join();
    b.join();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    loop_.quit();
    eprintln!("PASS: ES 视频 SPS 门控在中途加入（长 GOP）时放行，耗时 {elapsed:?}");
}

// ==================== SDP/编码不支持（H.264 ES 直推） ====================

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_video_only_es_missing_streams() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(H264_ES_LAUNCH);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-es-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
    let Some(e) = failed else {
        panic!("视频-only ES 未报错（60s 超时）");
    };
    // ES 支持扩展后：H264 视频 pad 正常接入（es_video），但音频永不出现 →
    // 超时诊断路径 MissingStreams
    assert!(
        matches!(e, ProductionError::MissingStreams),
        "错误分类不符: {e}"
    );
    eprintln!("PASS: 视频-only ES → MissingStreams");
}

// ==================== 负路径（假服务器） ====================

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_connect_refused() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let port = pick_free_tcp_port(); // 无监听者
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-refused-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    let Some(e) = failed else {
        panic!("连接拒绝未报错（45s 超时）");
    };
    assert!(
        matches!(e, ProductionError::RtspConnect(_)),
        "分类不符: {e}"
    );
    eprintln!("PASS: 连接拒绝 → RtspConnect");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_transport_unsupported_udp() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let port = spawn_fake_server(FakeMode::TransportDeny);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-461-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    // Auto 模式先尝试 UDP：服务器 461 拒绝 UDP SETUP
    let handle = start_production(
        rtsp_config(port, TransportMode::Auto, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    let Some(e) = failed else {
        panic!("461 未报错（60s 超时；rtspsrc 可能回退 TCP——若如此本用例改用纯 Udp 模式）");
    };
    assert!(
        matches!(e, ProductionError::TransportNegotiationFailed(_)),
        "分类不符: {e}"
    );
    eprintln!("PASS: Transport 461 → TransportNegotiationFailed");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_play_no_media_times_out() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let port = spawn_fake_server(FakeMode::PlaySilent);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-nomedia-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    let Some(e) = failed else {
        panic!("PLAY 无媒体未超时退出（60s 超时）");
    };
    assert!(
        matches!(e, ProductionError::PlayNoMedia(seconds) if seconds > 0),
        "分类或超时时长不符: {e}"
    );
    eprintln!("PASS: PLAY 后无 RTP → PlayNoMedia");
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_auth_failure() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let port = spawn_fake_server(FakeMode::Auth);
    let dir = std::env::temp_dir().join(format!("zapit-rtsp-401-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    handle.stop();
    handle.join();
    let _ = std::fs::remove_dir_all(&dir);
    let Some(e) = failed else {
        panic!("401 未报错（45s 超时）");
    };
    assert!(matches!(e, ProductionError::AuthFailed(_)), "分类不符: {e}");
    eprintln!("PASS: 认证失败 → AuthFailed");
}

// ==================== 回归：多 slice ES 的 AU 对齐（锁定 ad2df18 修复） ====================

/// 多 slice H.264+AAC ES 工厂：x264enc sliced-threads 每帧输出 3 个 slice NAL
/// （实测），复现真实世界多 slice 编码器特征。未修复时该形态产生
/// mini-PES（非首 slice 无 PTS）→ mpv/ffmpeg 丢包马赛克。
const MULTISLICE_ES_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! x264enc sliced-threads=true bitrate=500000 key-int-max=25 ! \
    rtph264pay name=pay0 pt=96 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! rtpmp4gpay name=pay1 pt=97 )";

/// 扫描单个 MPEG-TS 分片中视频 PID 的 PES 序列。
/// 返回 (含 PTS, PTS 值, 首个 NAL 类型, VCL NAL 数)。
/// 通过 PUSI 边界切分 PES（识别依据：PES sync + stream_id==0xE0）。
fn scan_segment_video_pes(path: &std::path::Path) -> Vec<(bool, Option<u64>, u8, usize)> {
    let data = std::fs::read(path).expect("读取分片");
    let n = data.len() / 188;
    let mut out = Vec::new();
    let mut video_pid: Option<usize> = None;
    let mut cur: Option<Vec<u8>> = None;

    fn finalize(cur: Option<Vec<u8>>, out: &mut Vec<(bool, Option<u64>, u8, usize)>) {
        let Some(c) = cur else { return };
        if c.len() < 14 || c[0..3] != [0, 0, 1] || c[3] != 0xE0 {
            return;
        }
        let flags2 = c[7];
        let hlen = c[8] as usize;
        let has_pts = flags2 & 0x80 != 0;
        let pts = if has_pts && c.len() >= 14 {
            let b = &c[9..14];
            Some(
                ((((b[0] >> 1) & 7) as u64) << 30)
                    | ((b[1] as u64) << 22)
                    | (((b[2] >> 1) as u64) << 15)
                    | ((b[3] as u64) << 7)
                    | ((b[4] >> 1) as u64),
            )
        } else {
            None
        };
        let payload = &c[9 + hlen..];
        // 扫描 NAL（兼容 3/4 字节起始码）
        let mut first_nal: u8 = 0;
        let mut vcl = 0usize;
        let mut j = 0usize;
        while j + 4 <= payload.len() {
            if payload[j] == 0 && payload[j + 1] == 0 && payload[j + 2] == 1 {
                let t = payload[j + 3] & 0x1F;
                if first_nal == 0 {
                    first_nal = t;
                }
                if t == 1 || t == 5 {
                    vcl += 1;
                }
                j += 3;
            } else {
                j += 1;
            }
        }
        out.push((has_pts, pts, first_nal, vcl));
    }

    for i in 0..n {
        let pkt = &data[i * 188..(i + 1) * 188];
        if pkt[0] != 0x47 {
            continue;
        }
        let pusi = pkt[1] & 0x40 != 0;
        let pid = (((pkt[1] & 0x1F) as usize) << 8) | pkt[2] as usize;
        let afc = pkt[3] & 0x20 != 0;
        let mut off = 4usize;
        if afc {
            off += 1 + pkt[4] as usize;
        }
        if off >= 188 {
            continue;
        }
        let payload = &pkt[off..];
        if video_pid.is_none() {
            // 识别视频 PID：首个 PES 头为 00 00 01 E0 的 PUSI 包
            if pusi && payload.len() >= 4 && payload[0..4] == [0, 0, 1, 0xE0] {
                video_pid = Some(pid);
                cur = Some(payload.to_vec());
            }
            continue;
        }
        if pid != video_pid.unwrap() {
            continue;
        }
        if pusi {
            finalize(cur.take(), &mut out);
            cur = Some(payload.to_vec());
        } else if cur.is_some() {
            cur.as_mut().unwrap().extend_from_slice(payload);
        }
    }
    finalize(cur, &mut out);
    out
}

/// 回归（ad2df18）：多 slice ES 源经生产管线后，输出 TS 必须满足
/// 1) 每个视频 PES 都带 PTS（旧缺陷：非首 slice 的 PES 无 PTS）；
/// 2) PTS 严格递增（旧缺陷：等 PTS mini-PES）；
/// 3) 每个视频 PES 以 AUD 开头且含 VCL（AU 聚合生效的证据；
///    未聚合时 slice 2-4 会成为无 AUD 无 PTS 的独立 PES）。
#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtsp_es_multislice_au_alignment() {
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let (port, loop_) = spawn_rtsp_server(MULTISLICE_ES_LAUNCH);
    let dir = std::env::temp_dir().join(format!("zapit-mslice-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let handle = start_production(
        rtsp_config(port, TransportMode::Tcp, Duration::from_secs(6)),
        hls_target(&dir),
    )
    .expect("启动生产");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut running = false;
    let mut failed = None;
    wait_events(&handle, deadline, |ev| match ev {
        ProductionEvent::Running => {
            running = true;
            false
        }
        ProductionEvent::Failed(e) => {
            failed = Some(e.clone());
            true
        }
        _ => false,
    });
    assert!(failed.is_none(), "生产失败: {failed:?}");
    assert!(running, "未达 Running");

    // 采 ~6s 分片
    let sample_until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < sample_until {
        std::thread::sleep(Duration::from_millis(200));
    }
    handle.stop();
    handle.join();

    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("读会话目录")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "ts"))
        .filter(|p| std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "无输出分片");
    eprintln!("分片数: {}", files.len());

    let mut total_pes = 0usize;
    for f in &files {
        let pes = scan_segment_video_pes(f);
        assert!(!pes.is_empty(), "{f:?} 未找到视频 PES");
        let mut prev: Option<u64> = None;
        for (k, (has_pts, pts, first_nal, vcl)) in pes.iter().enumerate() {
            assert!(*has_pts, "{f:?} PES#{k} 无 PTS（回归：mini-PES 缺陷）");
            let pts = pts.expect("has_pts 则必有值");
            if let Some(p) = prev {
                assert!(pts > p, "{f:?} PES#{k} PTS 非严格递增: {p} -> {pts}");
            }
            prev = Some(pts);
            assert_eq!(
                *first_nal, 9,
                "{f:?} PES#{k} 未以 AUD 开头（回归：AU 未聚合，slice 散落为独立 PES）"
            );
            assert!(*vcl >= 1, "{f:?} PES#{k} 无 VCL NAL（非完整 AU）");
            total_pes += 1;
        }
    }
    assert!(total_pes >= 40, "视频 PES 总数过少: {total_pes}");
    eprintln!("PASS: 多 slice ES AU 对齐（{total_pes} 个视频 PES 全部带 PTS/严格递增/AUD 开头）");
    let _ = std::fs::remove_dir_all(&dir);
    loop_.quit();
}
