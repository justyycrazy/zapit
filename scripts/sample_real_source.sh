#!/bin/bash
# 受控真实源采样：一次 token 窗口内完整取证。
# 用法: scripts/sample_real_source.sh <RTSP_URL> [运行秒数=300]
# 可选: ZAPIT_ZAPIT_EXE 指定被测 zapit.exe（默认 target/debug/zapit.exe）
# 平台: Windows + Git Bash + PowerShell（release GUI 不能用 MSYS $! 跟踪进程）
# 产物: test-output/sample-<ts>/{zapit-*.out,zapit-*.err,segments/,playlist-*.m3u8,manifest.sha256,watcher.log}
# 注意: 最后一个 segment 可能是停止时截断的半成品，分析时排除（manifest 标注）。

set -u
URL="${1:?用法: sample_real_source.sh <RTSP_URL> [运行秒数=300]}"
DUR="${2:-300}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
EXE="${ZAPIT_ZAPIT_EXE:-$REPO/target/debug/zapit.exe}"
SESSION_ROOT="${TMPDIR:-${TMP:-${TEMP:-/tmp}}}/zapit-hls"
TS=$(date +%Y%m%d-%H%M%S)
OUT="$REPO/test-output/sample-$TS"
SEGD="$OUT/segments"
mkdir -p "$SEGD"
EXE_WIN=$(cygpath -w "$EXE")
OUT_WIN=$(cygpath -w "$OUT")
export ZAPIT_RTSP="$URL" ZAPIT_RTSP_TRANSPORT=tcp

echo "[$(date +%T)] 采样目录: $OUT"

ATTEMPT=0
APP_PID=""
APP_OUT=""
APP_ERR=""
start_app() {
  ATTEMPT=$((ATTEMPT+1))
  APP_OUT="$OUT/zapit-$ATTEMPT.out"
  APP_ERR="$OUT/zapit-$ATTEMPT.err"
  rm -f "$OUT/zapit.pid"
  powershell -NoProfile -Command "
    \$p = Start-Process -FilePath '$EXE_WIN' -WorkingDirectory '$OUT_WIN' -RedirectStandardOutput '$OUT_WIN\\zapit-$ATTEMPT.out' -RedirectStandardError '$OUT_WIN\\zapit-$ATTEMPT.err' -PassThru
    Set-Content -Path '$OUT_WIN\\zapit.pid' -Value \$p.Id" >/dev/null 2>>"$OUT/watcher.log" </dev/null
  APP_PID=$(cat "$OUT/zapit.pid" 2>/dev/null)
  case "$APP_PID" in ''|*[!0-9]*) echo "[$(date +%T)] zapit 启动失败" >&2; exit 2;; esac
}

ps_alive() {
  powershell -NoProfile -Command '
if (Get-Process -Id '"$1"' -ErrorAction SilentlyContinue) { "yes" } else { "no" }' 2>/dev/null | tr -d '\r' | tail -1
}

stop_app() {
  [ -z "$APP_PID" ] && return 0
  powershell -NoProfile -Command '
$p = Get-Process -Id '"$APP_PID"' -ErrorAction SilentlyContinue
if ($null -ne $p) {
  $null = $p.CloseMainWindow()
  if (-not $p.WaitForExit(5000)) { $p.Kill() }
}' >/dev/null 2>&1
}

start_app
sleep 4
SESSION=$(ls -dt "$SESSION_ROOT"/*/ 2>/dev/null | head -1)
if [ -z "$SESSION" ]; then
  echo "[$(date +%T)] 错误: 未发现 HLS 会话目录，zapit 可能启动失败"
  stop_app
  tail -20 "$APP_OUT" "$APP_ERR" 2>/dev/null
  exit 1
fi
echo "[$(date +%T)] 会话目录: $SESSION"

DEAD=0; RESTARTS=0; END=$((SECONDS + DUR))
while [ $SECONDS -lt $END ]; do
  if [ "$(ps_alive "$APP_PID")" != "yes" ]; then
    DEAD=$((DEAD+1))
    echo "[$(date +%T)] zapit 进程死亡 #$DEAD" >> "$OUT/watcher.log"
    if [ $DEAD -ge 3 ] && [ $RESTARTS -ge 2 ]; then
      echo "[$(date +%T)] 放弃（进程反复死亡）" >> "$OUT/watcher.log"; break
    fi
    if [ $RESTARTS -lt 2 ]; then
      RESTARTS=$((RESTARTS+1))
      echo "[$(date +%T)] 重启 zapit #$RESTARTS" >> "$OUT/watcher.log"
      start_app
      sleep 4
      SESSION=$(ls -dt "$SESSION_ROOT"/*/ 2>/dev/null | head -1)
    fi
  fi
  [ -d "$SESSION" ] && cp -n "$SESSION"seg*.ts "$SEGD/" 2>/dev/null
  N=$(ls "$SEGD" 2>/dev/null | wc -l)
  [ $((N % 15)) -eq 0 ] && [ $N -gt 0 ] && cp "$SESSION"index.m3u8 "$OUT/playlist-$N.m3u8" 2>/dev/null
  echo "[$(date +%T)] alive=$(ps_alive "$APP_PID") segs=$N" >> "$OUT/watcher.log"
  sleep 1
done

stop_app
[ -d "$SESSION" ] && cp -n "$SESSION"seg*.ts "$SEGD/" 2>/dev/null
cp "$SESSION"index.m3u8 "$OUT/playlist-final.m3u8" 2>/dev/null
cd "$SEGD" && sha256sum *.ts > "$OUT/manifest.sha256" 2>/dev/null
LAST=$(ls -v seg*.ts 2>/dev/null | tail -1)
echo "$LAST possibly-truncated (session stopped while writing)" > "$OUT/LAST_SEGMENT_PARTIAL.txt"
echo "[$(date +%T)] 完成: $(ls "$SEGD" | wc -l) 个 segment"
echo "产物: $OUT"
