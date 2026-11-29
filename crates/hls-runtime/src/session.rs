//! HLS 会话：独立临时目录 + 不可预测令牌 + 就绪检测。
//!
//! 约束（PLAN.md §9）：
//! - 每次播放使用独立会话目录（temp_root/<token>/）；
//! - 令牌为 UUIDv4，不可预测，构成 URL 路径段；
//! - 播放列表 + 首批完整分片可访问后 `check_ready` 才返回 true；
//! - 会话关闭时删除目录（分片由 hlssink2 滚动删除，这里兜底清场）。

use std::path::{Path, PathBuf};

/// 一个活跃 HLS 会话的路径与 URL 信息（可 Clone，供协调层持有）。
#[derive(Debug, Clone)]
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

impl HlsSession {
    /// 在 `root` 下创建独立会话目录。目录名 = 不可预测令牌。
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
            if let Ok(meta) = std::fs::metadata(&candidate) {
                if meta.is_file() && meta.len() > 0 {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// 删除会话目录（尽力而为；失败记录日志，不 panic）。
    pub fn remove(&self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("会话目录清理失败 (dir 已省略): {e}");
            }
        }
    }
}

/// 就绪检测逻辑的独立入口，供单元测试直接喂播放列表文本。
pub fn first_complete_segment_in(playlist_text: &str, dir: &Path) -> Option<PathBuf> {
    HlsSession::first_complete_segment(playlist_text, dir)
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
