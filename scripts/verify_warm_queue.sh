#!/usr/bin/env bash
# 预热队列验收：连发不丢、能停、起播能插队、缓存按 LRU 压上限、失败清单查得到。
set -u
BIN="${1:-target/release}"
WORK=/tmp/warm-e2e
rm -rf "$WORK"; mkdir -p "$WORK/cache"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "  ok   $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL $1"; }

ipc() { python3 - "$1" <<'PY'
import os, socket, sys
p = os.path.expanduser('~/.config/audacious-rs/control.port')
port = int(open(p).read().strip())
s = socket.create_connection(('127.0.0.1', port), timeout=10)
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

# 长素材（排序好观察）+ 噪声素材（flac 压不动，好撑容量上限）
python3 - "$WORK/long.wav" "$WORK/noise.wav" <<'PY'
import sys, wave, struct, math, random
w = wave.open(sys.argv[1], 'wb'); w.setnchannels(2); w.setsampwidth(2); w.setframerate(44100)
buf = bytearray()
for i in range(44100 * 600):
    v = int(math.sin(2*math.pi*440*i/44100)*8000)
    buf += struct.pack('<hh', v, v)
w.writeframes(bytes(buf)); w.close()
random.seed(7)
w = wave.open(sys.argv[2], 'wb'); w.setnchannels(2); w.setsampwidth(2); w.setframerate(44100)
w.writeframes(bytes(random.getrandbits(8) for _ in range(44100 * 2 * 2 * 60)))
w.close()
PY
for n in 1 2 3 4; do
  ffmpeg -hide_banner -loglevel error -y -i "$WORK/long.wav" -c:a wavpack "$WORK/track$n.wv"
  ffmpeg -hide_banner -loglevel error -y -i "$WORK/noise.wav" -c:a wavpack "$WORK/noise$n.wv"
done

pkill -x Xvfb 2>/dev/null; pkill -x audacious-rs 2>/dev/null; sleep 1
Xvfb :98 -screen 0 1024x768x24 >"$WORK/xvfb.log" 2>&1 &
XPID=$!
sleep 2
export DISPLAY=:98 AUDACIOUS_NO_AUDIO=1 TMPDIR="$WORK/cache"
unset DDB_ENGINE

start_app() {
  "$BIN/audacious-rs" >"$WORK/$1.log" 2>&1 &
  sleep 3
}
stop_app() {
  "$BIN/audtool" quit >/dev/null 2>&1
  sleep 1
  pkill -x audacious-rs 2>/dev/null
  sleep 0.5
}

start_app queue
"$BIN/audtool" playlist-clear >/dev/null 2>&1

# ① 三条独立入口连着来（模拟大目录/多次拖入）：旧实现只转第一批，后面的直接丢
for n in 1 2 3; do
  "$BIN/audtool" playlist-add "$WORK/track$n.wv" >/dev/null 2>&1
done
seen=""; maxpending=0; last=""
for i in $(seq 1 200); do
  last=$(ipc '{"cmd":"warm-status"}')
  p=$(field "$last" pending)
  [ "$p" -gt "$maxpending" ] && maxpending=$p
  echo "$last" | grep -q '"running":true' && seen=1
  if echo "$last" | grep -q '"running":false' && [ "$p" -eq 0 ]; then break; fi
  sleep 0.2
done
echo "  峰值排队 $maxpending，收尾 $last"
[ "$maxpending" -ge 2 ] && ok "三条入口连发全部排队（峰值 $maxpending）" || bad "请求被丢了（峰值 $maxpending）"
[ -n "$seen" ] && ok "采样期内看到 running=true（后台确实在转）" || bad "采样期内没看到 running=true"
flacs=$(ls "$WORK/cache/audacious-rs-ffmpeg"/*.flac 2>/dev/null | wc -l)
[ "$flacs" -ge 3 ] && ok "3 个请求都转出了缓存（$flacs 个 flac）" || bad "缓存只有 $flacs 个 flac"
[ "$(field "$last" done)" = "$(field "$last" total)" ] && [ "$(field "$last" failed)" = "0" ] \
  && ok "收尾 done=total、failed=0" || bad "收尾状态不对：$last"

# ② 起播插队：队尾那首要能插到正在转的那一个后面
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/track$n.wv" >/dev/null 2>&1
done
boost=$(ipc "{\"cmd\":\"warm-boost\",\"args\":[\"$WORK/track4.wv\"]}")
order=""
for i in $(seq 1 400); do
  s=$(ipc '{"cmd":"warm-status"}')
  cur=$(field "$s" current)
  if [ -n "$cur" ]; then
    case " $order " in *" $cur "*) ;; *) order="$order $cur" ;; esac
  fi
  echo "$s" | grep -q '"running":false' && break
  sleep 0.1
done
echo "  转码顺序:$order（boost 返回 $boost）"
python3 - "$order" <<'PY' && ok "插队的 track4 排在 track2/track3 前面" || bad "插队没生效：$order"
import sys
order = sys.argv[1].split()
assert 'track4.wv' in order, order
idx4 = order.index('track4.wv')
rest = [order.index(n) for n in ('track2.wv', 'track3.wv') if n in order]
assert all(idx4 < i for i in rest), order
PY

# ③ 停止预热
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/track$n.wv" >/dev/null 2>&1
done
sleep 0.3
stop=$(ipc '{"cmd":"warm-stop"}')
after=$(ipc '{"cmd":"warm-status"}')
echo "  warm-stop 返回 $stop，之后 $after"
[ "$(field "$after" pending)" = "0" ] && ok "warm-stop 之后队列清空" || bad "warm-stop 没清干净：$after"
stop_app

# ④ 容量上限：8MB 上限下转 4 个压不动的噪声文件，最后必须剩很少几个
export AUDACIOUS_TRANSCODE_CACHE_MB=8
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
start_app lru
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/noise$n.wv" >/dev/null 2>&1
done
for i in $(seq 1 400); do
  s=$(ipc '{"cmd":"warm-status"}')
  echo "$s" | grep -q '"running":false' && [ "$(field "$s" pending)" = "0" ] && break
  sleep 0.3
done
total=$(du -sb "$WORK/cache/audacious-rs-ffmpeg" 2>/dev/null | cut -f1)
left=$(ls "$WORK/cache/audacious-rs-ffmpeg"/*.flac 2>/dev/null | wc -l)
echo "  上限 8MB，转完 4 个噪声文件后剩 $left 个，占用 ${total:-0} B"
[ "$left" -eq 1 ] && ok "旧缓存被 LRU 淘汰，只留最新那份（剩 $left 个 / 转 4 个）" || bad "淘汰不对（剩 $left 个）"
grep -q "转码缓存超上限" "$WORK/lru.log" && ok "日志里有「转码缓存超上限」" || bad "日志里没有淘汰记录"
stop_app

# ⑤ 失败清单：坏文件转失败要能被查到（哪个文件、exit 码、ffmpeg 原话），并且能和好文件一起转
unset AUDACIOUS_TRANSCODE_CACHE_MB
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
# 假 .ape：扩展名进 FFMPEG_EXTS，内容不是音频，ffmpeg 必然非 0 退出
printf 'not an ape at all\n%.0s' $(seq 1 200) >"$WORK/broken.ape"
start_app fail
"$BIN/audtool" playlist-clear >/dev/null 2>&1
"$BIN/audtool" playlist-add "$WORK/broken.ape" >/dev/null 2>&1
"$BIN/audtool" playlist-add "$WORK/track1.wv" >/dev/null 2>&1
for i in $(seq 1 300); do
  s=$(ipc '{"cmd":"warm-status"}')
  echo "$s" | grep -q '"running":false' && [ "$(field "$s" pending)" = "0" ] && break
  sleep 0.2
done
s=$(ipc '{"cmd":"warm-status"}')
echo "  失败案例收尾 $s"
[ "$(field "$s" failed)" -ge 1 ] && ok "底栏能取到失败条数（failed=$(field "$s" failed)）" || bad "失败没被计数：$s"

fails=$(ipc '{"cmd":"warm-failures"}')
echo "  失败清单 $fails"
python3 - "$fails" <<'PY' && ok "失败清单里有 broken.ape、带 exit 码和 ffmpeg 原因" || bad "失败清单不对：$fails"
import json, sys
data = json.loads(sys.argv[1])["data"]
assert isinstance(data, list) and data, data
item = data[0]
assert item["file"] == "broken.ape", item
assert item["path"].endswith("broken.ape"), item
assert item["exit"] is not None and item["exit"] != 0, item
assert item["reason"].strip(), item
assert item["at"] > 0, item
PY

# 好文件不能因为坏文件在旁边就被记进失败清单
python3 - "$fails" <<'PY' && ok "好文件没被误记进失败清单" || bad "好文件被误记：$fails"
import json, sys
data = json.loads(sys.argv[1])["data"]
assert all("track1.wv" not in d["file"] for d in data), data
PY

cleared=$(ipc '{"cmd":"warm-failures-clear"}')
after=$(ipc '{"cmd":"warm-failures"}')
stats=$(ipc '{"cmd":"warm-status"}')
echo "  清空返回 $cleared，之后 $after / $stats"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["data"] >= 1' "$cleared" \
  && ok "清空返回清掉的条数（$cleared）" || bad "清空返回值不对：$cleared"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["data"] == []' "$after" \
  && ok "清空后清单为空" || bad "清空没生效：$after"
[ "$(field "$stats" failed)" = "0" ] && ok "清空后失败计数跟着归零" || bad "清空后计数还在：$stats"

# ⑥ 重试：清单里的条目点「重试」会先摘掉旧记录再重新排队（还坏就再记一次）
retry=$(ipc "{\"cmd\":\"warm-retry\",\"args\":[\"$WORK/broken.ape\"]}")
for i in $(seq 1 200); do
  s=$(ipc '{"cmd":"warm-status"}')
  echo "$s" | grep -q '"running":false' && [ "$(field "$s" pending)" = "0" ] && break
  sleep 0.2
done
again=$(ipc '{"cmd":"warm-failures"}')
echo "  重试返回 $retry，重试后 $again"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["ok"]' "$retry" \
  && ok "warm-retry 有正常响应（$retry）" || bad "warm-retry 失败：$retry"
python3 - "$again" <<'PY' && ok "重试真跑了：还是坏文件，所以又被记回清单" || bad "重试没生效：$again"
import json, sys
data = json.loads(sys.argv[1])["data"]
assert len(data) == 1 and data[0]["file"] == "broken.ape", data
PY
stop_app

# ⑦ 单条取消：一条在转、三条排队，摘掉中间那条，其余照转
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
start_app cancel
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/track$n.wv" >/dev/null 2>&1
done
sleep 0.5
dropped=$(ipc "{\"cmd\":\"warm-cancel\",\"args\":[\"$WORK/track3.wv\"]}")
miss=$(ipc "{\"cmd\":\"warm-cancel\",\"args\":[\"$WORK/nope.wv\"]}")
for i in $(seq 1 600); do
  s=$(ipc '{"cmd":"warm-status"}')
  echo "$s" | grep -q '"running":false' && [ "$(field "$s" pending)" = "0" ] && break
  sleep 0.2
done
echo "  取消 track3 返回 $dropped，取消不存在的返回 $miss"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["data"] is True' "$dropped" \
  && ok "warm-cancel 摘掉了排队中的 track3" || bad "warm-cancel 没摘掉：$dropped"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["data"] is False' "$miss" \
  && ok "取消不在队列里的文件返回 false（不报错也不误删）" || bad "取消未知文件的返回值不对：$miss"
grep -q "预热转码取消单条" "$WORK/cancel.log" && ok "日志里有「预热转码取消单条」" || bad "日志里没有取消记录"
done_n=$(grep -c "FFmpeg 转码完成：.*track[0-9]\.wv" "$WORK/cancel.log" || true)
echo "  转完 $done_n 个（应为 3：track1/2/4）"
[ "$done_n" = "3" ] && ok "其余三条照转，被取消的那条没转" || bad "转完数量不对：$done_n"
grep -q "转码完成：.*track3\.wv" "$WORK/cancel.log" && bad "track3 居然还是转了" || ok "track3 没被转（取消生效）"
stop_app

# ⑧ 删曲目会撤预热：IPC 删第 3 首，它就该从队列里消失，其余照转
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
start_app delone
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/track$n.wv" >/dev/null 2>&1
done
sleep 0.5
rm1=$(ipc '{"cmd":"playlist-remove","args":[3]}')
for i in $(seq 1 600); do
  s=$(ipc '{"cmd":"warm-status"}')
  echo "$s" | grep -q '"running":false' && [ "$(field "$s" pending)" = "0" ] && break
  sleep 0.2
done
echo "  删第 3 首返回 $rm1"
grep -q "删除曲目：撤掉" "$WORK/delone.log" && ok "删曲目时撤了对应预热（日志有「删除曲目：撤掉」）" || bad "删曲目没撤预热"
grep -q "转码完成：.*track3\.wv" "$WORK/delone.log" && bad "已删除的 track3 还是转了" || ok "已删除的 track3 没被转"
done_n=$(grep -c "FFmpeg 转码完成：.*track[0-9]\.wv" "$WORK/delone.log" || true)
echo "  转完 $done_n 个（应为 3：track1/2/4）"
[ "$done_n" = "3" ] && ok "其余三条照转" || bad "转完数量不对：$done_n"
stop_app

# ⑨ 清空播放列表：整队预热一起撤（列表都没了还转什么）
rm -rf "$WORK/cache/audacious-rs-ffmpeg"
start_app delall
"$BIN/audtool" playlist-clear >/dev/null 2>&1
for n in 1 2 3 4; do
  "$BIN/audtool" playlist-add "$WORK/track$n.wv" >/dev/null 2>&1
done
sleep 0.3
"$BIN/audtool" playlist-clear >/dev/null 2>&1
sleep 2
after=$(ipc '{"cmd":"warm-status"}')
done_n=$(grep -c "FFmpeg 转码完成：.*track[0-9]\.wv" "$WORK/delall.log" || true)
echo "  清空列表后 $after，转完 $done_n 个"
grep -q "预热转码已清空队列" "$WORK/delall.log" && ok "清空列表撤掉了整队预热" || bad "清空列表没撤预热"
[ "$done_n" -le 1 ] && ok "最多只转完正在转的那 1 个（实际 $done_n）" || bad "清空后还转了 $done_n 个"
[ "$(field "$after" pending)" = "0" ] && ok "清空后 pending=0" || bad "清空后还在排队：$after"
stop_app

kill "$XPID" 2>/dev/null
echo "通过 $PASS / 失败 $FAIL"
[ "$FAIL" -eq 0 ]
