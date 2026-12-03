#!/usr/bin/env bash
# 门控集成测试逐一运行器：运行 media-core 中标了 #[ignore] 的 GStreamer
# 集成测试（tests/rtsp.rs、tests/production.rs 及 pipeline 销毁回归），逐用例独立进程。
#
# 为什么逐个用例独立进程：整套房在单进程内运行会挂死或堆损坏
# （多套 gst-rtsp-server / 生产线程同进程交叉，见 docs/BUILD.md
# 已知问题 2），逐用例运行则全部稳定通过。
#
# 前置条件（详见 docs/ENVIRONMENT.md）：
#   1. 本机安装 GStreamer（Windows：官方 MSVC 包；Linux：发行版包），
#      cargo 能定位到它；
#   2. 先 `cargo build --workspace`——windows-egui 的 build.rs 把运行时
#      所需插件定向复制到 target/<profile>/gstreamer-plugins/，测试进程
#      只加载这份子集（不含会损坏堆的 gstpython.dll）；
#   3. 测试进程与模拟源 gst-launch-1.0 要能加载 GStreamer DLL：Windows
#      安装包不把 bin 加进 PATH，脚本按安装包自动设置的
#      GSTREAMER_1_0_ROOT_MSVC_X86_64 补上（Git Bash 下经 cygpath 转换）；
#      其他环境要求已在 PATH 上。
#
# 用法: scripts/run_gated_tests.sh
# 用例清单自动枚举（cargo test -- --ignored --list），新增用例无需改脚本。
# 日志: target/gated-logs/<用例>.log
set -u
cd "$(dirname "$0")/.." || exit 1

if command -v cygpath >/dev/null 2>&1; then
  # Windows（Git Bash）：按安装包自动设置的安装根把 bin 前置到 PATH
  # （变量值是 Windows 形式路径，转成 MSYS 形式）。
  if [ -n "${GSTREAMER_1_0_ROOT_MSVC_X86_64:-}" ]; then
    export PATH="$(cygpath -u "$GSTREAMER_1_0_ROOT_MSVC_X86_64")/bin:$PATH"
  fi
  # 定向插件目录是测试进程的隔离前提；缺失时测试会去扫全量系统插件目录。
  if [ ! -d target/debug/gstreamer-plugins ] || [ ! -d target/debug/gstreamer-test-plugins ]; then
    echo "未找到生产/测试定向插件目录：请先执行 cargo build --workspace" >&2
    exit 1
  fi
fi

# production 测试用 gst-launch-1.0 起模拟源；缺了它后面的失败信息不好读，
# 先在这里说清楚。
if ! command -v gst-launch-1.0 >/dev/null 2>&1; then
  echo "未找到 gst-launch-1.0：请把 GStreamer 的 bin 目录加入 PATH（见 docs/ENVIRONMENT.md）" >&2
  exit 1
fi

# 用例清单：只列被 #[ignore] 的（平台条件编译的用例自然不在此列）。
mapfile -t TESTS < <(cargo test -p media-core --test rtsp -- --ignored --list 2>&1 | sed -n 's/: test$//p')
if [ "${#TESTS[@]}" -eq 0 ]; then
  echo "未枚举到任何门控用例（cargo test --list 失败？）" >&2
  exit 1
fi

pass=0; fail=0; skipped=0; failed_names=()
LOGDIR="$PWD/target/gated-logs"
mkdir -p "$LOGDIR"

# 运行一个测试目标（rtsp / production）里的单个用例；用例名为空则跑整个目标。
run_one() {
  local target="$1" name="${2:-}" log
  if [ -n "$name" ]; then
    log="$LOGDIR/$name.log"
  else
    log="$LOGDIR/$target.log"
  fi
  echo "=== ${name:-$target}"
  if [ "$target" = "lib" ]; then
    cargo test -p media-core --lib "$name" -- --ignored --test-threads=1 >"$log" 2>&1
  else
    cargo test -p media-core --test "$target" $name -- --ignored --test-threads=1 >"$log" 2>&1
  fi
  if [ $? -eq 0 ] && ! grep -q '^running 0 tests' "$log"; then
    pass=$((pass + 1)); echo "  PASS"
  elif grep -q '^running 0 tests' "$log"; then
    skipped=$((skipped + 1)); echo "  SKIP（该平台上不存在此用例，不计入通过）"
  else
    fail=$((fail + 1)); failed_names+=("${name:-$target}"); echo "  FAIL（详见 $log）"
  fi
}

for t in "${TESTS[@]}"; do
  run_one rtsp "$t"
done
run_one production
run_one lib rtsp_pipeline_releases_after_shutdown

echo "结果: $pass 通过 / $fail 失败 / $skipped 跳过"
if [ "$fail" -gt 0 ]; then
  printf '失败用例: %s\n' "${failed_names[*]}"
fi
exit "$fail"
