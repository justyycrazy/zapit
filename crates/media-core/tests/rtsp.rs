//! 阶段 3 集成测试：本地模拟 RTSP 服务 → media-core RTSP 生产链。
//!
//! 运行条件：`ZAPIT_GST_ITEST=1 cargo test -p media-core --test rtsp`
//! （需本机 GStreamer；与 production.rs 共用门控约定）。
//!
//! 覆盖矩阵（PLAN.md 阶段 3）：
//! - TCP 成功（真实 gst-rtsp-server，MP2T 工厂）→ 全链 HLS + 停止
//! - Auto 成功（同服务器，默认协商）
//! - SDP/编码不支持（真实服务器 H.264 ES 工厂 → 明确报错）
//! - 连接拒绝（无监听端口）
//! - Transport 不支持（假服务器 SETUP → 461）
//! - PLAY 成功但无 RTP（假服务器握手后静默）
//! - 认证失败（假服务器始终 401）
//!
//! 真实 RTSP 服务测试须在获得确认后单独进行。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use media_core::config::{RtspSourceConfig, SourceConfig, TransportMode};
use media_core::error::ProductionError;
use media_core::{HlsOutputSpec, HlsTarget, ProductionEvent, start_production};

fn itest_enabled() -> bool {
    std::env::var("ZAPIT_GST_ITEST").as_deref() == Ok("1")
}

fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(true)
        .try_init();
}

fn pick_free_udp_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").expect("绑定随机端口");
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

/// H.264 ES 视频-only 工厂（无音频：验证 ES 形态缺流的诊断路径）。
const H264_ES_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=400000 ! \
    rtph264pay name=pay0 pt=96 )";

/// 在本地线程启动 gst-rtsp-server，返回 (端口, 主循环句柄)。
fn spawn_rtsp_server(launch: &str) -> (u16, gstreamer::glib::MainLoop) {
    use gstreamer_rtsp_server::prelude::*;

    let server = gstreamer_rtsp_server::RTSPServer::new();
    server.set_address("127.0.0.1");
    let mounts = server.mount_points().expect("挂载点");
    let factory = gstreamer_rtsp_server::RTSPMediaFactory::new();
    factory.set_launch(launch);
    factory.set_shared(true);
    mounts.add_factory("/stream", factory);

    let port = pick_free_udp_port();
    server.set_service(&port.to_string());

    let main_loop = gstreamer::glib::MainLoop::new(None, false);
    let ctx = main_loop.context();
    server.attach(Some(&ctx)).expect("attach server");
    let ml = main_loop.clone();
    std::thread::Builder::new()
        .name("rtsp-sim-server".into())
        .spawn(move || ml.run())
        .expect("启动服务线程");
    (port, main_loop)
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
            k.trim().eq_ignore_ascii_case("CSeq").then(|| v.trim().to_string())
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
    text.lines()
        .map(str::trim)
        .any(|l| !l.is_empty() && !l.starts_with('#') && {
            dir.join(l).metadata().map(|m| m.len() > 0).unwrap_or(false)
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

// ==================== 正路径：TCP 成功 → 全链 ====================

#[test]
fn rtsp_tcp_full_chain() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_tcp_full_chain（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
fn rtsp_auto_negotiates() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_auto_negotiates（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
fn rtsp_udp_mode_explicit() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_udp_mode_explicit（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
    if ok {
        eprintln!("PASS: RTSP/UDP 显式模式 → Running");
    } else {
        // UDP 在环回/防火墙受限环境可能失败；可诊断失败按计划接受，
        // 但分类必须明确（TransportNegotiation/RtspSession/RtspTimeout）
        let classified = matches!(
            failed,
            Some(
                ProductionError::TransportNegotiationFailed(_)
                    | ProductionError::RtspSession(_)
                    | ProductionError::RtspTimeout(_)
                    | ProductionError::PlayNoMedia(_)
            )
        );
        assert!(
            classified,
            "UDP 失败但不可诊断（无明确分类）: {failed:?}"
        );
        eprintln!("PASS(可诊断失败): RTSP/UDP 显式模式 → {failed:?}");
    }
}

/// H.264+AAC ES 工厂（RTSP ES 直推：两条独立 RTP 流，非 MPEG-TS）。
const H264_AAC_ES_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 ! \
    rtph264pay name=pay0 pt=96 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! rtpmp4gpay name=pay1 pt=97 )";

#[test]
fn rtsp_es_h264_aac_full_chain() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_es_h264_aac_full_chain（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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

// ==================== SDP/编码不支持（H.264 ES 直推） ====================

#[test]
fn rtsp_h264_es_reported_unsupported() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_h264_es_reported_unsupported（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
    // 超时诊断路径 MissingStreams（视频-only 不在首版支持组合内）
    assert!(
        matches!(
            e,
            ProductionError::MissingStreams | ProductionError::UnsupportedVideoCodec(_)
        ),
        "错误分类不符: {e}"
    );
    eprintln!("PASS: 视频-only ES → 明确报缺流/不支持");
}

// ==================== 负路径（假服务器） ====================

#[test]
fn rtsp_connect_refused() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_connect_refused（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
    init_logging();
    media_core::ensure_gstreamer().expect("gstreamer init");
    let port = pick_free_udp_port(); // 无监听者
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
    assert!(matches!(e, ProductionError::RtspConnect(_)), "分类不符: {e}");
    eprintln!("PASS: 连接拒绝 → RtspConnect");
}

#[test]
fn rtsp_transport_unsupported_udp() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_transport_unsupported_udp（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
        matches!(
            e,
            ProductionError::TransportNegotiationFailed(_)
                | ProductionError::RtspSession(_)
                | ProductionError::RtspConnect(_)
        ),
        "分类不符: {e}"
    );
    eprintln!("PASS: Transport 461 → 明确错误");
}

#[test]
fn rtsp_play_no_media_times_out() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_play_no_media_times_out（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
        matches!(
            e,
            ProductionError::PlayNoMedia(_) | ProductionError::RtspTimeout(_)
        ),
        "分类不符: {e}"
    );
    eprintln!("PASS: PLAY 后无 RTP → 超时退出");
}

#[test]
fn rtsp_auth_failure() {
    if !itest_enabled() {
        eprintln!("SKIP: rtsp_auth_failure（未设置 ZAPIT_GST_ITEST=1）");
        return;
    }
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
