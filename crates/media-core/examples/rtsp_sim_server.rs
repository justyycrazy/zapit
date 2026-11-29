//! 本地 RTSP 模拟源（MP2T over RTP：H.264 + MP2，贴近受支持格式）。
//!
//! 用法：
//!   cargo run -p media-core --example rtsp_sim_server -- --port 27554 --secs 300
//!
//! 供 GUI 端到端验证：ZAPIT_RTSP=rtsp://127.0.0.1:<port>/stream ZAPIT_RTSP_TRANSPORT=tcp zapit.exe

use std::time::Duration;

use gstreamer_rtsp_server::prelude::*;

fn main() {
    let mut port: u16 = 27554;
    let mut secs: u64 = 300;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => {
                port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port);
            }
            "--secs" => {
                secs = args.next().and_then(|v| v.parse().ok()).unwrap_or(secs);
            }
            other => {
                eprintln!("未知参数: {other}");
                eprintln!("用法: rtsp_sim_server [--port P] [--secs N]");
                std::process::exit(2);
            }
        }
    }

    media_core::ensure_gstreamer().expect("gstreamer init");

    let server = gstreamer_rtsp_server::RTSPServer::new();
    server.set_address("127.0.0.1");
    let mounts = server.mount_points().expect("挂载点");
    let factory = gstreamer_rtsp_server::RTSPMediaFactory::new();
    factory.set_launch(
        "( \
         videotestsrc is-live=true ! video/x-raw,width=1280,height=720,framerate=25/1 ! \
         videoconvert ! openh264enc enable-frame-skip=false bitrate=2000000 gop-size=25 ! \
         h264parse config-interval=-1 ! mpegtsmux name=mux ! rtpmp2tpay name=pay0 pt=33 \
         audiotestsrc wave=pink-noise is-live=true ! audio/x-raw,rate=48000,channels=2 ! \
         audioconvert ! avenc_mp2 bitrate=192000 ! mux. )",
    );
    factory.set_shared(true);
    mounts.add_factory("/stream", factory);

    server.set_service(&port.to_string());
    let main_loop = gstreamer::glib::MainLoop::new(None, false);
    let ctx = main_loop.context();
    server.attach(Some(&ctx)).expect("attach server");

    eprintln!("RTSP 模拟源: rtsp://127.0.0.1:{port}/stream（运行 {secs}s）");
    let quit_at = std::time::Instant::now() + Duration::from_secs(secs);
    let ml = main_loop.clone();
    std::thread::spawn(move || {
        while ml.is_running() && std::time::Instant::now() < quit_at {
            std::thread::sleep(Duration::from_millis(200));
        }
        ml.quit();
    });
    main_loop.run();
    eprintln!("模拟源退出");
}
