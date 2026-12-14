#!/usr/bin/env bash
# 预热队列验收：多条入口连着来不能丢；队列能停。
set -u
BIN="${1:-/home/user/Doubao/chats/38457989540065794/rust-audacious-5441/target/release}"
WORK=/tmp/warm-e2e
rm -rf "$WORK"; mkdir -p "$WORK/cache"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "  ok   $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL $1"; }

python3 - "$WORK/tone.wav" <<'PY'
import sys, wave, struct, math
w = wave.open(sys.argv[1], 'wb'); w.setnchannels(1); w.setsampwidth(2); w.setframerate(44100)
buf = bytearray()
for i in range(44100 * 240):
    buf += struct.pack('<h', int(math.sin(2*math.pi*440*i/44100)*32000))
w.writeframes(bytes(buf)); w.close()
PY
for n in 1 2 3 4; do
  ffmpeg -hide_banner -loglevel error -y -i "$WORK/tone.wav" -c:a wavpack "$WORK/big$n.wv"
done

pkill -x Xvfb 2>/dev/null; pkill -x audacious-rs 2>/dev/null; sleep 1
Xvfb :98 -screen 0 1024x768x24 >"$WORK/xvfb.log" 2>&1 &
XPID=$!
sleep 2
export DISPLAY=:98 AUDACIOUS_NO_AUDIO=1 TMPDIR="$WORK/cache"
unset DDB_ENGINE

"$BIN/audacious-rs" >"$WORK/app.log" 2>&1 &
sleep 3

ipc() { python3 - "$1" <<'PY'
import os, socket, sys
p = os.path.expanduser('~/.config/audacious-rs/control.port')
port = int(open(p).read().strip())
s = socket.create_connection(('127.0.0.1', port), timeout=5)
s.sendall((sys.argv[1] + '\n').encode())
buf = b''
while not buf.endswith(b'\n'):
    chunk = s.recv(65536)
    if not chunk: break
    buf += chunk
print(buf.decode().strip())
PY
}
field() { python3 -c 'import json,sys; print(json.loads(sys.argv[1])["data"][sys.argv[2]])' "$1" "$2"; }

"$BIN/audtool" playlist-clear >/dev/null 2>&1

# 三条独立入口连着来（模拟大目录/多次拖入）：旧实现只转第一批，后面的直接丢
for n in 1 2 3; do
  "$BIN/audtool" playlist-add "$WORK/big$n.wv" >/dev/null 2>&1
done

seen=""; maxpending=0; last=""
for i in $(seq 1 120); do
  last=$(ipc '{"cmd":"warm-status"}')
  p=$(field "$last" pending)
  [ "$p" -gt "$maxpending" ] && maxpending=$p
  echo "$last" | grep -q '"running":true' && seen=1
  if echo "$last" | grep -q '"running":false' && [ "$p" -eq 0 ]; then break; fi
  sleep 0.25
done
echo "  峰值排队 $maxpending，采样中见过 running=true：${seen:-否}"
echo "  收尾 warm-status: $last"
[ "$maxpending" -ge 2 ] && ok "三条入口连发全部排队（峰值 $maxpending）" || bad "请求被丢了（峰值 $maxpending）"
[ -n "$seen" ] && ok "采样期内看到 running=true（后台确实在转）" || bad "采样期内没看到 running=true"

flacs=$(ls "$WORK/cache/audacious-rs-ffmpeg"/*.flac 2>/dev/null | wc -l)
[ "$flacs" -ge 3 ] && ok "3 个请求都转出了缓存（$flacs 个 flac）" || bad "缓存只有 $flacs 个 flac"
[ "$(field "$last" done)" = "$(field "$last" total)" ] && [ "$(field "$last" failed)" = "0" ] \
  && ok "收尾 done=total、failed=0" || bad "收尾状态不对：$last"

# 清缓存后再灌一批，测「停止预热」
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/big$n.wv" >/dev/null 2>&1
done
sleep 0.3
stop=$(ipc '{"cmd":"warm-stop"}')
after=$(ipc '{"cmd":"warm-status"}')
echo "  warm-stop 返回: $stop"
echo "  停止后 warm-status: $after"
[ "$(field "$after" pending)" = "0" ] && ok "warm-stop 之后队列清空" || bad "warm-stop 没清干净：$after"

"$BIN/audtool" quit >/dev/null 2>&1
sleep 1
pkill -x audacious-rs 2>/dev/null
kill "$XPID" 2>/dev/null
echo "通过 $PASS / 失败 $FAIL"
[ "$FAIL" -eq 0 ]
