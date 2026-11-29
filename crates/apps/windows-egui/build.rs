//! windows-egui 构建脚本：开发期把 GStreamer 运行时 DLL 复制到
//! target/<profile>/，使双击 zapit.exe 无需系统 PATH（分发说明见 docs/）。
//!
//! 来源（由 PKG_CONFIG_PATH 推导，.cargo/config.toml 已设置）：
//!   <GStreamer 根>\bin\*.dll               → target/<profile>/
//!   <GStreamer 根>\lib\gstreamer-1.0\*.dll → target/<profile>/gstreamer-plugins/
//!   （运行时 main.rs 在 GStreamer 初始化前把 GST_PLUGIN_SYSTEM_PATH
//!    指向 exe 旁的 gstreamer-plugins 目录）

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    let Some(pkg_path) = std::env::var_os("PKG_CONFIG_PATH") else {
        println!("cargo:warning=未设置 PKG_CONFIG_PATH：跳过 GStreamer DLL 复制（运行需自行设置 PATH）");
        return;
    };
    // PKG_CONFIG_PATH = <root>\lib\pkgconfig → 根目录 = 上两级
    let pkg = PathBuf::from(pkg_path);
    let Some(gst_root) = pkg.parent().and_then(|p| p.parent()) else {
        return;
    };
    let bin_dir = gst_root.join("bin");
    let plugin_dir = gst_root.join("lib").join("gstreamer-1.0");
    if !bin_dir.is_dir() {
        println!(
            "cargo:warning=GStreamer bin 目录不存在，跳过 DLL 复制: {}",
            bin_dir.display()
        );
        return;
    }

    let Some(profile_dir) = profile_dir_from_out_dir() else {
        return;
    };

    copy_dlls_newer(&bin_dir, &profile_dir);
    let dst_plugins = profile_dir.join("gstreamer-plugins");
    let _ = std::fs::create_dir_all(&dst_plugins);
    copy_dlls_newer(&plugin_dir, &dst_plugins);
}

/// 从 OUT_DIR（target/<profile>/build/<crate>-<hash>/out）定位 target/<profile>。
fn profile_dir_from_out_dir() -> Option<PathBuf> {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").ok()?);
    for ancestor in out_dir.ancestors() {
        if ancestor.file_name().and_then(|s| s.to_str()) == Some("build") {
            return ancestor.parent().map(|p| p.to_path_buf());
        }
    }
    None
}

/// 复制 src 下所有 .dll 到 dst（源比目标新才复制；失败仅告警不中断构建）。
fn copy_dlls_newer(src: &Path, dst: &Path) {
    let Ok(entries) = std::fs::read_dir(src) else {
        println!("cargo:warning=无法读取 DLL 目录: {}", src.display());
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("dll") {
            continue;
        }
        let file_name = match path.file_name() {
            Some(n) => n.to_owned(),
            None => continue,
        };
        let target = dst.join(&file_name);
        let need = match (std::fs::metadata(&path), std::fs::metadata(&target)) {
            (Ok(s), Ok(t)) => {
                s.modified().ok() != t.modified().ok() || s.len() != t.len()
            }
            (Ok(_), Err(_)) => true,
            _ => false,
        };
        if need {
            match std::fs::copy(&path, &target) {
                Ok(_) => {}
                Err(e) => println!("cargo:warning=复制 {} 失败: {e}", file_name.display()),
            }
        }
    }
}
