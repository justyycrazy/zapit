//! hls-runtime 单元测试：绑定、令牌隔离、穿越防护、就绪条件、停机、遗留目录清理。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use crate::session::{check_ready_for_test, sweep_stale_sessions};
use crate::{HlsRuntime, default_session_root, first_complete_segment_in};

/// 简易 HTTP GET 客户端（仅测试用）：返回 (status, content_type, body)。
fn http_get(url: &str) -> (u16, String, Vec<u8>) {
    let (status, content_type, _, body) = http_get_with_server(url);
    (status, content_type, body)
}

fn http_get_with_server(url: &str) -> (u16, String, String, Vec<u8>) {
    http_request_with_server("GET", url)
}

fn http_request_with_server(method: &str, url: &str) -> (u16, String, String, Vec<u8>) {
    let rest = url.strip_prefix("http://").expect("测试 URL 前缀");
    let (hostport, path) = rest.split_once('/').expect("URL 含路径");
    let mut stream = TcpStream::connect(hostport).expect("连接本机 HTTP");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("设置读超时");
    write!(
        stream,
        "{method} /{path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n"
    )
    .expect("写请求");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("读响应");
    parse_response(&buf)
}

fn parse_response(raw: &[u8]) -> (u16, String, String, Vec<u8>) {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("响应头结束");
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .expect("状态行");
    let header = |name: &str| {
        head.lines()
            .find(|line| line.to_ascii_lowercase().starts_with(name))
            .and_then(|line| line.split_once(':'))
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_default()
    };
    (
        status,
        header("content-type:"),
        header("server:"),
        raw[header_end + 4..].to_vec(),
    )
}

#[test]
fn binds_ephemeral_port_on_loopback() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    assert!(rt.addr().ip().is_loopback());
    assert_ne!(rt.addr().port(), 0);
}

#[test]
fn responses_do_not_expose_http_implementation() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    let session = rt.open_session(&default_session_root()).expect("会话");
    std::fs::write(&session.playlist_path, "#EXTM3U\n").expect("写播放列表");
    let not_found_url = format!("http://{}/index.m3u8", rt.addr());
    let responses = [
        (200, http_get_with_server(&session.playlist_url)),
        (404, http_get_with_server(&not_found_url)),
        (405, http_request_with_server("POST", &session.playlist_url)),
    ];
    for (expected_status, (status, _, server, _)) in responses {
        assert_eq!(status, expected_status);
        assert_eq!(server, "zapit");
        assert!(!server.contains("tiny-http"));
        assert!(!server.contains("Rust"));
    }
}

#[test]
fn session_dirs_are_unique_with_unpredictable_tokens() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    let root = default_session_root();
    let s1 = rt.open_session(&root).expect("会话1");
    let s2 = rt.open_session(&root).expect("会话2");
    assert_ne!(s1.token, s2.token);
    assert!(s1.dir.exists() && s2.dir.exists());
    assert!(s1.dir != s2.dir);
    assert!(s1.playlist_url.contains(&s1.token));
    assert!(s1.token.len() >= 16, "令牌应足够长（不可预测）");
    rt.close_session(&s1);
    rt.close_session(&s2);
    assert!(!s1.dir.exists() && !s2.dir.exists(), "关闭后目录应删除");
}

#[test]
fn serves_files_with_content_types() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    let root = default_session_root();
    let s = rt.open_session(&root).expect("会话");
    std::fs::write(
        &s.playlist_path,
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg00001.ts\n",
    )
    .expect("写播放列表");
    std::fs::write(s.dir.join("seg00001.ts"), b"\x47payload").expect("写分片");

    let (st, ct, body) = http_get(&s.playlist_url);
    assert_eq!(st, 200);
    assert_eq!(ct, "application/vnd.apple.mpegurl");
    assert!(body.starts_with(b"#EXTM3U"));

    let seg_url = s.playlist_url.replace("index.m3u8", "seg00001.ts");
    let (st, ct, body) = http_get(&seg_url);
    assert_eq!(st, 200);
    assert_eq!(ct, "video/mp2t");
    assert_eq!(body, b"\x47payload");

    rt.close_session(&s);
}

#[test]
fn rejects_unknown_token_traversal_and_missing_files() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    let root = default_session_root();
    let s = rt.open_session(&root).expect("会话");
    std::fs::write(s.dir.join("a.ts"), b"x").expect("写文件");

    // 未知令牌
    let evil = s
        .playlist_url
        .replace(&s.token, "00000000000000000000000000000000");
    assert_eq!(http_get(&evil).0, 404);
    // 穿越尝试（编码后的 .. 会被 http.server 拒绝；这里验证明文 ..）
    let traversal = format!("http://{}/{}/..%2f..%2fsecret.ts", rt.addr(), s.token);
    assert_ne!(http_get(&traversal).0, 200);
    // 令牌存在但文件缺失
    let missing = s.playlist_url.replace("index.m3u8", "nope.ts");
    assert_eq!(http_get(&missing).0, 404);
    // 无令牌路径
    let bare = format!("http://{}/index.m3u8", rt.addr());
    assert_eq!(http_get(&bare).0, 404);

    for filename in [
        "C:outside.ts",
        "a.ts:$DATA",
        "subdir/a.ts",
        "a.txt",
        "a.ts/",
        "..%2foutside.ts",
    ] {
        let url = s.playlist_url.replace("index.m3u8", filename);
        assert_eq!(http_get(&url).0, 404, "应拒绝文件名 {filename}");
    }

    rt.close_session(&s);
}

#[cfg(unix)]
#[test]
fn rejects_symlink_that_leaves_session() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    let root = default_session_root();
    let session = rt.open_session(&root).expect("会话");
    let outside = root.join(format!("outside-{}.ts", uuid::Uuid::new_v4()));
    std::fs::write(&outside, b"secret").expect("写会话外文件");
    std::os::unix::fs::symlink(&outside, session.dir.join("linked.ts")).expect("创建链接");

    let url = session.playlist_url.replace("index.m3u8", "linked.ts");
    assert_eq!(http_get(&url).0, 404);

    rt.close_session(&session);
    let _ = std::fs::remove_file(outside);
}

#[test]
fn readiness_requires_existing_nonempty_segment() {
    let dir = std::env::temp_dir().join(format!("zapit-hls-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let seg = dir.join("seg00001.ts");

    // 无播放列表
    assert!(!check_ready_for_test(&dir));

    // 播放列表引用缺失分片
    std::fs::write(dir.join("index.m3u8"), "#EXTM3U\n#EXTINF:2,\nseg00001.ts\n").expect("写列表");
    assert!(!check_ready_for_test(&dir));

    // 空分片（hlssink2 写入中）
    std::fs::write(&seg, b"").expect("写空分片");
    assert!(!check_ready_for_test(&dir));

    // 非空分片 → 就绪
    std::fs::write(&seg, b"\x47data").expect("写分片");
    assert!(check_ready_for_test(&dir));

    let _ = first_complete_segment_in("#EXTM3U\n#EXTINF:2,\nseg00001.ts\n", Path::new(&dir))
        .expect("应解析出分片");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shutdown_stops_thread_and_cleans_sessions() {
    let rt = HlsRuntime::new(default_session_root()).expect("启动运行时");
    let s = rt.open_session(&default_session_root()).expect("会话");
    assert!(s.dir.exists());
    rt.shutdown();
    assert!(!s.dir.exists(), "停机应清理活跃会话目录");
    // 重复 shutdown 应幂等
    rt.shutdown();
}

/// 独立的清理测试根目录（不碰默认会话根）。
fn sweep_test_root() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("zapit-hls-sweep-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).expect("建测试根目录");
    root
}

#[test]
fn sweep_spares_fresh_unlocked_dir_within_grace() {
    let root = sweep_test_root();
    // 刚建目录、尚未加锁的会话（与 open_session 竞争的窗口）：宽限期内不动
    let fresh = root.join("cccccccccccccccccccccccccccccccc");
    std::fs::create_dir_all(&fresh).expect("建目录");

    assert_eq!(sweep_stale_sessions(&root, Duration::from_secs(60)), (0, 0));
    assert!(fresh.exists());
    assert_eq!(
        sweep_stale_sessions(&root.join("missing"), Duration::ZERO),
        (0, 0)
    );

    std::fs::remove_dir_all(&root).expect("清测试根目录");
}

#[test]
fn sweep_removes_stale_dirs_but_spares_held_sessions() {
    let root = sweep_test_root();
    // 旧版遗留目录：没有锁文件
    let legacy = root.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    std::fs::create_dir_all(&legacy).expect("建目录");
    std::fs::write(legacy.join("index.m3u8"), "#EXTM3U\n").expect("写播放列表");
    // 持有者已退出的目录：锁文件还在，但没人持有
    let orphan = root.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    std::fs::create_dir_all(&orphan).expect("建目录");
    std::fs::write(orphan.join(".owner"), b"").expect("写锁文件");
    // 根目录下的普通文件与非会话目录不属于清理对象
    std::fs::write(root.join("stray.txt"), b"x").expect("写杂项文件");
    std::fs::create_dir_all(root.join("unrelated-directory")).expect("写普通目录");
    // 活跃会话：归属锁由运行时持有
    let rt = HlsRuntime::new(root.clone()).expect("启动运行时");
    let live = rt.open_session(&root).expect("会话");

    assert_eq!(sweep_stale_sessions(&root, Duration::ZERO), (2, 0));
    assert!(!legacy.exists() && !orphan.exists());
    assert!(live.dir.exists(), "锁仍被持有的会话目录不能动");
    assert!(root.join("stray.txt").exists(), "非目录项不动");
    assert!(root.join("unrelated-directory").exists(), "非会话目录不动");

    // 锁随会话关闭释放，目录照常清理干净（锁文件不卡删除）
    rt.close_session(&live);
    assert!(!live.dir.exists());
    std::fs::remove_dir_all(&root).expect("清测试根目录");
}
