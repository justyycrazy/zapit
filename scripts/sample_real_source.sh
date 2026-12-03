#!/bin/bash
# 受控真实源采样：一次 token 窗口内完整取证。
# 用法: scripts/sample_real_source.sh <RTSP_URL> [运行秒数=300]
# 可选: ZAPIT_ZAPIT_EXE 指定被测 zapit.exe（默认 target/debug/zapit.exe）
# 产物: test-output/sample-<ts>/{zapit.log, segments/, playlist-*.m3u8, manifest.sha256, watcher.log}
# 注意: 最后一个 segment 可能是停止时截断的半成品，分析时排除（manifest 标注）。

set -u
URL="${1:?用法: sample_real_source.sh <RTSP_URL> [秒数]}"
DUR="${2:-300}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
EXE="${ZAPIT_ZAPIT_EXE:-$REPO/target/debug/zapit.exe}"
# 会话根目录与应用一致（hls-runtime 的 default_session_root：系统临时目录/zapit-hls）
SESSION_ROOT="${TMPDIR:-${TMP:-${TEMP:-/tmp}}}/zapit-hls"
TS=$(date +%Y%m%d-%H%M%S)
OUT="$REPO/test-output/sample-$TS"
SEGD="$OUT/segments"
mkdir -p "$SEGD"

echo "[$(date +%T)] 采样目录: $OUT"

ZAPIT_RTSP="$URL" ZAPIT_RTSP_TRANSPORT=tcp "$EXE" > "$OUT/zapit.log" 2>&1 &
APP_PID=$!

sleep 4
SESSION=$(ls -dt "$SESSION_ROOT"/*/ 2>/dev/null | head -1)
if [ -z "$SESSION" ]; then
  echo "[$(date +%T)] 错误: 未发现 HLS 会话目录，zapit 可能启动失败"; kill $APP_PID 2>/dev/null
  tail -20 "$OUT/zapit.log"; exit 1
fi
echo "[$(date +%T)] 会话目录: $SESSION"

# 监视器：增量复制新 segment + 周期性快照 playlist + 进程存活检测（死亡自动重启≤2次）
DEAD=0; RESTARTS=0; END=$((SECONDS + DUR))
while [ $SECONDS -lt $END ]; do
  if ! kill -0 $APP_PID 2>/dev/null; then
    DEAD=$((DEAD+1))
    echo "[$(date +%T)] zapit 进程死亡 #$DEAD" >> "$OUT/watcher.log"
    if [ $DEAD -ge 3 ] && [ $RESTARTS -ge 2 ]; then
      echo "[$(date +%T)] 放弃（进程反复死亡）" >> "$OUT/watcher.log"; break
    fi
    if [ $RESTARTS -lt 2 ]; then
      RESTARTS=$((RESTARTS+1))
      echo "[$(date +%T)] 重启 zapit #$RESTARTS" >> "$OUT/watcher.log"
      ZAPIT_RTSP="$URL" ZAPIT_RTSP_TRANSPORT=tcp "$EXE" >> "$OUT/zapit.log" 2>&1 &
      APP_PID=$!
      sleep 4
      SESSION=$(ls -dt "$SESSION_ROOT"/*/ 2>/dev/null | head -1)
    fi
  fi
  [ -d "$SESSION" ] && cp -n "$SESSION"seg*.ts "$SEGD/" 2>/dev/null
  N=$(ls "$SEGD" 2>/dev/null | wc -l)
  [ $((N % 15)) -eq 0 ] && [ $N -gt 0 ] && cp "$SESSION"index.m3u8 "$OUT/playlist-$N.m3u8" 2>/dev/null
  echo "[$(date +%T)] alive=$(kill -0 $APP_PID 2>/dev/null && echo yes || echo no) segs=$N" >> "$OUT/watcher.log"
  sleep 1
done

# 停止并等待会话目录收敛。只结束本脚本启动的进程（不按映像名结束，
# 以免误杀同时运行的其他 zapit 实例）。
kill "$APP_PID" 2>/dev/null; sleep 3
kill -9 "$APP_PID" 2>/dev/null
wait "$APP_PID" 2>/dev/null

# 最后一次全量复制 + 清单（最后一个 segment 标注为可能截断）
[ -d "$SESSION" ] && cp -n "$SESSION"seg*.ts "$SEGD/" 2>/dev/null
cp "$SESSION"index.m3u8 "$OUT/playlist-final.m3u8" 2>/dev/null
cd "$SEGD" && sha256sum *.ts > "$OUT/manifest.sha256" 2>/dev/null
LAST=$(ls -v seg*.ts 2>/dev/null | tail -1)
echo "$LAST possibly-truncated (session stopped while writing)" > "$OUT/LAST_SEGMENT_PARTIAL.txt"
echo "[$(date +%T)] 完成: $(ls "$SEGD" | wc -l) 个 segment"
echo "产物: $OUT"
