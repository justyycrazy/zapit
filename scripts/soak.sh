#!/bin/bash
# 端到端长跑（soak）：release zapit + 本机模拟 RTP 源，周期采样进程指标、
# 分片新鲜度与会话目录，按阈值给出 PASS/FAIL 汇总。
#
# 被测内容：进程稳定性（死亡/崩溃转储）、资源（内存/句柄/线程趋势）、
# 连续性（分片产出不中断）、退出收敛（关窗口优雅退出、无会话残留）。
# 不覆盖：高频启停换台（lifecycle 无头用例范畴）、故障注入（后续阶段）。
#
# 用法: bash scripts/soak.sh [秒数=3600] [rtp://地址]
#   第二个参数给出时为真实源模式：直接 ZAPIT_RTP=<地址> 播放，不加模拟源
#   （仅支持无凭据的 rtp://；真实源瞬断不判失败，看 seg_age 曲线人工评估）。
# 前置: 普通模式需 cargo build --release；ZAPIT_SOAK_ISOLATE_STAGING=1 时
#   需先运行 scripts/package_windows.ps1，默认测试 target/dist/windows-release。
#   可用 ZAPIT_ZAPIT_EXE 显式覆盖被测 exe。模拟源模式需本机 GStreamer。
# 产物: test-output/soak-<ts>/{soak.csv, zapit.out, zapit.err, source-*.log, watcher.log, summary.txt}
# 注意: Windows 长跑场景含杀毒/索引器并发扫描分片的真实干扰，属预期环境。
set -u
DUR="${1:-3600}"
REAL_URL="${2:-}"
ISOLATE_STAGING="${ZAPIT_SOAK_ISOLATE_STAGING:-0}"

# 分离启动（计划任务/隐藏宿主）的环境常缺 TZ，date 会回退 UTC——目录名与
# 日志时间戳整体偏移。检测到 UTC 且有 PowerShell 时，按系统本地 UTC 偏移
# 构造 POSIX TZ（东八区即 LOC-8，西五区即 LOC+5）；固定偏移，无 DST 语义。
# PowerShell 取不到时不设置，行为同现状（UTC）。
if [ "$(date +%z)" = "+0000" ] && command -v powershell >/dev/null 2>&1; then
  TZ=$(powershell -NoProfile -Command '
$m = [int][System.TimeZoneInfo]::Local.GetUtcOffset([DateTime]::Now).TotalMinutes
if ($m -ge 0) { "LOC-{0}:{1:D2}" -f [int][math]::Floor($m/60), ($m % 60) }
else { $m = -$m; "LOC+{0}:{1:D2}" -f [int][math]::Floor($m/60), ($m % 60) }' 2>/dev/null | tr -d '\r' | tail -1)
  case "$TZ" in LOC[+-]*) export TZ ;; esac
fi

REPO="$(cd "$(dirname "$0")/.." && pwd)"
if [ "$ISOLATE_STAGING" = "1" ]; then
  EXE="${ZAPIT_ZAPIT_EXE:-$REPO/target/dist/windows-release/zapit.exe}"
  [ -f "$EXE" ] || { echo "缺少 staging exe：先执行 scripts/package_windows.ps1" >&2; exit 1; }
else
  EXE="${ZAPIT_ZAPIT_EXE:-$REPO/target/release/zapit.exe}"
  [ -f "$EXE" ] || { echo "缺少 $EXE：先执行 cargo build --release" >&2; exit 1; }
fi

# 输出目录与采样常量（先于一切日志写入）
TS=$(date +%Y%m%d-%H%M%S)
OUT="$REPO/test-output/soak-$TS"
mkdir -p "$OUT"
CSV="$OUT/soak.csv"
SESSION_ROOT="${TMP:-${TEMP:-/tmp}}/zapit-hls"
SAMPLE_EVERY="${ZAPIT_SOAK_SAMPLE_EVERY:-30}"  # 采样周期（秒）
MINIMIZE_EVERY=600   # 最小化/还原干扰周期（秒）
MIN_RESOURCE_SAMPLES="${ZAPIT_SOAK_MIN_SAMPLES:-10}"
MAX_HANDLE_GROWTH_PCT="${ZAPIT_SOAK_MAX_HANDLE_GROWTH_PCT:-25}"
MAX_THREAD_GROWTH_PCT="${ZAPIT_SOAK_MAX_THREAD_GROWTH_PCT:-25}"
MAX_PRIV_GROWTH_PCT="${ZAPIT_SOAK_MAX_PRIV_GROWTH_PCT:-50}"
LOG() { echo "[$(date +%T)] $*" >> "$OUT/watcher.log"; }
LOG "被测 exe: $EXE"
echo "elapsed,pid,handles,threads,priv_mb,cpu_s,responding,seg_age_s,sessions,sess_mb" > "$CSV"

# release zapit 是 GUI 子系统程序：Git Bash 的 `exe &` + `$!` 拿到的是立即
# 退出的 MSYS 包装进程句柄，不能用；统一经 PowerShell Start-Process -PassThru
# 启动并取 Windows PID（环境变量经进程继承传入）。
EXE_WIN=$(cygpath -w "$EXE")
OUT_WIN=$(cygpath -w "$OUT")

SRC_PID=""
SRC_MODE=real
if [ -n "$REAL_URL" ]; then
  # 真实源模式：URL 仅支持无凭据的 rtp://（token 型 URL 不进本脚本与日志）
  case "$REAL_URL" in
    rtp://*) export ZAPIT_RTP="$REAL_URL" ;;
    *) echo "真实源 URL 仅支持 rtp://（rtsp/token 型不在本脚本范畴）" >&2; exit 1 ;;
  esac
  LOG "模式: 真实源 $REAL_URL"
else
  SRC_MODE=sim
  # 模拟源 gst-launch 要能加载 GStreamer DLL（安装包不把 bin 加进 PATH）
  if [ -n "${GSTREAMER_1_0_ROOT_MSVC_X86_64:-}" ] && command -v cygpath >/dev/null 2>&1; then
    export PATH="$(cygpath -u "$GSTREAMER_1_0_ROOT_MSVC_X86_64")/bin:$PATH"
  fi
  command -v gst-launch-1.0 >/dev/null 2>&1 || {
    echo "未找到 gst-launch-1.0：请把 GStreamer 的 bin 目录加入 PATH" >&2; exit 1; }
  # 探测 UDP 空闲端口（绑定测试后关闭，存在竞态窗口；探测到 zapit 绑定间隔短）
  PORT=$(powershell -NoProfile -Command '
$u = New-Object Net.Sockets.UdpClient(0)
$p = ($u.Client.LocalEndPoint -as [Net.IPEndPoint]).Port
$u.Close(); $p' 2>/dev/null | tr -d '\r' | tail -1)
  case "$PORT" in ''|*[!0-9]*) echo "UDP 端口探测失败" >&2; exit 1;; esac
  export ZAPIT_RTP="rtp://127.0.0.1:$PORT"
  LOG "模式: 本机模拟源"
fi

kill_src() { [ -n "$SRC_PID" ] && taskkill //F //PID "$SRC_PID" >/dev/null 2>&1; return 0; }

# WER LocalDumps 转储目录（按用户配置的 DumpFolder 展开，不写死本机路径；
# 本脚本经 PowerShell 启动进程，是 Git Bash 专用，cygpath/LOCALAPPDATA 恒在）
DUMPS_DIR="$(cygpath -u "${LOCALAPPDATA:?需要 LOCALAPPDATA 环境变量}")/Zapit/dumps"

# 模拟源：RTP/MPEG-TS（H.264 + MP2）单播到 127.0.0.1:PORT——与门控测试
# production.rs 同一条已验证管线，仅画面尺寸一致、端口来自探测。
# 经 powershell 启动时，Start-Process 创建的子进程会继承 powershell 的
# 标准句柄；若 powershell 的 stdout 是 bash 命令替换的捕获管道，写端就被
# 子进程（gst-launch/zapit）持有，命令替换要等它们退出才返回——脚本挂死。
# 因此 powershell 自身 stdout 弃到 /dev/null，PID 落盘后由 bash 读回。
start_source() {
  SRC_N=$((SRC_N+1))
  local pf="$OUT/source-$SRC_N.pid"
  rm -f "$pf"
  powershell -NoProfile -Command "
    \$gst = (Get-Command gst-launch-1.0).Source
    \$p = Start-Process -FilePath \$gst -ArgumentList '-e','videotestsrc','pattern=ball','is-live=true','!','video/x-raw,width=320,height=240,framerate=25/1','!','videoconvert','!','openh264enc','enable-frame-skip=false','bitrate=500000','gop-size=25','!','h264parse','config-interval=-1','!','mpegtsmux','name=mux','!','rtpmp2tpay','mtu=1316','!','udpsink','host=127.0.0.1','port=$PORT','audiotestsrc','wave=pink-noise','is-live=true','!','audio/x-raw,rate=48000,channels=2','!','audioconvert','!','avenc_mp2','bitrate=192000','!','mux.' -WorkingDirectory '$OUT_WIN' -RedirectStandardOutput '$OUT_WIN\source-$SRC_N.log' -RedirectStandardError '$OUT_WIN\source-$SRC_N.err' -PassThru -WindowStyle Hidden
    Set-Content -Path '$OUT_WIN\source-$SRC_N.pid' -Value \$p.Id" >/dev/null 2>>"$OUT/watcher.log" </dev/null
  SRC_PID=$(cat "$pf" 2>/dev/null)
}
if [ "$SRC_MODE" = "sim" ]; then
  SRC_N=0
  start_source
  case "$SRC_PID" in ''|*[!0-9]*) LOG "失败: 模拟源启动失败（见上方 powershell 报错）"; echo "FAIL 模拟源启动失败" > "$OUT/summary.txt"; exit 2;; esac
  LOG "模拟源已启动 pid=$SRC_PID port=$PORT"
fi

start_zapit() {
  rm -f "$OUT/zapit.pid"
  powershell -NoProfile -Command "
    if ('$ISOLATE_STAGING' -eq '1') {
      \$savedPath = \$env:PATH
      \$savedGst = @{}
      Get-ChildItem Env:GST* | ForEach-Object { \$savedGst[\$_.Name] = \$_.Value }
      \$env:PATH = \"\$env:SystemRoot\\System32;\$env:SystemRoot\"
      Get-ChildItem Env:GST* | Remove-Item
    }
    try {
      \$p = Start-Process -FilePath '$EXE_WIN' -WorkingDirectory '$OUT_WIN' -RedirectStandardOutput '$OUT_WIN\zapit.out' -RedirectStandardError '$OUT_WIN\zapit.err' -PassThru
      Set-Content -Path '$OUT_WIN\zapit.pid' -Value \$p.Id
    } finally {
      if ('$ISOLATE_STAGING' -eq '1') {
        \$env:PATH = \$savedPath
        Get-ChildItem Env:GST* | Remove-Item
        foreach (\$name in \$savedGst.Keys) { Set-Item \"Env:\$name\" \$savedGst[\$name] }
      }
    }" >/dev/null 2>>"$OUT/watcher.log" </dev/null
  APP_PID=$(cat "$OUT/zapit.pid" 2>/dev/null)
}
start_zapit
case "$APP_PID" in ''|*[!0-9]*) LOG "失败: zapit 启动失败（见上方 powershell 报错）"; kill_src; echo "FAIL zapit 启动失败" > "$OUT/summary.txt"; exit 2;; esac
LOG "zapit 已启动 pid=$APP_PID（ZAPIT_RTP=$ZAPIT_RTP）"

ps_alive() {
  powershell -NoProfile -Command '
if (Get-Process -Id '"$1"' -ErrorAction SilentlyContinue) { "yes" } else { "no" }' 2>/dev/null | tr -d '\r' | tail -1
}

# 等待会话目录出现（zapit 起播的标志），最多 60s
SESSION=""
for i in $(seq 1 120); do
  SESSION=$(ls -dt "$SESSION_ROOT"/*/ 2>/dev/null | head -1)
  [ -n "$SESSION" ] && break
  if [ "$(ps_alive "$APP_PID")" = "no" ]; then
    LOG "失败: zapit 在起播前退出"; tail -30 "$OUT/zapit.out" "$OUT/zapit.err" 2>/dev/null | tr -d '\r'
    kill_src
    echo "FAIL zapit 在会话目录出现前退出（详见 zapit.out）" > "$OUT/summary.txt"
    exit 2
  fi
  sleep 0.5
done
if [ -z "$SESSION" ]; then
  LOG "失败: 60s 内未出现会话目录"
  [ -n "$APP_PID" ] && taskkill //F //PID "$APP_PID" >/dev/null 2>&1
  kill_src
  echo "FAIL 60s 内未出现会话目录" > "$OUT/summary.txt"; exit 2
fi
LOG "会话目录: $SESSION"
# 基线：启动前已存在的会话目录数（其他实例的，判定残留时扣除）
BASE_SESS=$(ls -d "$SESSION_ROOT"/*/ 2>/dev/null | wc -l)
T0=$(date +%s)

# 进程一行指标: handles,threads,priv_mb,cpu_s,responding（进程不存在输出 DEAD）
ps_line() {
  powershell -NoProfile -Command '
$p = Get-Process -Id '"$1"' -ErrorAction SilentlyContinue
if ($null -eq $p) { "DEAD" }
else {
  $c = try { $p.TotalProcessorTime.TotalSeconds } catch { -1 }
  # 0.0 而非 N1：N1 随系统区域出千位分隔符（cpu_s 过千后含逗号，
  # 会把 CSV 一行拆成 11 列，其后所有列错位）
  "{0},{1},{2:0.0},{3:0.0},{4}" -f $p.HandleCount, $p.Threads.Count,
    ($p.PrivateMemorySize64/1MB), $c, $p.Responding
}' 2>/dev/null | tr -d '\r' | tail -1
}

# 最新分片年龄（秒）；目录或分片缺失输出 9999
seg_age() {
  local newest
  newest=$(ls -t "$SESSION"seg*.ts 2>/dev/null | head -1)
  if [ -z "$newest" ]; then echo 9999; return; fi
  echo $(( $(date +%s) - $(stat -c %Y "$newest") ))
}

# 会话目录：数量与总大小（MB）
session_stats() {
  local n=0 mb=0
  n=$(ls -d "$SESSION_ROOT"/*/ 2>/dev/null | wc -l)
  [ "$n" -gt 0 ] && mb=$(( $(du -sk "$SESSION_ROOT" 2>/dev/null | cut -f1) / 1024 ))
  echo "$n,$mb"
}

# 干扰：最小化 5 秒后还原（eframe 对最小化窗口只跑 logic() 不执行绘制回调，
# 属已知预期；验证播放与生产不受影响）
minimize_restore() {
  powershell -NoProfile -Command '
Add-Type -Namespace W -Name U -MemberDefinition "[DllImport(\"user32.dll\")] public static extern bool ShowWindow(IntPtr h, int c);"
$p = Get-Process -Id '"$APP_PID"' -ErrorAction SilentlyContinue
if ($p -and $p.MainWindowHandle -ne 0) {
  [W.U]::ShowWindow($p.MainWindowHandle, 6) | Out-Null   # 6 = minimize
  Start-Sleep -Seconds 5
  [W.U]::ShowWindow($p.MainWindowHandle, 3) | Out-Null   # 3 = maximize
  "ok"
} else { "no-window" }' 2>/dev/null | tr -d '\r' | tail -1
}

MAX_SEG_AGE=0; SEEN_SEG=no; SOURCE_RESTARTS=0; NEXT_MIN=$(( T0 + MINIMIZE_EVERY )); DONE=0
while [ $(( $(date +%s) - T0 )) -lt "$DUR" ]; do
  EL=$(( $(date +%s) - T0 ))
  LINE=$(ps_line "$APP_PID")
  AGE=$(seg_age)
  STATS=$(session_stats)
  echo "$EL,$APP_PID,$LINE,$AGE,$STATS" >> "$CSV"

  if [ "$LINE" = "DEAD" ]; then
    LOG "zapit 进程死亡 elapsed=${EL}s —— 检查 %LOCALAPPDATA%\\Zapit\\dumps 是否有转储"
    echo "FAIL zapit 在 elapsed=${EL}s 死亡" > "$OUT/summary.txt"
    kill_src
    ls -la "$DUMPS_DIR" >> "$OUT/watcher.log" 2>&1
    DONE=1; break
  fi
  # 9999 是"还没有分片"的哨兵（起播头几秒常态），不参与最大值统计
  if [ "$AGE" != "9999" ]; then
    SEEN_SEG=yes
    if [ "$AGE" -gt "$MAX_SEG_AGE" ]; then MAX_SEG_AGE=$AGE; fi
  fi

  # 模拟源死亡：重启一次（zapit 应自动重连；重连计为源侧故障）。真实源是
  # 外部流，瞬断由 zapit 重连兜底，不在脚本控制范围内。
  if [ "$SRC_MODE" = "sim" ] && [ "$(ps_alive "$SRC_PID")" = "no" ]; then
    LOG "模拟源死亡 elapsed=${EL}s（zapit 应自动重连）"
    if [ "$SOURCE_RESTARTS" -lt 1 ]; then
      SOURCE_RESTARTS=$((SOURCE_RESTARTS+1)); start_source
      LOG "模拟源已重启 #$SOURCE_RESTARTS"
    else
      LOG "模拟源再次死亡，不再重启（其余时长仅观察 zapit 表现）"
    fi
  fi

  if [ "$(date +%s)" -ge "$NEXT_MIN" ]; then
    R=$(minimize_restore)
    LOG "最小化/还原干扰 elapsed=${EL}s: $R"
    NEXT_MIN=$(( NEXT_MIN + MINIMIZE_EVERY ))
  fi

  sleep "$SAMPLE_EVERY"
done

[ "$DONE" -eq 1 ] && exit 2

# ---- 收敛：发 WM_CLOSE 优雅退出（taskkill 不带 /F），最多等 15s ----
LOG "结束采样，发关窗口消息（优雅退出）"
taskkill //PID "$APP_PID" >/dev/null 2>&1
EXIT_GRACEFUL=no
for i in $(seq 1 30); do
  if [ "$(ps_alive "$APP_PID")" = "no" ]; then EXIT_GRACEFUL=yes; break; fi
  sleep 0.5
done
if [ "$EXIT_GRACEFUL" = "no" ]; then
  LOG "15s 未退出，强杀（记为收敛失败）"
  taskkill //F //PID "$APP_PID" >/dev/null 2>&1
fi
kill_src
sleep 3

# ---- 汇总 ----
LEFT=$(ls -d "$SESSION_ROOT"/*/ 2>/dev/null | wc -l)
LEFT_MB=$(( LEFT > 0 ? $(du -sk "$SESSION_ROOT" 2>/dev/null | cut -f1) / 1024 : 0 ))
DUMPS=$(ls "$DUMPS_DIR" 2>/dev/null | grep -c '\.dmp$')
ERRS=$(cat "$OUT/zapit.out" "$OUT/zapit.err" 2>/dev/null | grep -c -E 'ERROR|panicked')
ROWS=$(($(wc -l < "$CSV") - 1))

# 资源趋势：前 20% 与后 20% 采样窗口的均值（awk）
read -r H1 T1 M1 H2 T2 M2 <<< "$(awk -F, -v total="$ROWS" 'NR>1 {
  n++
  if (n <= total*0.2) { h1+=$3; t1+=$4; m1+=$5; c1++ }
  else if (n > total*0.8) { h2+=$3; t2+=$4; m2+=$5; c2++ }
}
END {
  if (c1==0) c1=1; if (c2==0) c2=1
  printf "%d %d %.1f %d %d %.1f", h1/c1, t1/c1, m1/c1, h2/c2, t2/c2, m2/c2
}' "$CSV")"

growth_pct() {
  awk -v first="$1" -v last="$2" 'BEGIN {
    if (first <= 0) { print (last <= 0 ? 0 : 999); exit }
    growth = (last - first) * 100 / first
    if (growth < 0) growth = 0
    printf "%d", growth
  }'
}
HANDLE_GROWTH=$(growth_pct "$H1" "$H2")
THREAD_GROWTH=$(growth_pct "$T1" "$T2")
PRIV_GROWTH=$(growth_pct "$M1" "$M2")

NEW_LEFT=$(( LEFT - BASE_SESS ))
[ "$NEW_LEFT" -ge 0 ] || NEW_LEFT=0
{
  echo "被测 exe: $EXE"
  echo "时长: ${DUR}s（采样 $ROWS 行）；模式: $SRC_MODE；staging 环境隔离: $ISOLATE_STAGING；干扰: 最小化/还原每 ${MINIMIZE_EVERY}s；源重启: $SOURCE_RESTARTS 次"
  echo "优雅退出: $EXIT_GRACEFUL；会话残留: $NEW_LEFT 个（总 $LEFT，基线 $BASE_SESS）/ ${LEFT_MB}MB；转储: $DUMPS 个 .dmp；zapit 日志 ERROR|panic 行: $ERRS"
  echo "handles: $H1 → $H2（+${HANDLE_GROWTH}%）  threads: $T1 → $T2（+${THREAD_GROWTH}%）  privMB: $M1 → $M2（+${PRIV_GROWTH}%）"
  echo "资源阈值: 样本≥${MIN_RESOURCE_SAMPLES}，handles≤+${MAX_HANDLE_GROWTH_PCT}%，threads≤+${MAX_THREAD_GROWTH_PCT}%，privMB≤+${MAX_PRIV_GROWTH_PCT}%"
  echo "最大分片年龄: ${MAX_SEG_AGE}s（阈值 60s）"
  echo "曲线: $CSV；进程日志: $OUT/zapit.out、$OUT/zapit.err"
} > "$OUT/summary.txt"

# 判定
FAILS=""
[ "$EXIT_GRACEFUL" = "yes" ] || FAILS="$FAILS 退出未收敛"
[ "$NEW_LEFT" -le 0 ] || FAILS="$FAILS 会话残留${NEW_LEFT}个"
[ "$DUMPS" -eq 0 ] || FAILS="$FAILS 出现崩溃转储${DUMPS}个"
[ "$ERRS" -eq 0 ] || FAILS="$FAILS 日志错误${ERRS}行"
[ "$ROWS" -ge "$MIN_RESOURCE_SAMPLES" ] || FAILS="$FAILS 资源样本不足${ROWS}行"
[ "$HANDLE_GROWTH" -le "$MAX_HANDLE_GROWTH_PCT" ] || FAILS="$FAILS 句柄增幅${HANDLE_GROWTH}%"
[ "$THREAD_GROWTH" -le "$MAX_THREAD_GROWTH_PCT" ] || FAILS="$FAILS 线程增幅${THREAD_GROWTH}%"
[ "$PRIV_GROWTH" -le "$MAX_PRIV_GROWTH_PCT" ] || FAILS="$FAILS 内存增幅${PRIV_GROWTH}%"
if [ "$SEEN_SEG" = "no" ]; then
  FAILS="$FAILS 分片从未产出"
elif [ "$MAX_SEG_AGE" -gt 60 ]; then
  FAILS="$FAILS 分片断流${MAX_SEG_AGE}s"
fi

if [ -n "$FAILS" ]; then
  echo "FAIL:$FAILS" >> "$OUT/summary.txt"
  LOG "结果: FAIL:$FAILS"
  exit 1
fi
echo "PASS（自动门禁通过；资源曲线仍应人工复核，样本 $ROWS 行）" >> "$OUT/summary.txt"
LOG "结果: PASS"
exit 0
