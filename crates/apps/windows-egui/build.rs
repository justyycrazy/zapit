//! windows-egui 构建脚本：开发期把 GStreamer 运行时 DLL **按需**复制到
//! target/<profile>/，使双击 zapit.exe 无需系统 PATH（分发说明见 docs/）。
//!
//! 复制策略（针对性，见 docs/BUILD.md）：
//! 1. 生产/测试插件分别复制到 gstreamer-plugins 与 gstreamer-test-plugins；
//!    新增元素时用 `gst-inspect-1.0 <元素名>` 反查宿主 DLL 并更新对应白名单。
//! 2. 分别从生产插件、生产+测试插件计算 **PE 导入表依赖闭包**；
//!    target 包含开发测试所需全集，运行时清单只记录生产子集。
//! 3. 已知残缺插件 gstpython.dll 不在白名单内（见 docs/BUILD.md 已知问题）。
//!
//! 来源（安装根的定位见 `find_gst_root`，不假定本机安装位置）：
//!   <GStreamer 根>\bin\*.dll               → 依赖闭包子集 → target/<profile>/
//!   <GStreamer 根>\lib\gstreamer-1.0\*.dll → 白名单子集 → target/<profile>/gstreamer-plugins/
//!   （运行时 main.rs 在 GStreamer 初始化前把 GST_PLUGIN_SYSTEM_PATH
//!    指向 exe 旁的 gstreamer-plugins 目录）
//!
//! SAFETY 注记：解析 PE 头只读字节，不涉及进程状态变更。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// zapit 直接链接的 GStreamer 库（bin 闭包种子；与 Cargo.toml 的
/// gstreamer-rs 功能集一致）。gstrtp/gstsdp/gstaudio/gstpbutils/gstvideo
/// 等由插件与 gstrtsp 的导入闭包自动带出。
const GST_LIB_SEEDS: &[&str] = &[
    "gstreamer-1.0-0.dll",
    "gstbase-1.0-0.dll",
    "gstapp-1.0-0.dll",
    "gstrtsp-1.0-0.dll",
];

/// 生产插件白名单：产品实际使用的元素 + rtspsrc 运行时隐含依赖
/// （rtpbin）+ hlssink2 内部隐含依赖（splitmuxsink/mpegtsmux/filesink）。
/// 新增元素时用 `gst-inspect-1.0 <元素名>` 反查宿主 DLL 并同步本表。
const RUNTIME_PLUGIN_ALLOWLIST: &[&str] = &[
    // 产品管线
    "gstrtsp.dll",            // rtspsrc
    "gstrtpmanager.dll",      // rtpbin（rtspsrc 会话管理，运行时按名创建）
    "gstudp.dll",             // rtspsrc UDP 传输动态创建 udpsrc/udpsink
    "gstrtp.dll",             // rtpmp2tdepay / rtph264depay / rtpmp4gdepay
    "gstmpegtsdemux.dll",     // tsdemux
    "gstvideoparsersbad.dll", // h264parse
    "gstaudioparsers.dll",    // aacparse / mpegaudioparse
    "gstlibav.dll",           // avdec_mp2float / avenc_aac / avenc_mp2（测试）
    "gstaudioconvert.dll",    // audioconvert
    "gstaudioresample.dll",   // audioresample
    "gsthls.dll",             // hlssink2
    "gstgio.dll",             // giostreamsink（hlssink2 内部 sink，按名创建；缺失时
    // 创建失败为 NULL，每分片触发 GLib-GObject-CRITICAL
    // 并退化为 splitmuxsink 默认 multifilesink 写出路径）
    "gsttypefindfunctions.dll", // typefind（媒体探测基础设施，兜底）
    "gstmpegtsmux.dll",         // mpegtsmux（splitmuxsink 内部按名创建）
    "gstmultifile.dll",         // splitmuxsink
    "gstcoreelements.dll",      // funnel / queue / fakesink / filesink / capsfilter / valve
];

const TEST_PLUGIN_ALLOWLIST: &[&str] = &[
    "gstvideotestsrc.dll",      // videotestsrc
    "gstaudiotestsrc.dll",      // audiotestsrc
    "gstvideoconvertscale.dll", // videoconvert
    "gstopenh264.dll",          // openh264enc
    "gstx264.dll",              // x264enc（多 slice 回归源）
];

/// GStreamer 安装包自动设置的安装根环境变量（MSVC x86_64）。
const GST_ROOT_ENV: &str = "GSTREAMER_1_0_ROOT_MSVC_X86_64";

fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed={GST_ROOT_ENV}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        // 只有 Windows 应用需要随 exe 分发 GStreamer 运行时；交叉编译到
        // 其他平台时（如 NAS 复用 media-core）不做任何事。
        return;
    }
    let Some(gst_root) = find_gst_root() else {
        println!(
            "cargo:warning=未找到 GStreamer 安装根（依次查找 PKG_CONFIG_PATH 中含 gstreamer-1.0.pc 的目录、环境变量 {GST_ROOT_ENV}）：跳过 GStreamer DLL 复制（运行需自行设置 PATH，见 docs/ENVIRONMENT.md）"
        );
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
    println!("cargo:rerun-if-changed={}", bin_dir.display());
    println!("cargo:rerun-if-changed={}", plugin_dir.display());

    let Some(profile_dir) = profile_dir_from_out_dir() else {
        return;
    };

    let dst_plugins = profile_dir.join("gstreamer-plugins");
    let dst_test_plugins = profile_dir.join("gstreamer-test-plugins");
    let copied_plugins = copy_plugins(&plugin_dir, &dst_plugins, RUNTIME_PLUGIN_ALLOWLIST);
    let copied_test_plugins = copy_plugins(&plugin_dir, &dst_test_plugins, TEST_PLUGIN_ALLOWLIST);

    let (runtime_set, missing_runtime) = dependency_closure(&bin_dir, &plugin_dir, &copied_plugins);
    let all_plugins = [copied_plugins.clone(), copied_test_plugins.clone()].concat();
    let (set, missing_test) = dependency_closure(&bin_dir, &plugin_dir, &all_plugins);
    for missing in [missing_runtime, missing_test].concat() {
        println!("cargo:warning=GStreamer bin 目录缺少被依赖的库: {missing}");
    }

    let dst_bin = profile_dir.clone();
    let _ = std::fs::create_dir_all(&dst_bin);
    let mut copied_bins = 0usize;
    for name in &set {
        let src = bin_dir.join(name);
        if src.is_file() {
            copy_if_newer(&src, &dst_bin.join(name));
            copied_bins += 1;
        }
    }

    let mut manifest = String::from("[bin]\n");
    for name in &runtime_set {
        if bin_dir.join(name).is_file() {
            manifest.push_str(name);
            manifest.push('\n');
        }
    }
    manifest.push_str("[plugins]\n");
    for name in &copied_plugins {
        manifest.push_str(name);
        manifest.push('\n');
    }
    if let Err(error) = std::fs::write(profile_dir.join("zapit-runtime-manifest.txt"), manifest) {
        println!("cargo:warning=写入运行时清单失败: {error}");
    }
    // 清理历史全量复制留下的多余 DLL。删除面严格限定：目标目录中
    // 存在、且其同名文件在 GStreamer 源目录中也存在、但不在本次复制
    // 集合/白名单内的 DLL（即之前由本脚本复制的内容）。其他依赖方
    // 放置的 DLL（libmpv-2.dll、accesskit、libass 等）不受影响。
    for entry in std::fs::read_dir(&dst_bin)
        .expect("读 profile 目录")
        .flatten()
    {
        let path = entry.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let is_dll = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"));
        if is_dll && bin_dir.join(&name).is_file() && !set.contains(&name.to_ascii_lowercase()) {
            let _ = std::fs::remove_file(&path);
        }
    }
    for entry in std::fs::read_dir(&dst_plugins)
        .expect("读插件目录")
        .flatten()
    {
        let path = entry.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let is_dll = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"));
        if is_dll
            && plugin_dir.join(&name).is_file()
            && !RUNTIME_PLUGIN_ALLOWLIST
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&name))
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    for entry in std::fs::read_dir(&dst_test_plugins)
        .expect("读测试插件目录")
        .flatten()
    {
        let path = entry.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let is_dll = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"));
        if is_dll
            && plugin_dir.join(&name).is_file()
            && !TEST_PLUGIN_ALLOWLIST
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&name))
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    println!(
        "cargo:warning=已按需复制 {} 个运行时库 + {} 个生产插件 + {} 个测试插件",
        copied_bins,
        copied_plugins.len(),
        copied_test_plugins.len()
    );
}

fn copy_plugins(plugin_dir: &Path, dst: &Path, allowlist: &[&str]) -> Vec<String> {
    let _ = std::fs::create_dir_all(dst);
    let mut copied = Vec::new();
    for name in allowlist {
        let src = plugin_dir.join(name);
        if src.is_file() {
            copy_if_newer(&src, &dst.join(name));
            copied.push(name.to_string());
        } else {
            println!("cargo:warning=白名单插件缺失: {}", src.display());
        }
    }
    copied
}

fn dependency_closure(
    bin_dir: &Path,
    plugin_dir: &Path,
    plugins: &[String],
) -> (BTreeSet<String>, Vec<String>) {
    let mut set: BTreeSet<String> = GST_LIB_SEEDS.iter().map(|s| s.to_string()).collect();
    for plugin in plugins {
        if let Some(imports) = pe_direct_imports(&plugin_dir.join(plugin)) {
            set.extend(imports.into_iter().map(|name| name.to_ascii_lowercase()));
        }
    }
    let mut queue: Vec<String> = set.iter().cloned().collect();
    let mut scanned = BTreeSet::new();
    let mut missing = Vec::new();
    while let Some(name) = queue.pop() {
        let src = bin_dir.join(&name);
        if !src.is_file() {
            if name.starts_with("gst")
                || name.starts_with("glib")
                || name.starts_with("gobject")
                || name.starts_with("gio")
                || name.starts_with("gmodule")
                || name.starts_with("ffi-")
                || name.starts_with("avcodec")
                || name.starts_with("avformat")
                || name.starts_with("avutil")
                || name.starts_with("swresample")
                || name.starts_with("swscale")
                || name.starts_with("x264")
            {
                missing.push(name);
            }
            continue;
        }
        if !scanned.insert(name.clone()) {
            continue;
        }
        if let Some(imports) = pe_direct_imports(&src) {
            for import in imports {
                let import = import.to_ascii_lowercase();
                if set.insert(import.clone()) {
                    queue.push(import);
                }
            }
        }
    }
    (set, missing)
}

/// 定位 GStreamer 安装根（含 `bin\` 与 `lib\gstreamer-1.0\`），不假定本机
/// 安装位置。
///
/// 依次尝试：
/// 1. `PKG_CONFIG_PATH` 中第一个含 `gstreamer-1.0.pc` 的目录上溯两级
///    （`<根>\lib\pkgconfig`）——gstreamer-rs 链接的就是这一套安装，复制
///    的运行时库与之一致；逐项检查，`PKG_CONFIG_PATH` 有多项时同样成立；
/// 2. 安装包自动设置的环境变量 `GSTREAMER_1_0_ROOT_MSVC_X86_64`。
fn find_gst_root() -> Option<PathBuf> {
    let is_gst_root =
        |root: &Path| root.join("bin").is_dir() && root.join("lib").join("gstreamer-1.0").is_dir();
    if let Some(pkg_path) = std::env::var_os("PKG_CONFIG_PATH") {
        for dir in std::env::split_paths(&pkg_path) {
            if !dir.join("gstreamer-1.0.pc").is_file() {
                continue;
            }
            if let Some(root) = dir.parent().and_then(Path::parent)
                && is_gst_root(root)
            {
                return Some(root.to_path_buf());
            }
        }
    }
    std::env::var_os(GST_ROOT_ENV)
        .map(PathBuf::from)
        .filter(|root| is_gst_root(root))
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

/// 复制单个文件（源比目标新才复制；失败仅告警不中断构建）。
fn copy_if_newer(src: &Path, dst: &Path) {
    let need = match (std::fs::metadata(src), std::fs::metadata(dst)) {
        (Ok(s), Ok(t)) => s.modified().ok() != t.modified().ok() || s.len() != t.len(),
        (Ok(_), Err(_)) => true,
        _ => false,
    };
    if need && let Err(e) = std::fs::copy(src, dst) {
        println!(
            "cargo:warning=复制 {} 失败: {e}",
            src.file_name().unwrap_or_default().display()
        );
    }
}

/// 解析 PE 文件（EXE/DLL）导入表中的直接依赖 DLL 名（纯 std 实现）。
/// 非法/非 PE 文件返回 None。
fn pe_direct_imports(path: &Path) -> Option<Vec<String>> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 64 || data[0..2] != [0x4D, 0x5A] {
        return None;
    }
    let e_lfanew = u32::from_le_bytes(data[0x3C..0x40].try_into().ok()?) as usize;
    if e_lfanew + 24 > data.len() || data[e_lfanew..e_lfanew + 4] != [0x50, 0x45, 0x00, 0x00] {
        return None;
    }
    let num_sections =
        u16::from_le_bytes(data[e_lfanew + 6..e_lfanew + 8].try_into().ok()?) as usize;
    let opt_size = u16::from_le_bytes(data[e_lfanew + 20..e_lfanew + 22].try_into().ok()?) as usize;
    let opt = e_lfanew + 24;
    let magic = u16::from_le_bytes(data[opt..opt + 2].try_into().ok()?);
    let dd_off = opt + if magic == 0x20B { 112 } else { 96 };
    if dd_off + 16 > data.len() {
        return None;
    }
    let imp_rva = u32::from_le_bytes(data[dd_off + 8..dd_off + 12].try_into().ok()?) as usize;
    if imp_rva == 0 {
        return Some(Vec::new());
    }
    let sec_table = opt + opt_size;
    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let b = sec_table + i * 40;
        if b + 40 > data.len() {
            break;
        }
        let va = u32::from_le_bytes(data[b + 12..b + 16].try_into().ok()?) as usize;
        let vsz = u32::from_le_bytes(data[b + 8..b + 12].try_into().ok()?) as usize;
        let raw = u32::from_le_bytes(data[b + 20..b + 24].try_into().ok()?) as usize;
        sections.push((va, vsz.max(raw), raw));
    }
    let rva2off = |rva: usize| -> Option<usize> {
        sections
            .iter()
            .find(|(va, vsz, _)| *va <= rva && rva < va + vsz)
            .map(|(va, _, raw)| raw + (rva - va))
    };
    let mut off = rva2off(imp_rva)?;
    let mut out = Vec::new();
    loop {
        if off + 20 > data.len() {
            break;
        }
        let name_rva = u32::from_le_bytes(data[off + 12..off + 16].try_into().ok()?) as usize;
        if name_rva == 0 {
            break;
        }
        let noff = rva2off(name_rva)?;
        let end = data[noff..].iter().position(|b| *b == 0)? + noff;
        out.push(String::from_utf8_lossy(&data[noff..end]).into_owned());
        off += 20;
    }
    Some(out)
}
