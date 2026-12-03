//! 生命周期集成测试：连续启停 / 最后请求换台 / 真实断流恢复 / 重连耗尽与闪断。
//!
//! 无头驱动 `Coordinator`（player 传 `None`）：HLS 就绪后停在 Loading，
//! 但重连资格来自 `Running` 事件（was_active），不依赖真实渲染。
//! 运行前提与其他集成测试相同：GStreamer bin 需在 PATH。
//!
//! 用例：
//! 1. `start_stop_cycles_rtsp` — 同一 RTSP 源连续 3 轮 启动→Running→用户停止→Idle；
//! 2. `switch_source_rtsp_then_latest_rtp` — RTSP 运行中直接换台，B→C 仅启动 C，停止取消待切换；
//! 3. `reconnect_after_source_drop` — 运行中掐断源 → 有限重连（退避）→ 重新 Running；
//! 4. `reconnect_limit_then_error` — 源永久离线 → 3 次重试 → 明确 Error；
//! 5. `flapping_source_exhausts_retry_budget` — 短暂恢复不清零计数，闪断同样耗尽。

use std::time::{Duration, Instant};

use hls_player::MpvPlayer;
use media_core::config::TransportMode;
use windows_egui::playback::{Coordinator, Phase, SourceSpec};

// ==================== 模拟源 ====================

/// H.264+AAC ES 工厂（走修复后的 ES 形态全链）。
const ES_LAUNCH: &str = "( \
    videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
    videoconvert ! openh264enc enable-frame-skip=false bitrate=400000 ! \
    rtph264pay name=pay0 pt=96 \
    audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
    audioconvert ! avenc_aac bitrate=128000 ! aacparse ! rtpmp4gpay name=pay1 pt=97 )";

/// 选一个本地空闲 TCP 端口（RTSP 控制信道监听 TCP；UDP 空闲不代表同号 TCP 空闲）。
fn pick_free_tcp_port() -> u16 {
    let s = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定随机 TCP 端口");
    s.local_addr().expect("读取端口").port()
}

/// 选一个本地空闲 UDP 端口（RTP 源监听 UDP）。
fn pick_free_udp_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").expect("绑定随机 UDP 端口");
    s.local_addr().expect("读取端口").port()
}

/// 在本地线程启动 gst-rtsp-server（指定端口），返回主循环句柄（quit() 即掐断源）。
/// 同端口重复 spawn（掐断后恢复场景）时轮询等待旧监听释放。
fn spawn_rtsp_server_on(port: u16) -> gstreamer::glib::MainLoop {
    use gstreamer_rtsp_server::prelude::*;

    for _ in 0..20 {
        let server = gstreamer_rtsp_server::RTSPServer::new();
        server.set_address("127.0.0.1");
        let mounts = server.mount_points().expect("挂载点");
        let factory = gstreamer_rtsp_server::RTSPMediaFactory::new();
        factory.set_launch(ES_LAUNCH);
        factory.set_shared(true);
        mounts.add_factory("/stream", factory);
        server.set_service(&port.to_string());

        let main_loop = gstreamer::glib::MainLoop::new(None, false);
        let ctx = main_loop.context();
        if server.attach(Some(&ctx)).is_ok() {
            let ml = main_loop.clone();
            // server 必须随线程闭包存活并在 quit 后 drop——否则 glib context
            // 持有它导致监听 socket 永不关闭，同端口 respawn 永远绑定失败。
            std::thread::Builder::new()
                .name("rtsp-sim-lifecycle".into())
                .spawn(move || {
                    let _keep_alive = server;
                    ml.run();
                })
                .expect("启动服务线程");
            return main_loop;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("spawn_rtsp_server_on({port}): attach 重试超时（旧监听未释放）");
}

/// 进程内 RTP 推流器（MPEG-TS over RTP，单播，含音频——描述符校验要求双流），
/// drop 时自动停管线。
struct RtpSource {
    pipeline: gstreamer::Pipeline,
}

impl RtpSource {
    fn new(port: u16) -> Self {
        use gstreamer::prelude::*;
        let pipeline = gstreamer::parse::launch(&format!(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! \
             videoconvert ! openh264enc enable-frame-skip=false bitrate=500000 gop-size=25 ! \
             h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay mtu=1316 ! \
             udpsink host=127.0.0.1 port={port} \
             audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
             audioconvert ! avenc_mp2 bitrate=192000 ! mux."
        ))
        .expect("构建 RTP 推流管线");
        let p: gstreamer::Pipeline = pipeline.dynamic_cast().expect("parse 结果应为 Pipeline");
        p.set_state(gstreamer::State::Playing)
            .expect("推流管线 PLAYING");
        Self { pipeline: p }
    }
}

impl Drop for RtpSource {
    fn drop(&mut self) {
        use gstreamer::prelude::ElementExt as _;
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

// ==================== 驱动助手 ====================

fn init_test_env() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(
                "info,windows_egui=debug,media_core=info",
            ))
            .with_test_writer()
            .try_init();
        // 必须经 media_core 的初始化：它先把 GST_PLUGIN_SYSTEM_PATH 指向
        // build.rs 白名单复制的定向插件目录（target/<profile>/gstreamer-plugins），
        // 再 init；直接 gstreamer::init() 会因插件注册表缺失丢 rtspsrc 等工厂。
        media_core::ensure_gstreamer().expect("GStreamer 初始化（需 GStreamer bin 在 PATH）");
        // 防护校验：本 crate 的测试不得退回全量系统插件目录——其中残缺的
        // gstpython.dll 在进程内注册扫描时以约 30% 概率损坏堆（见 docs/BUILD.md
        // 已知问题）。定向目录缺失说明还没构建过，明确失败而不是静默回落。
        if cfg!(windows) {
            assert!(
                std::env::var_os("GST_PLUGIN_SYSTEM_PATH").is_some(),
                "未找到定向插件目录：先执行 `cargo build --workspace`\
                 （本 crate 的 build.rs 负责复制插件），并留意其输出的告警"
            );
        }
        // 向默认注册表补注册 appsrc/appsink 元素工厂：产品经
        // gst_app::AppSrc::builder（库 GType 实例化）不需要插件注册，
        // 但本文件的 in-process gst-rtsp-server 以 factory 方式创建
        // appsink（TCP 推流），需要 factory（同 rtsp.rs 门控测试）。
        use gstreamer::glib::prelude::StaticType as _;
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
    });
}

type PlayerSlot = Option<MpvPlayer>;

/// 轮询驱动 Coordinator 直到谓词成立或超时（返回是否达成）。
fn drive(
    co: &mut Coordinator,
    player: &mut PlayerSlot,
    timeout: Duration,
    mut until: impl FnMut(&Coordinator) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        co.poll(player, Instant::now());
        if until(co) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// 等待生产稳定（HLS 产出中 = Running 事件已消费，was_active=true）。
fn wait_running(co: &mut Coordinator, player: &mut PlayerSlot) -> bool {
    drive(co, player, Duration::from_secs(45), |c| {
        c.was_active()
            && matches!(
                c.phase,
                Phase::WaitingForHls | Phase::Loading | Phase::Playing
            )
    })
}

fn wait_producing(co: &mut Coordinator, player: &mut PlayerSlot) -> bool {
    wait_running(co, player)
        && drive(co, player, Duration::from_secs(30), |c| {
            matches!(c.phase, Phase::Loading | Phase::Playing)
        })
}

fn rtsp_url(port: u16) -> String {
    format!("rtsp://127.0.0.1:{port}/stream")
}

fn start_rtsp(co: &mut Coordinator, port: u16, player: &mut PlayerSlot) {
    co.start_rtsp(rtsp_url(port), TransportMode::Tcp, None, player)
        .expect("start_rtsp");
}

// ==================== 用例 ====================

/// 用例 1：同一源连续 3 轮 启动→Running→用户停止→Idle。
#[test]
fn start_stop_cycles_rtsp() {
    init_test_env();
    let port = pick_free_tcp_port();
    let loop_ = spawn_rtsp_server_on(port);
    let mut player: PlayerSlot = None;
    let mut co = Coordinator::new();

    for cycle in 1..=3 {
        start_rtsp(&mut co, port, &mut player);
        assert!(
            wait_producing(&mut co, &mut player),
            "第 {cycle} 轮未稳定产出 HLS（phase={:?} status={} error={:?}）",
            co.phase,
            co.status,
            co.error
        );
        let session_dir = co.session_dir().expect("活跃会话目录").to_path_buf();
        co.user_stop(&mut player);
        assert!(
            drive(&mut co, &mut player, Duration::from_secs(15), |c| c.phase
                == Phase::Idle),
            "第 {cycle} 轮停止未收敛（phase={:?}）",
            co.phase
        );
        assert!(co.error.is_none(), "用户停止不应产生错误: {:?}", co.error);
        assert!(!session_dir.exists(), "第 {cycle} 轮会话目录未清理");
    }
    loop_.quit();
}

/// 用例 2：RTSP 运行中直接换台，快速请求 B→C 后仅启动 C；手动停止取消待切换。
#[test]
fn switch_source_rtsp_then_latest_rtp() {
    init_test_env();
    let rtsp_port = pick_free_tcp_port();
    let loop_ = spawn_rtsp_server_on(rtsp_port);
    let rtp_b_port = pick_free_udp_port();
    let rtp_c_port = pick_free_udp_port();
    let rtp_b_url = format!("rtp://127.0.0.1:{rtp_b_port}");
    let rtp_c_url = format!("rtp://127.0.0.1:{rtp_c_port}");
    let rtp_b = RtpSource::new(rtp_b_port);
    let rtp_c = RtpSource::new(rtp_c_port);
    let mut player: PlayerSlot = None;
    let mut co = Coordinator::new();

    start_rtsp(&mut co, rtsp_port, &mut player);
    assert!(wait_running(&mut co, &mut player), "RTSP 未达 Running");

    co.request_play(
        SourceSpec::Rtp {
            url: rtp_b_url.clone(),
        },
        &mut player,
    )
    .expect("请求切换 RTP B");
    assert!(co.has_pending_play());
    co.request_play(
        SourceSpec::Rtp {
            url: rtp_c_url.clone(),
        },
        &mut player,
    )
    .expect("最后一次请求切换 RTP C");

    assert!(
        drive(&mut co, &mut player, Duration::from_secs(45), |c| {
            c.was_active()
                && matches!(
                    c.phase,
                    Phase::WaitingForHls | Phase::Loading | Phase::Playing
                )
                && matches!(
                    c.current_spec(),
                    Some(SourceSpec::Rtp { url }) if url == &rtp_c_url
                )
        }),
        "快速换台后未仅启动最后的 RTP C（phase={:?} status={} error={:?}）",
        co.phase,
        co.status,
        co.error
    );
    assert!(!co.has_pending_play());

    co.request_play(SourceSpec::Rtp { url: rtp_b_url }, &mut player)
        .expect("请求下一次切换");
    co.user_stop(&mut player);
    assert!(!co.has_pending_play(), "手动停止应取消待切换");
    assert!(
        drive(&mut co, &mut player, Duration::from_secs(15), |c| c.phase
            == Phase::Idle),
        "手动停止未收敛"
    );
    assert!(
        matches!(
            co.current_spec(),
            Some(SourceSpec::Rtp { url }) if url == &rtp_c_url
        ),
        "手动停止后不应启动已取消的 RTP B"
    );
    drop(rtp_b);
    drop(rtp_c);
    loop_.quit();
}

/// 用例 3：运行中掐断源 → 有限重连（退避）→ 同端口恢复 → 重新 Running。
#[test]
fn reconnect_after_source_drop() {
    init_test_env();
    let port = pick_free_udp_port();
    let mut player: PlayerSlot = None;
    let mut co = Coordinator::new();

    let src = RtpSource::new(port);
    co.start_rtp(format!("rtp://127.0.0.1:{port}"), &mut player)
        .expect("start_rtp");
    assert!(wait_producing(&mut co, &mut player), "初始 RTP 未稳定产出");
    let previous_running = co.running_sequence();
    let previous_dir = co.session_dir().expect("首轮会话目录").to_path_buf();

    drop(src);
    assert!(
        drive(&mut co, &mut player, Duration::from_secs(40), |c| {
            c.phase == Phase::Reconnecting && c.retry_count() == 1
        }),
        "未观察到首次真实重连（phase={:?} status={} error={:?}）",
        co.phase,
        co.status,
        co.error
    );
    assert!(!previous_dir.exists(), "重连前旧会话目录未清理");

    let src2 = RtpSource::new(port);
    assert!(
        drive(&mut co, &mut player, Duration::from_secs(60), |c| {
            c.running_sequence() > previous_running
                && matches!(c.phase, Phase::Loading | Phase::Playing)
        }),
        "重连后未产生新一轮 Running/HLS（phase={:?} status={} error={:?}）",
        co.phase,
        co.status,
        co.error
    );
    let new_dir = co.session_dir().expect("重连会话目录").to_path_buf();
    assert_ne!(new_dir, previous_dir);

    co.user_stop(&mut player);
    assert!(
        drive(&mut co, &mut player, Duration::from_secs(15), |c| c.phase
            == Phase::Idle),
        "重连后停止未收敛"
    );
    assert!(!new_dir.exists(), "重连后的会话目录未清理");
    drop(src2);
}

/// 用例 4：源永久离线 → 3 次重连全部失败 → 明确 Error（不无限循环）。
#[test]
fn reconnect_limit_then_error() {
    init_test_env();
    let port = pick_free_udp_port();
    let mut player: PlayerSlot = None;
    let mut co = Coordinator::new();

    let src = RtpSource::new(port);
    co.start_rtp(format!("rtp://127.0.0.1:{port}"), &mut player)
        .expect("start_rtp");
    assert!(wait_producing(&mut co, &mut player), "初始 RTP 未稳定产出");
    drop(src);

    let mut max_retry = 0;
    assert!(
        drive(&mut co, &mut player, Duration::from_secs(100), |c| {
            max_retry = max_retry.max(c.retry_count());
            c.phase == Phase::Error
        }),
        "永久离线未收敛为 Error（phase={:?} status={} error={:?}）",
        co.phase,
        co.status,
        co.error
    );
    assert_eq!(max_retry, 3, "自动重连次数不符");
    assert!(co.error.is_some());
    assert!(co.session_dir().is_none(), "Error 前未关闭会话");

    let src2 = RtpSource::new(port);
    co.start_rtp(format!("rtp://127.0.0.1:{port}"), &mut player)
        .expect("Error 后重新开始");
    assert!(
        wait_producing(&mut co, &mut player),
        "Error 后重新启动失败（phase={:?} status={} error={:?}）",
        co.phase,
        co.status,
        co.error
    );
    co.user_stop(&mut player);
    assert!(drive(&mut co, &mut player, Duration::from_secs(15), |c| {
        c.phase == Phase::Idle
    }));
    drop(src2);
}

/// 用例 5：短暂恢复不能清空重连预算；连续闪断最终同样收敛。
#[test]
fn flapping_source_exhausts_retry_budget() {
    init_test_env();
    let port = pick_free_udp_port();
    let mut player: PlayerSlot = None;
    let mut co = Coordinator::new();
    let mut source = Some(RtpSource::new(port));
    co.start_rtp(format!("rtp://127.0.0.1:{port}"), &mut player)
        .expect("start_rtp");
    assert!(wait_producing(&mut co, &mut player), "初始 RTP 未稳定产出");

    for attempt in 1..=3 {
        let previous_running = co.running_sequence();
        drop(source.take());
        assert!(
            drive(&mut co, &mut player, Duration::from_secs(40), |c| {
                c.phase == Phase::Reconnecting && c.retry_count() == attempt
            }),
            "闪断第 {attempt} 次未进入预期重连（phase={:?} retry={} error={:?}）",
            co.phase,
            co.retry_count(),
            co.error
        );
        if attempt < 3 {
            source = Some(RtpSource::new(port));
            assert!(
                drive(&mut co, &mut player, Duration::from_secs(45), |c| {
                    c.running_sequence() > previous_running
                        && matches!(c.phase, Phase::Loading | Phase::Playing)
                }),
                "闪断第 {attempt} 次恢复失败（phase={:?} error={:?}）",
                co.phase,
                co.error
            );
        }
    }

    assert!(
        drive(&mut co, &mut player, Duration::from_secs(45), |c| {
            c.phase == Phase::Error
        }),
        "连续闪断未耗尽重连预算（phase={:?} retry={} error={:?}）",
        co.phase,
        co.retry_count(),
        co.error
    );
    assert_eq!(co.retry_count(), 3);
    assert!(co.session_dir().is_none());
}
