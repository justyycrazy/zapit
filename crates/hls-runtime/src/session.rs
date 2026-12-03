//! HLS 会话：独立临时目录 + 不可预测令牌 + 就绪检测。
//!
//! 约束：
//! - 每次播放使用独立会话目录（temp_root/<token>/）；
//! - 令牌为 UUIDv4，不可预测，构成 URL 路径段；
//! - 播放列表 + 首批完整分片可访问后 `check_ready` 才返回 true；
//! - 会话关闭时删除目录（分片由 hlssink2 滚动删除，这里兜底清场）。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::owner_lock;

/// 一个活跃 HLS 会话的路径与 URL 信息（可 Clone，供协调层持有）。
#[derive(Clone)]
pub struct HlsSession {
    /// URL 路径令牌（UUIDv4，不可预测）。
    pub token: String,
    /// 播放列表完整 URL（http://127.0.0.1:<port>/<token>/index.m3u8）。
    pub playlist_url: String,
    /// 会话目录（hlssink2 的分片与播放列表写入处）。
    pub dir: PathBuf,
    /// 播放列表文件路径。
    pub playlist_path: PathBuf,
    /// 分片文件名模式（hlssink2 location 属性）。
    pub segment_pattern: PathBuf,
}

impl std::fmt::Debug for HlsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsSession")
            .field("token", &"<redacted>")
            .field("playlist_url", &"<redacted>")
            .field("dir", &"<redacted>")
            .field("playlist_path", &"<redacted>")
            .field("segment_pattern", &"<redacted>")
            .finish()
    }
}

impl HlsSession {
    /// 在 `root` 下创建独立会话目录。目录名 = 不可预测令牌。
    ///
    /// 应经 [`crate::HlsRuntime::open_session`] 调用：直接创建的目录不带归属锁，
    /// 会被遗留目录清理（见 [`sweep_stale_sessions`]）视为无主。
    pub fn create(root: &Path, addr: std::net::SocketAddr) -> Result<Self, crate::HlsError> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let dir = root.join(&token);
        std::fs::create_dir_all(&dir).map_err(crate::HlsError::SessionCreate)?;
        let playlist_url = format!("http://{addr}/{token}/index.m3u8");
        Ok(Self {
            token,
            playlist_url,
            dir: dir.clone(),
            playlist_path: dir.join("index.m3u8"),
            segment_pattern: dir.join("seg%05d.ts"),
        })
    }

    /// 就绪检测：播放列表列出 ≥1 个分片，且该分片存在且非空。
    ///
    /// 播放列表可能正处于 hlssink2 重写中途（读取失败/解析不出分片）→ 返回 false，
    /// 由调用方稍后重试；一旦就绪即稳定成立。
    pub fn check_ready(&self) -> bool {
        let Ok(text) = std::fs::read_to_string(&self.playlist_path) else {
            return false;
        };
        Self::first_complete_segment(&text, &self.dir).is_some()
    }

    /// 从播放列表文本解析第一个存在且非空的分片路径。
    fn first_complete_segment(playlist_text: &str, dir: &Path) -> Option<PathBuf> {
        for line in playlist_text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // 行格式为分片文件名（hlssink2 只写文件名，不含路径）
            let candidate = dir.join(line);
            if let Ok(meta) = std::fs::metadata(&candidate)
                && meta.is_file()
                && meta.len() > 0
            {
                return Some(candidate);
            }
        }
        None
    }

    /// 删除会话目录（尽力而为；失败记录日志，不 panic）。
    pub fn remove(&self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("会话目录清理失败 (dir 已省略): {e}");
        }
    }
}

/// 就绪检测逻辑的独立入口，供单元测试直接喂播放列表文本。
pub fn first_complete_segment_in(playlist_text: &str, dir: &Path) -> Option<PathBuf> {
    HlsSession::first_complete_segment(playlist_text, dir)
}

/// 清理 `root` 下无主的会话目录，返回（已删除, 删除失败）。
///
/// 无主 = 归属锁未被持有（含没有锁文件的旧版遗留目录），且目录在 `min_age`
/// 内未改动过。宽限期避开 `open_session` 建目录与加锁之间的窗口；活跃会话
/// 只要锁仍被持有就不会被动。符号链接/联接点不进入、不删除；单项失败只跳过。
pub(crate) fn sweep_stale_sessions(root: &Path, min_age: Duration) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return (0, 0);
    };
    let now = SystemTime::now();
    let (mut removed, mut failed) = (0, 0);
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // symlink_metadata：is_dir() 对链接/联接点为 false
        if !meta.is_dir() || owner_lock::is_held(&path) {
            continue;
        }
        let fresh = meta
            .modified()
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age < min_age));
        if fresh {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => failed += 1,
        }
    }
    (removed, failed)
}

#[cfg(test)]
pub(crate) fn check_ready_for_test(dir: &Path) -> bool {
    let s = HlsSession {
        token: String::new(),
        playlist_url: String::new(),
        dir: dir.to_path_buf(),
        playlist_path: dir.join("index.m3u8"),
        segment_pattern: dir.join("seg%05d.ts"),
    };
    s.check_ready()
}
