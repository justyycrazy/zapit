//! 集成测试：本机 GStreamer 模拟 RTP/MPEG-TS 源 → media-core 全链。
//!
//! 运行条件：本机 GStreamer，且 `gst-launch-1.0` 可定位（在 PATH 上，或
//! 设置了安装包自带的 `GSTREAMER_1_0_ROOT_MSVC_X86_64`）。用例标
//! `#[ignore]`——默认 `cargo test` 只编译不运行（不虚报通过）。运行方式：
//!
//!   scripts/run_gated_tests.sh
//!   cargo test -p media-core --test production -- --ignored --nocapture

use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use media_core::config::{PayloadMode, RtpSourceConfig};
use media_core::{HlsOutputSpec, HlsTarget, ProductionEvent, SourceConfig, start_production};

/// 测试进程内初始化 tracing（默认无 subscriber，tracing 输出全部丢失）。
fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(true)
        .try_init();
}

/// 选择一个空闲 UDP 端口（绑定后释放，存在小竞态窗口，仅测试环境使用）。
fn pick_free_udp_port() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").expect("绑定随机端口");
    s.local_addr().expect("读取端口").port()
}

/// 定位本机 `gst-launch-1.0`（模拟源进程），不假定安装位置：先找 PATH，
/// 再看 GStreamer 安装包自动设置的 `GSTREAMER_1_0_ROOT_MSVC_X86_64`
/// （Windows 安装包不把 bin 加进 PATH）。都找不到时直接 panic 并指明
/// 处理办法，避免 spawn 阶段报出含义不明的错误。
fn find_gst_launch() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "gst-launch-1.0.exe"
    } else {
        "gst-launch-1.0"
    };
    if let Some(paths) = std::env::var_os("PATH")
        && let Some(found) = std::env::split_paths(&paths)
            .map(|dir| dir.join(exe_name))
            .find(|candidate| candidate.is_file())
    {
        return found;
    }
    std::env::var_os("GSTREAMER_1_0_ROOT_MSVC_X86_64")
        .map(|root| PathBuf::from(root).join("bin").join(exe_name))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| {
            panic!(
                "未找到 {exe_name}：请把 GStreamer 的 bin 目录加入 PATH，\
                 或确认安装包已设置 GSTREAMER_1_0_ROOT_MSVC_X86_64\
                 （见 docs/ENVIRONMENT.md）"
            )
        })
}

/// 启动本机模拟源：RTP/MPEG-TS（H.264 + MP2），单播到 127.0.0.1:port。
fn spawn_sender(port: u16) -> Child {
    let gst = find_gst_launch();
    // gst-launch 在 Windows 下按“逐 token 参数”接收描述（与 bash 未加引号等价）；
    // 描述内无含空格的值，可安全按空白切分。mux 在视频链内声明，音频链结尾链入。
    let description = format!(
        "videotestsrc pattern=ball is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay mtu=1316 ! udpsink host=127.0.0.1 port={port} audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! avenc_mp2 bitrate=192000 ! mux."
    );
    let tokens: Vec<String> = description.split_whitespace().map(String::from).collect();
    Command::new(gst)
        .args(["-e"])
        .args(&tokens)
        // 隔离调试环境变量，避免与被测生产管线互相覆盖 GST_DEBUG_FILE
        .env_remove("GST_DEBUG")
        .env_remove("GST_DEBUG_FILE")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动模拟源进程")
}

fn hls_ready(dir: &std::path::Path) -> bool {
    let playlist = dir.join("index.m3u8");
    let Ok(text) = std::fs::read_to_string(&playlist) else {
        return false;
    };
    for line in text.lines() {
        let line = line.trim();
        if !line.is_empty() && !line.starts_with('#') {
            let seg = dir.join(line);
            if let Ok(meta) = std::fs::metadata(&seg)
                && meta.is_file()
                && meta.len() > 0
            {
                return true;
            }
        }
    }
    false
}

#[test]
#[ignore = "需要本机 GStreamer：scripts/run_gated_tests.sh 或 cargo test -- --ignored"]
fn rtp_mpegts_to_hls_full_chain() {
    init_logging();
    let port = pick_free_udp_port();
    let mut sender = spawn_sender(port);
    // 若发送器秒退（环境问题），给出可诊断信息
    std::thread::sleep(Duration::from_millis(800));
    if let Ok(Some(code)) = sender.try_wait() {
        let mut stderr = String::new();
        if let Some(mut p) = sender.stderr.take() {
            use std::io::Read;
            let _ = p.read_to_string(&mut stderr);
        }
        panic!("模拟源提前退出（code={code:?}）stderr: {stderr}");
    }

    let dir = std::env::temp_dir().join(format!("zapit-itest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建会话目录");

    let cfg = SourceConfig::Rtp(RtpSourceConfig {
        addr: format!("127.0.0.1:{port}").parse().expect("地址"),
        interface: None,
        payload_mode: PayloadMode::Auto,
        receive_timeout: Duration::from_secs(15),
        media_timeout: Duration::from_secs(12),
        reuse_addr: false,
    });
    let handle = start_production(
        cfg,
        HlsTarget {
            playlist_path: dir.join("index.m3u8"),
            segment_pattern: dir.join("seg%05d.ts"),
            spec: HlsOutputSpec::default(),
        },
    )
    .expect("启动生产流程");

    let deadline = Instant::now() + Duration::from_secs(40);
    let (mut descriptor_seen, mut running_seen, mut stopped_seen) = (false, false, false);
    let mut failed: Option<String> = None;

    while Instant::now() < deadline {
        // 生产事件（逐条打印：失败时可诊断卡点）
        while let Ok(ev) = handle.events.try_recv() {
            eprintln!("[事件] {ev:?}");
            match ev {
                ProductionEvent::Connecting
                | ProductionEvent::Negotiating
                | ProductionEvent::WaitingForMedia
                | ProductionEvent::FirstData
                | ProductionEvent::ProbingPayload => {}
                ProductionEvent::DescriptorReady(d) => {
                    descriptor_seen = true;
                    assert_eq!(d.video, media_core::VideoCodec::H264);
                    assert_eq!(d.audio, media_core::AudioCodec::Mp2);
                }
                ProductionEvent::Running => running_seen = true,
                ProductionEvent::Failed(e) => failed = Some(e.to_string()),
                ProductionEvent::Stopped => stopped_seen = true,
            }
        }
        if failed.is_some() {
            break;
        }
        if descriptor_seen && running_seen && hls_ready(&dir) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    // 清理发送器
    let _ = sender.kill();
    let _ = sender.wait();

    // 断言（失败时输出事件级诊断）
    assert!(failed.is_none(), "生产流程报错: {failed:?}");
    assert!(descriptor_seen, "未收到 DescriptorReady（40s 超时）");
    assert!(running_seen, "未收到 Running（40s 超时）");
    assert!(hls_ready(&dir), "HLS 未就绪（40s 超时）");

    // 分片滚动上限：等一个滚动周期后分片数 ≤ max_files + 1（写播列表瞬态）
    std::thread::sleep(Duration::from_secs(6));
    let seg_count = std::fs::read_dir(&dir)
        .expect("读会话目录")
        .filter(|e| {
            e.as_ref()
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .ends_with(".ts")
        })
        .count();
    assert!(
        seg_count <= 6,
        "旧分片未滚动删除：发现 {seg_count} 个分片（上限 5+瞬态 1）"
    );

    // 停止收敛：Stopped 事件 + 线程退出
    handle.stop();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !stopped_seen {
        if let Ok(ProductionEvent::Stopped) = handle.events.try_recv() {
            stopped_seen = true;
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    assert!(stopped_seen, "停止后未收到 Stopped 事件");
    handle.join();

    // 清理测试目录
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!("PASS: RTP/MPEG-TS → 标准化 HLS 全链（描述符/HLS 就绪/分片滚动/停止收敛）");
}
