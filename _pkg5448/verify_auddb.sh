#!/usr/bin/env bash
# 验收 auddb：ddb 解码内核 + CUE 分轨接进 rust-audacious 后的实际播放行为。
#
# 为什么要在无头环境跑：这台机器没有声卡，ALSA 的 null 设备会让 OutputStream
# 假成功，Sink 拿不到消费者就立刻 empty，于是"起播→判空→再起播"空转，测不出东西。
# 所以脚本用 AUDACIOUS_NO_AUDIO=1 强制走静音解码——那条路会把样本真的读出来，
# 位置也按真实时间轴推进，seek 走的也是解码器的 seek。
#
# 用法：scripts/verify_auddb.sh [二进制目录，默认 target/release]
set -u

BIN_DIR="${1:-target/release}"
APP="$BIN_DIR/audacious-rs"
TOOL="$BIN_DIR/audtool"
[ -x "$APP" ] || { echo "找不到 $APP，先 cargo build --release -p audacious-rs -p audtool"; exit 2; }
[ -x "$TOOL" ] || { echo "找不到 $TOOL"; exit 2; }

WORK="${TMPDIR:-/tmp}/auddb-verify"
mkdir -p "$WORK"
DISPLAY_NUM=":97"
PASS=0
FAIL=0

ok()  { PASS=$((PASS+1)); echo "  ok   $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL $1"; }

# 3 秒 440Hz 单声道 WAV：能算出精确样本数（132300）
python3 - "$WORK/tone.wav" <<'PYWAV'
import sys, wave, struct, math
path = sys.argv[1]
rate, secs = 44100, 3
w = wave.open(path, 'wb'); w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
buf = bytearray()
for i in range(rate * secs):
    buf += struct.pack('<h', int(math.sin(2 * math.pi * 440 * i / rate) * 32000))
w.writeframes(bytes(buf)); w.close()
PYWAV

# 同一份音频切 3 轨，每轨 1 秒
cat > "$WORK/tones.cue" <<'CUE'
FILE "tone.wav" WAVE
  TRACK 01 AUDIO
    TITLE "第一段"
    PERFORMER "测试"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "第二段"
    INDEX 01 00:01:00
  TRACK 03 AUDIO
    TITLE "第三段"
    INDEX 01 00:02:00
CUE

pkill -x Xvfb 2>/dev/null; pkill -x audacious-rs 2>/dev/null; sleep 1
Xvfb "$DISPLAY_NUM" -screen 0 1024x768x24 >"$WORK/xvfb.log" 2>&1 &
XPID=$!
sleep 2
export DISPLAY="$DISPLAY_NUM"

cleanup() {
  "$TOOL" quit >/dev/null 2>&1
  sleep 1
  pkill -x audacious-rs 2>/dev/null
  kill "$XPID" 2>/dev/null
}
trap cleanup EXIT

start_app() {
  # $1=是否开 ddb（1/0），$2=日志名
  if [ "$1" = "1" ]; then export DDB_ENGINE=1; else unset DDB_ENGINE; fi
  export AUDACIOUS_NO_AUDIO=1
  "$APP" >"$WORK/$2.log" 2>&1 &
  sleep 3
}

stop_app() {
  "$TOOL" quit >/dev/null 2>&1
  sleep 1
  pkill -x audacious-rs 2>/dev/null
}

field() { python3 -c 'import json,sys; print(json.load(sys.stdin).get(sys.argv[1],""))' "$1"; }
info()  { "$TOOL" current-info 2>/dev/null; }

echo "== A/B：同一条 3 秒 WAV，ddb 开 / 关 =="
for mode in 1 0; do
  start_app "$mode" "app-$mode"
  "$TOOL" playlist-clear >/dev/null 2>&1
  "$TOOL" playlist-add "$WORK/tone.wav" >/dev/null 2>&1
  cnt=$("$TOOL" playlist-count 2>/dev/null | tr -d '\r')
  [ "$cnt" = "1" ] && ok "mode=$mode 入列表 1 首" || bad "mode=$mode 入列表 $cnt"
  "$TOOL" playlist-play 1 >/dev/null 2>&1
  sleep 1
  A=$(info); B=$(sleep 1; info)
  len_a=$(echo "$A" | field length); pos_a=$(echo "$A" | field position)
  pos_b=$(echo "$B" | field position); fmt=$(echo "$B" | field format)
  python3 - "$len_a" "$pos_a" "$pos_b" <<'PYLEN' && ok "mode=$mode 时长 3.0、位置在推进（$pos_a → $pos_b）" || bad "mode=$mode 时长/位置不对（len=$len_a $pos_a→$pos_b）"
import sys
l, a, b = map(float, sys.argv[1:4])
sys.exit(0 if abs(l - 3.0) < 0.01 and b > a + 0.5 else 1)
PYLEN
  if [ "$mode" = "1" ]; then
    case "$fmt" in *ddb*) ok "mode=1 解码来源标为 ddb（format=$fmt）";; *) bad "mode=1 format 没标 ddb（$fmt）";; esac
    grep -q "静音解码使用 ddb 内核" "$WORK/app-1.log" && ok "mode=1 日志确认走 ddb 内核" || bad "mode=1 日志里没有 ddb 内核记录"
  else
    case "$fmt" in *ddb*) bad "mode=0 不该出现 ddb 标记（$fmt）";; *) ok "mode=0 走原解码路径（format=$fmt）";; esac
  fi
  "$TOOL" seek 1.2 >/dev/null 2>&1
  sleep 1
  C=$(info); pos_c=$(echo "$C" | field position)
  python3 - "$pos_c" <<'PYSEEK' && ok "mode=$mode seek 1.2 后位置 ${pos_c}s（应落在 1.2~2.6）" || bad "mode=$mode seek 后位置 ${pos_c}s"
import sys
p = float(sys.argv[1])
sys.exit(0 if 1.1 < p < 2.6 else 1)
PYSEEK
  stop_app
done

echo "== CUE 分轨（ddb / symphonia 两条路径）=="
for mode in 1 0; do
  start_app "$mode" "cue-$mode"
  "$TOOL" playlist-clear >/dev/null 2>&1
  added=$("$TOOL" playlist-add "$WORK/tones.cue" 2>/dev/null | tr -d '\r')
  cnt=$("$TOOL" playlist-count 2>/dev/null | tr -d '\r')
  [ "$added" = "3" ] && [ "$cnt" = "3" ] && ok "mode=$mode CUE 拆成 3 轨（count=$cnt）" || bad "mode=$mode CUE 拆轨数不对（add=$added count=$cnt）"

  # 每轨时长都必须是 1.0：最后一轨最容易错，拿整文件时长当自己的
  l1=$("$TOOL" playlist-song 1 2>/dev/null | field length)
  l2=$("$TOOL" playlist-song 2 2>/dev/null | field length)
  l3=$("$TOOL" playlist-song 3 2>/dev/null | field length)
  python3 - "$l1" "$l2" "$l3" <<'PYCUE' && ok "mode=$mode 三轨时长都是 1.0（$l1/$l2/$l3）" || bad "mode=$mode 三轨时长不对（$l1/$l2/$l3）"
import sys
lens = [float(x) for x in sys.argv[1:4]]
sys.exit(0 if all(abs(l - 1.0) < 0.02 for l in lens) else 1)
PYCUE

  "$TOOL" playlist-play 1 >/dev/null 2>&1
  sleep 0.6
  A=$(info)
  t1=$(echo "$A" | field title); len1=$(echo "$A" | field length); pos1=$(echo "$A" | field position)
  python3 - "$len1" "$pos1" <<'PYPLAY' && ok "mode=$mode 第一轨时长 1.0、位置在推进（${pos1}s）" || bad "mode=$mode 第一轨 len=$len1 pos=$pos1"
import sys
l, p = float(sys.argv[1]), float(sys.argv[2])
sys.exit(0 if abs(l - 1.0) < 0.02 and 0.3 < p < 1.02 else 1)
PYPLAY
  [ "$t1" = "第一段" ] && ok "mode=$mode 播的是第一轨（$t1）" || bad "mode=$mode 播成了 $t1"

  "$TOOL" seek 0.2 >/dev/null 2>&1
  sleep 0.2
  B=$(info); seek_pos=$(echo "$B" | field position)
  python3 - "$seek_pos" <<'PYIN' && ok "mode=$mode 轨内 seek 0.2 后位置 ${seek_pos}s（应落在 0.2~0.7）" || bad "mode=$mode 轨内 seek 后 ${seek_pos}s"
import sys
p = float(sys.argv[1])
sys.exit(0 if 0.15 < p < 0.75 else 1)
PYIN

  # 1 秒的轨道放完必须自动进下一轨。
  # 从第一轨头重播 + 小步轮询：每次 audtool 调用本身要几百毫秒，
  # 只睡一个固定时长会越过第二轨（机器慢的时候必然踩到）。
  "$TOOL" playlist-play 1 >/dev/null 2>&1
  t2=""; idx2=""
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    sleep 0.2
    C=$(info); t2=$(echo "$C" | field title); idx2=$(echo "$C" | field index)
    [ "$t2" != "第一段" ] && break
  done
  [ "$t2" = "第二段" ] && ok "mode=$mode 第一轨放完自动进第二轨（index=$idx2）" || bad "mode=$mode 没自动推进（$t2）"

  stop_app
done

# ---- 多 FILE 的 CUE：每轨一个音频，INDEX 01 各按各的文件时间轴 ----
# 造法和真实发片一样：两个文件分别 1s+1s / 2s，CUE 里两个 FILE 段。
python3 - "$WORK" <<'PYMF'
import struct, math, sys, os
work = sys.argv[1]; sr = 44100
def wav(name, segs):
    data = b''
    for f, d in segs:
        n = int(sr * d)
        data += b''.join(struct.pack('<h', int(math.sin(2*math.pi*f*i/sr)*20000)) * 2 for i in range(n))
    open(os.path.join(work, name), 'wb').write(
        b'RIFF' + struct.pack('<I', 36 + len(data)) + b'WAVEfmt ' +
        struct.pack('<IHHIIHH', 16, 1, 2, sr, sr*4, 4, 16) + b'data' +
        struct.pack('<I', len(data)) + data)
wav('mf1.wav', [(440, 1.0), (660, 1.0)])
wav('mf2.wav', [(880, 2.0)])
open(os.path.join(work, 'multi.cue'), 'w').write(
    'FILE "mf1.wav" WAVE\n'
    '  TRACK 01 AUDIO\n    TITLE "MF-A1"\n    INDEX 01 00:00:00\n'
    '  TRACK 02 AUDIO\n    TITLE "MF-A2"\n    INDEX 01 00:01:00\n'
    'FILE "mf2.wav" WAVE\n'
    '  TRACK 03 AUDIO\n    TITLE "MF-B1"\n    INDEX 01 00:00:00\n')
PYMF

start_app 1 "multifile"
"$TOOL" playlist-clear >/dev/null 2>&1
added=$("$TOOL" playlist-add "$WORK/multi.cue" 2>/dev/null | tr -d '\r')
cnt=$("$TOOL" playlist-count 2>/dev/null | tr -d '\r')
[ "$added" = "3" ] && [ "$cnt" = "3" ] && ok "mode=1 多 FILE CUE 拆成 3 轨（count=$cnt）" || bad "mode=1 多 FILE CUE 拆轨数不对（add=$added count=$cnt）"

l1=$("$TOOL" playlist-song 1 2>/dev/null | field length)
l2=$("$TOOL" playlist-song 2 2>/dev/null | field length)
l3=$("$TOOL" playlist-song 3 2>/dev/null | field length)
p3=$("$TOOL" playlist-song 3 2>/dev/null | field path)
python3 - "$l1" "$l2" "$l3" "$p3" <<'PYLEN' && ok "mode=1 多 FILE 三轨 1.0/1.0/2.0，第三轨指向 mf2（$l1/$l2/$l3）" || bad "mode=1 多 FILE 时长或路径不对（$l1/$l2/$l3 $p3）"
import sys
l1, l2, l3, p3 = float(sys.argv[1]), float(sys.argv[2]), float(sys.argv[3]), sys.argv[4]
ok = abs(l1-1.0) < 0.02 and abs(l2-1.0) < 0.02 and abs(l3-2.0) < 0.02 and p3.endswith('mf2.wav')
sys.exit(0 if ok else 1)
PYLEN

"$TOOL" playlist-play 3 >/dev/null 2>&1
sleep 0.6
p=$(info | field position)
python3 - "$p" <<'PYMU' && ok "mode=1 多 FILE 第三轨能播（位置 ${p}s）" || bad "mode=1 多 FILE 第三轨不推进（${p}s）"
import sys
sys.exit(0 if float(sys.argv[1]) > 0.05 else 1)
PYMU
stop_app

# ---- INDEX 00 pre-gap：CD 语义里 pre-gap 属于下一轨 ----
# mf1.wav 共 2 秒：TRACK 01 从 0 起，TRACK 02 写 INDEX 00 00:00:50 / INDEX 01 00:01:00。
# 正解是第一轨到 0.667 秒就停（0:00:50 = 50/75 秒），第二轨从 1.0 秒起到文件尾 2.0（长度 1.0）。
cat > "$WORK/pregap.cue" <<'CUE'
FILE "mf1.wav" WAVE
  TRACK 01 AUDIO
    TITLE "PG-1"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "PG-2"
    INDEX 00 00:00:50
    INDEX 01 00:01:00
CUE
start_app 1 "pregap"
"$TOOL" playlist-clear >/dev/null 2>&1
added=$("$TOOL" playlist-add "$WORK/pregap.cue" 2>/dev/null | tr -d '\r')
l1=$("$TOOL" playlist-song 1 2>/dev/null | field length)
l2=$("$TOOL" playlist-song 2 2>/dev/null | field length)
python3 - "$added" "$l1" "$l2" <<'PYPG' && ok "mode=1 pre-gap：第 1 轨 0.67s（到 INDEX 00 收口）、第 2 轨 1.0s（$l1/$l2）" || bad "mode=1 pre-gap 时长不对（add=$added $l1/$l2）"
import sys
added, l1, l2 = sys.argv[1], float(sys.argv[2]), float(sys.argv[3])
sys.exit(0 if added == '2' and abs(l1 - 50/75) < 0.02 and abs(l2 - 1.0) < 0.02 else 1)
PYPG
stop_app

echo "== FFmpeg 兜底格式上的 CUE 分轨（.wv）=="
# symphonia 解不了 wavpack，ddb 也解不了（vendored 内核没有 C 插件）。
# 正解：先整文件转成无损 FLAC 缓存一次，再在 flac 上按区间裁——采样精确、缓存只一份。
if command -v ffmpeg >/dev/null 2>&1; then
  ffmpeg -hide_banner -loglevel error -y -i "$WORK/tone.wav" -c:a wavpack "$WORK/tone.wv" 2>/dev/null
  cat > "$WORK/tones-wv.cue" <<'CUE'
FILE "tone.wv" WAVE
  TRACK 01 AUDIO
    TITLE "WV-1"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "WV-2"
    INDEX 01 00:01:00
  TRACK 03 AUDIO
    TITLE "WV-3"
    INDEX 01 00:02:00
CUE
  for mode in 1 0; do
    start_app "$mode" "wv-$mode"
    "$TOOL" playlist-clear >/dev/null 2>&1
    added=$("$TOOL" playlist-add "$WORK/tones-wv.cue" 2>/dev/null | tr -d '\r')
    l1=$("$TOOL" playlist-song 1 2>/dev/null | field length)
    l2=$("$TOOL" playlist-song 2 2>/dev/null | field length)
    l3=$("$TOOL" playlist-song 3 2>/dev/null | field length)
    python3 - "$added" "$l1" "$l2" "$l3" <<'PYWV' && ok "mode=$mode .wv CUE 三轨都是 1.0s（$l1/$l2/$l3）" || bad "mode=$mode .wv CUE 时长不对（add=$added $l1/$l2/$l3）"
import sys
added = sys.argv[1]
lens = [float(x) for x in sys.argv[2:5]]
sys.exit(0 if added == '3' and all(abs(l - 1.0) < 0.03 for l in lens) else 1)
PYWV
    # 第 3 轨（2.0→3.0）必须真能从 2.0 起播，而不是把整个文件从头放
    "$TOOL" playlist-play 3 >/dev/null 2>&1
    sleep 1.35
    T3=$("$TOOL" current-info 2>/dev/null)
    t3t=$(echo "$T3" | field title); t3p=$(echo "$T3" | field position); t3s=$(echo "$T3" | field status)
    python3 - "$t3t" "$t3p" "$t3s" <<'PYWVP' && ok "mode=$mode .wv 第 3 轨按区间播（1.35s 后 $t3t / ${t3p}s / $t3s）" || bad "mode=$mode .wv 第 3 轨播成了整文件（$t3t / ${t3p}s / $t3s）"
import sys
title, pos, st = sys.argv[1], float(sys.argv[2]), sys.argv[3]
# 第 3 轨 [2.0,3.0) 长 1.0 秒：1.35 秒后应该已经切轨/停下；
# 若错误地把整个 3 秒文件从头放，会看到仍停在 WV-3 且位置越过 1.05。
sys.exit(0 if (title != 'WV-3' or st == 'stopped' or pos <= 1.05) else 1)
PYWVP
    # 第一次跑会打"FFmpeg 转码"，之后命中缓存就没有这行，两种都算走通
    if grep -q "FFmpeg 转码" "$WORK/wv-$mode.log" || ls "${TMPDIR:-/tmp}"/audacious-rs-ffmpeg/*.flac >/dev/null 2>&1; then
      ok "mode=$mode .wv 走了 ffmpeg 转码/缓存"
    else
      bad "mode=$mode .wv 没走 ffmpeg 转码"
    fi
    # 加列表后应立刻挂后台预热；热缓存时可能已经转好，不打日志，两种都算过
    if grep -q "预热转码" "$WORK/wv-$mode.log" || ls "${TMPDIR:-/tmp}"/audacious-rs-ffmpeg/*.flac >/dev/null 2>&1; then
      ok "mode=$mode 后台预热转码有动作"
    else
      bad "mode=$mode 没有后台预热"
    fi
    # 兜底路径轨内 seek 靠重开 sink 落地，位置基准必须是绝对时间轴。
    # 注意要在整文件上验：CUE 轨只有 1 秒，seek 1.5 会越过段尾被收口。
    "$TOOL" playlist-clear >/dev/null 2>&1
    "$TOOL" playlist-add "$WORK/tone.wv" >/dev/null 2>&1
    "$TOOL" playlist-play 1 >/dev/null 2>&1
    sleep 0.35
    "$TOOL" seek 1.5 >/dev/null 2>&1
    sleep 0.65
    S=$("$TOOL" current-info 2>/dev/null)
    sp=$(echo "$S" | field position); ss=$(echo "$S" | field status)
    python3 - "$sp" "$ss" <<'PYWS' && ok "mode=$mode 兜底整文件 seek 1.5 后位置 ${sp}s" || bad "mode=$mode 兜底 seek 后位置 ${sp}s（$ss）"
import sys
pos, st = float(sys.argv[1]), sys.argv[2]
# 3 秒文件 seek 到 1.5 再放 0.65 秒，位置应落在 1.45~2.45；
# 基准没重置会看到 ~0.6，用旧相对量加会越过 2.6。
sys.exit(0 if st != 'stopped' and 1.45 <= pos <= 2.45 else 1)
PYWS
    stop_app
  done
else
  echo "  skip 没有 ffmpeg，跳过 .wv 兜底用例"
fi

echo "== 结果：$PASS 通过，$FAIL 失败 =="
[ "$FAIL" -eq 0 ]
