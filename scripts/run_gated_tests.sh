#!/bin/bash
# 门控集成测试逐一运行器（需 GStreamer bin 在 PATH）。
#
# 为什么逐个用例独立进程：整套房在单进程内运行会挂死或堆损坏
# （多套 gst-rtsp-server / 生产线程同进程交叉，见 docs/BUILD.md
# 已知问题 2），逐用例运行则全部稳定通过。
#
# 用法: scripts/run_gated_tests.sh
# 注意: 新增门控用例时同步更新下方 TESTS 列表。
set -u
export ZAPIT_GST_ITEST=1
cd "$(dirname "$0")/.." || exit 1

TESTS=(
  rtsp_auth_failure
  rtsp_auto_negotiates
  rtsp_connect_refused
  rtsp_es_h264_aac_full_chain
  rtsp_es_multislice_au_alignment
  rtsp_h264_es_reported_unsupported
  rtsp_play_no_media_times_out
  rtsp_tcp_full_chain
  rtsp_transport_unsupported_udp
  rtsp_udp_mode_explicit
)

pass=0; fail=0; failed_names=()
for t in "${TESTS[@]}"; do
  echo "=== $t"
  log="$(mktemp)"
  if cargo test -p media-core --test rtsp "$t" -- --test-threads=1 >"$log" 2>&1; then
    pass=$((pass + 1)); echo "  PASS"
  else
    fail=$((fail + 1)); failed_names+=("$t"); echo "  FAIL（详见 $log）"
  fi
done

echo "=== production (RTP 全链)"
log="$(mktemp)"
if cargo test -p media-core --test production -- --test-threads=1 >"$log" 2>&1; then
  pass=$((pass + 1)); echo "  PASS"
else
  fail=$((fail + 1)); failed_names+=("production"); echo "  FAIL（详见 $log）"
fi

echo "结果: $pass 通过 / $fail 失败"
if [ "$fail" -gt 0 ]; then
  printf '失败用例: %s\n' "${failed_names[*]}"
fi
exit "$fail"
