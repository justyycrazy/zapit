//! 本机 HTTP 服务：仅监听 127.0.0.1 随机端口，按令牌路径提供会话文件。
//!
//! 约束：
//! - 只接受 GET；令牌不存在 / 路径穿越 / 文件缺失 → 一律 404（不区分原因）；
//! - Content-Type：m3u8 → application/vnd.apple.mpegurl，ts → video/mp2t；
//! - 停机：置停标志 + unblock 唤醒，线程在 recv_timeout 周期内退出，不泄漏。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tiny_http::{Header, Response, Server};

use crate::error::HlsError;
use crate::owner_lock::OwnerGuard;
use crate::session::{HlsSession, sweep_stale_sessions};

const PLAYLIST_MIME: &str = "application/vnd.apple.mpegurl";
const SEGMENT_MIME: &str = "video/mp2t";
/// 遗留会话目录的宽限期：改动时间在此之内的无主目录不动。
const STALE_SESSION_GRACE: Duration = Duration::from_secs(60);
const STALE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// 一个活跃会话在注册表中的登记项。
struct SessionEntry {
    dir: PathBuf,
    /// 会话目录的归属锁，随登记项注销而释放。
    owner: OwnerGuard,
}

struct RuntimeInner {
    server: Server,
    stop: AtomicBool,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// token → 会话登记项（活跃会话注册表）
    sessions: Mutex<HashMap<String, SessionEntry>>,
    addr: SocketAddr,
}

/// HLS 本机运行时：一个 HTTP 服务 + N 个活跃会话。
pub struct HlsRuntime {
    inner: Arc<RuntimeInner>,
}

impl HlsRuntime {
    /// 绑定 127.0.0.1 随机端口并启动服务线程；同时在后台清理 `temp_root` 下
    /// 无主的遗留会话目录（上次被强杀/崩溃的实例留下的）。
    pub fn new(temp_root: PathBuf) -> Result<Self, HlsError> {
        let server = Server::http("127.0.0.1:0").map_err(|e| HlsError::Bind(format!("{e}")))?;
        let addr = parse_listen_addr(&server);
        let inner = Arc::new(RuntimeInner {
            server,
            stop: AtomicBool::new(false),
            thread: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            addr,
        });

        let inner_for_thread = Arc::clone(&inner);
        let serve_root = temp_root.clone();
        let handle = std::thread::Builder::new()
            .name("hls-http".into())
            .spawn(move || serve_loop(inner_for_thread, serve_root))
            .map_err(|e| HlsError::Internal(format!("服务线程启动失败: {e}")))?;
        *inner.thread.lock().expect("服务线程句柄锁中毒") = Some(handle);

        // 遗留目录可能很大（每会话数 MB），放到独立线程，不阻塞调用方起播
        if let Err(e) = std::thread::Builder::new()
            .name("hls-sweep".into())
            .spawn(move || sweep_stale_sessions_logged(&temp_root, STALE_SESSION_GRACE))
        {
            diagnostics::diag_warn!("遗留会话目录清理线程启动失败: {e}");
        }

        Ok(Self { inner })
    }

    /// 服务监听地址（端口随机）。
    pub fn addr(&self) -> SocketAddr {
        self.inner.addr
    }

    /// 打开新会话：创建独立目录、加归属锁并注册令牌路径。
    pub fn open_session(&self, temp_root: &Path) -> Result<HlsSession, HlsError> {
        let session = HlsSession::create(temp_root, self.inner.addr)?;
        // 加锁失败就不能留下无主目录（会被遗留清理误删）：直接回收并报错
        let owner = match OwnerGuard::acquire(&session.dir) {
            Ok(owner) => owner,
            Err(e) => {
                session.remove();
                return Err(HlsError::SessionCreate(e));
            }
        };
        self.inner.sessions.lock().expect("会话表锁中毒").insert(
            session.token.clone(),
            SessionEntry {
                dir: session.dir.clone(),
                owner,
            },
        );
        Ok(session)
    }

    /// 关闭会话：释放归属锁、删除目录与会话状态。
    pub fn close_session(&self, session: &HlsSession) {
        // 先释放锁（登记项 drop），再删目录，避免 .owner 句柄卡住删除
        let entry = self
            .inner
            .sessions
            .lock()
            .expect("会话表锁中毒")
            .remove(&session.token);
        drop(entry);
        session.remove();
    }

    /// 停机：停止接收请求、退出服务线程并清理全部活跃会话目录。
    pub fn shutdown(&self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.server.unblock();
        let handle = self.inner.thread.lock().expect("服务线程句柄锁中毒").take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        // 兜底清理所有仍注册的会话目录
        let mut sessions = self.inner.sessions.lock().expect("会话表锁中毒");
        for (_, entry) in sessions.drain() {
            drop(entry.owner);
            match std::fs::remove_dir_all(&entry.dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => diagnostics::diag_warn!("停机会话目录清理失败: {e}"),
            }
        }
    }
}

impl Drop for HlsRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 遗留会话目录清理 + 结果日志（不输出目录名：目录名即会话令牌）。
fn sweep_stale_sessions_logged(root: &Path, min_age: Duration) {
    let (removed, failed) = sweep_stale_sessions(root, min_age);
    if removed > 0 {
        diagnostics::diag_info!("已清理遗留会话目录: {removed} 个");
    }
    if failed > 0 {
        diagnostics::diag_warn!("遗留会话目录清理失败: {failed} 个");
    }
}

fn serve_loop(inner: Arc<RuntimeInner>, temp_root: PathBuf) {
    let mut last_sweep = std::time::Instant::now();
    loop {
        if inner.stop.load(Ordering::Acquire) {
            return;
        }
        if last_sweep.elapsed() >= STALE_SWEEP_INTERVAL {
            sweep_stale_sessions_logged(&temp_root, STALE_SESSION_GRACE);
            last_sweep = std::time::Instant::now();
        }
        // 短超时轮询，保证停机标志能在 200ms 内生效
        let request = match inner.server.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(r)) => r,
            Ok(None) => continue, // 超时
            Err(e) => {
                if !inner.stop.load(Ordering::Acquire) {
                    diagnostics::diag_warn!("HTTP recv 错误: {e}");
                }
                continue;
            }
        };
        handle_request(&inner, request);
    }
}

fn handle_request(inner: &RuntimeInner, request: tiny_http::Request) {
    let method = request.method().as_str().to_owned();
    let url = request.url().to_owned();

    fn respond_error(request: tiny_http::Request, status: u16, body: &'static str) {
        let response = Response::from_string(body).with_status_code(status);
        let _ = request.respond(with_standard_headers(response, "text/plain; charset=utf-8"));
    }

    if method != "GET" {
        respond_error(request, 405, "method not allowed");
        return;
    }

    // 路径必须形如 /<token>/<filename>
    let Some((token, filename)) = split_token_path(&url) else {
        respond_error(request, 404, "not found");
        return;
    };

    let dir = {
        let map = inner.sessions.lock().expect("会话表锁中毒");
        map.get(token).map(|entry| entry.dir.clone())
    };
    let Some(dir) = dir else {
        respond_error(request, 404, "not found");
        return;
    };

    let Some(file_path) = safe_session_file(&dir, filename) else {
        respond_error(request, 404, "not found");
        return;
    };
    let Ok(bytes) = std::fs::read(&file_path) else {
        respond_error(request, 404, "not found");
        return;
    };

    let is_playlist = file_path.extension().and_then(|e| e.to_str()) == Some("m3u8");
    let ct = if is_playlist {
        PLAYLIST_MIME
    } else {
        SEGMENT_MIME
    };
    let response = Response::from_data(bytes);
    let _ = request.respond(with_standard_headers(response, ct));
}

fn with_standard_headers<R: std::io::Read>(
    mut response: Response<R>,
    content_type: &str,
) -> Response<R> {
    for (name, value) in [("Server", "zapit"), ("Content-Type", content_type)] {
        if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response = response.with_header(header);
        }
    }
    response
}

fn safe_session_file(dir: &Path, filename: &str) -> Option<PathBuf> {
    if filename.is_empty()
        || filename.contains(['\\', '/', ':'])
        || filename.contains("..")
        || filename.chars().any(|c| c.is_control())
    {
        return None;
    }
    let mut components = Path::new(filename).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return None;
    }
    if !matches!(
        Path::new(filename).extension().and_then(|ext| ext.to_str()),
        Some("m3u8" | "ts")
    ) {
        return None;
    }

    let candidate = dir.join(filename);
    let metadata = std::fs::symlink_metadata(&candidate).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return None;
    }
    let canonical_dir = std::fs::canonicalize(dir).ok()?;
    let canonical_file = std::fs::canonicalize(candidate).ok()?;
    if canonical_file.parent() != Some(canonical_dir.as_path()) {
        return None;
    }
    Some(canonical_file)
}

/// 把 "/<token>/<filename>" 拆成 (token, filename)；不合法返回 None。
fn split_token_path(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix('/')?;
    let (token, filename) = rest.split_once('/')?;
    if token.is_empty() || filename.is_empty() {
        return None;
    }
    Some((token, filename))
}

fn parse_listen_addr(server: &Server) -> SocketAddr {
    use std::net::{IpAddr, Ipv4Addr};
    server
        .server_addr()
        .to_ip()
        .unwrap_or(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
}

#[cfg(test)]
mod tests;
