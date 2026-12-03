//! hls-player 构建脚本。
//!
//! libmpv2-sys 只声明 `cargo:rustc-link-lib=mpv`，不提供库搜索路径；
//! 本脚本读取 MPV_DEV_DIR（指向 mpv-dev-lgpl 解压根目录），
//! 并把 `<MPV_DEV_DIR>/msvc-lib`（内含 MSVC 导入库 mpv.lib，由仓库脚本
//! scripts/gen_mpv_import_lib.ps1 从 libmpv-2.dll 生成）加为链接搜索路径。
//! 运行期 libmpv-2.dll 由同一脚本复制到 target 输出目录旁。

use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=MPV_DEV_DIR");

    let Ok(dir) = env::var("MPV_DEV_DIR") else {
        println!(
            "cargo:warning=未设置 MPV_DEV_DIR：链接将找不到 mpv.lib（指向 mpv-dev-lgpl 解压根目录后重试）"
        );
        return;
    };
    let dir = PathBuf::from(dir);
    let lib_dir = dir.join("msvc-lib");
    if !lib_dir.is_dir() {
        println!(
            "cargo:warning=MPV_DEV_DIR 已设置但缺少 msvc-lib 目录（应含 mpv.lib）：{}",
            lib_dir.display()
        );
        return;
    }
    println!("cargo:rustc-link-search=native={}", lib_dir.display());

    // 开发便利：把 libmpv-2.dll 复制到 target/<profile>/ 旁，使 cargo run 可直接加载。
    // OUT_DIR = target/<profile>/build/hls-player-*/out；
    // 通过定位名为 "build" 的祖先目录，其父目录即 target/<profile>（对多层 hash 目录稳健）。
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(out_dir);
    let mut profile_dir: Option<PathBuf> = None;
    for ancestor in out_dir.ancestors() {
        if ancestor.file_name().and_then(|s| s.to_str()) == Some("build") {
            profile_dir = ancestor.parent().map(|p| p.to_path_buf());
            break;
        }
    }
    let Some(profile_dir) = profile_dir else {
        return;
    };
    let src_dll = dir.join("libmpv-2.dll");
    let dst_dll = profile_dir.join("libmpv-2.dll");
    if src_dll.is_file()
        && (std::fs::metadata(&src_dll)
            .ok()
            .and_then(|m| m.modified().ok())
            != std::fs::metadata(&dst_dll)
                .ok()
                .and_then(|m| m.modified().ok()))
    {
        match std::fs::copy(&src_dll, &dst_dll) {
            Ok(_) => println!("cargo:warning=已复制 libmpv-2.dll → {}", dst_dll.display()),
            Err(e) => println!("cargo:warning=复制 libmpv-2.dll 失败：{e}"),
        }
    }
}
