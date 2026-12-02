//! 会话目录归属锁：判定遗留目录是否仍被某个进程持有。
//!
//! 用 std 的文件锁独占锁住 `<会话目录>/.owner`：Windows 为 LockFileEx，Unix 为
//! flock，所有平台同一实现。锁随句柄关闭而释放：持有者退出（含崩溃/强杀）后
//! 句柄由系统关闭 → 可再加锁 → 无主。
//!
//! 探测方用自己的句柄 `try_lock`：拿到即无主（句柄随即关闭，探测拿到的锁随之
//! 释放），拿不到即有主；同进程与他进程的持锁同样可见。
//!
//! 限制：会话根目录须位于本地文件系统（NFS/SMB 上锁语义不可靠）。

use std::fs::{OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// 会话目录内的归属锁文件名。
const OWNER_FILE: &str = ".owner";

/// 归属锁句柄；存活期间对应会话目录被判定为有主。
///
/// 字段只为 RAII：drop 关闭句柄即释放锁。
#[derive(Debug)]
pub struct OwnerGuard {
    _file: std::fs::File,
}

impl OwnerGuard {
    /// 为刚创建的会话目录 `dir` 加锁（锁文件已存在视为失败）。
    pub fn acquire(dir: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join(OWNER_FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            // 锁文件刚由本次调用创建，不会有其他持有者；留作防御
            Err(TryLockError::WouldBlock) => Err(io::Error::other("归属锁已被持有")),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

/// 会话目录是否仍被持有。
///
/// 锁文件不存在 → 无主（没有锁文件的旧版遗留目录）；其他打开失败（如无权限）
/// → 有主（拿不准就不动）。
pub fn is_held(dir: &Path) -> bool {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(OWNER_FILE))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    !matches!(file.try_lock(), Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zapit-owner-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn held_until_guard_drops() {
        let dir = test_dir();
        let owner = OwnerGuard::acquire(&dir).expect("加锁");
        assert!(is_held(&dir), "持有期间应判定为有主");
        drop(owner);
        assert!(!is_held(&dir), "句柄关闭后应判定为无主");
        std::fs::remove_dir_all(&dir).expect("清临时目录");
    }

    #[test]
    fn missing_owner_file_is_unheld() {
        let dir = test_dir();
        assert!(!is_held(&dir), "没有锁文件的目录应判定为无主");
        std::fs::remove_dir_all(&dir).expect("清临时目录");
    }

    #[test]
    fn stale_owner_file_without_lock_is_unheld() {
        let dir = test_dir();
        std::fs::write(dir.join(".owner"), b"").expect("写残留锁文件");
        assert!(!is_held(&dir), "无人加锁的残留锁文件应判定为无主");
        std::fs::remove_dir_all(&dir).expect("清临时目录");
    }
}
