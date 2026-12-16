# auddb：把 ddb-rs 的解码内核接进 rust-audacious

一句话：**只换解码，不换输出。** rodio 的 `Sink`、EQ、频谱、IPC、UI 一行没动，`DDB_ENGINE` 环境变量在同一个二进制里切换解码路径，可以拿同一条文件做 A/B。

## 为什么值得接

ddb-rs 那边已经做完了 symphonia/ffmpeg 都不负责的几件事：

- **CUE 分轨**：`Track::range(path, start, end)` + `RangeDecoder` 在外层裁区间，解码器本身永远从文件头解，偏移只在一处算。`mm:ss:ff` 里的 `ff` 是 1/75 秒，不是采样点。
- **mp3 gapless 的宿主侧修正**：1152 = 576 + 529 + 7，symphonia 不做这件事，跨曲会有 1~6ms 的缝隙。
- **C 插件解码器**（Linux）：`.ape` / `.wv` 这类只有 C 插件才认的容器，宿主 Rust 化之后走 `DB_decoder_t` ABI 调用。

## 改动清单

| 文件 | 改动 |
|------|------|
| `crates/auddb/Cargo.toml` | 新 crate：`rodio 0.20` + `ddb-abi` / `ddb-engine` / `ddb-host` |
| `crates/auddb/src/lib.rs` | `DdbSource`：`open` / `open_range` / `seek_to` / `position` / `duration` + `Iterator` + `Source`，4 个单测 |
| `crates/auddb/examples/dump.rs` | 手工排查用：把一条文件按 `DdbSource` 解一遍，打印样本数与均值 |
| `Cargo.toml` | workspace `members` 加 `crates/auddb` |
| `crates/audacious/Cargo.toml` | 加 `auddb = { path = "../auddb" }` |
| `crates/audacious/src/engine.rs` | 见下 |
| `crates/audcore/src/playlist.rs` | `Entry.range`（`Range{start,end}`）+ `Entry::from_range` + `Playlist::add_range` |
| `crates/audacious/src/ipc_server.rs` | `is_cue` / `add_cue`：CUE 拆轨入口，IPC 加文件、目录递归、UI 批量添加三处共用 |
| `scripts/verify_auddb.sh` | 无头验收 21 项（解码 A/B 9 项 + CUE 分轨 12 项） |

`engine.rs` 的四处改动：

1. **字段** `ddb_path: Option<PathBuf>`：记下当前走 ddb 的本地文件。
2. **`try_device_start_at(path, seek)`**：原 `try_device_start` 转调它。拿到输出句柄后先试 ddb，成功就 `Sink::append(DdbSource → EqSource → TapSource)` 直接返回；失败 `log::warn!` 后回退 symphonia/ffmpeg——**一个打不开的文件不该挡住整条播放链**。
3. **`seek`**：`ddb_path` 非空时丢掉旧 sink、按新位置重开一个源（见下面「为什么 seek 要重开」）。
4. **`NullPlayer`**：抽了 `NullDecode` trait（`next_sample` / `sample_rate_hz` / `channel_count` / `total_secs` / `jump_to`），`SymSource` 与 `DdbSource` 各实现一份，静音解码也走同一套解码选择。否则"有声卡"和"没声卡"两种环境会解出不同的东西，验收和真机对不上。

## CUE 分轨怎么接的

一张 `.cue` 进列表要变成 N 首独立的歌，改了三层：

1. **`auddb::cue_tracks`**：解析 CUE，把 `FILE` 行按 **CUE 所在目录** 解析成绝对路径（不是当前工作目录），没写 `FILE` 时按同名音频猜扩展名；每轨给出 `(start, end)`；终点只在「下一轨还在同一个 `FILE` 里」时取下一轨的 `INDEX 00`（有则用 pre-gap，无则用 `INDEX 01`），跨文件/最后一轨用该文件 `media_duration()` 探到的总时长收口。多文件 CUE（一个 `FILE` 跟一组 TRACK，DVD/整轨专辑常见）因此每轨都对着自己那个音频，`INDEX 01` 各按各的时间轴解释。
2. **`audcore::Entry`** 加了 `range: Option<Range>`（`serde` 带默认值，老列表文件照读），`length` 取 `end-start` 而不是整文件时长；`Playlist::add_range` 按 `(path, start)` 去重。
3. **引擎**：`start()` 把区间传给 `try_device_start_at(path, seek, range)`；ddb 走 `DdbSource::open_range`，symphonia 走新增的 `SymSource::open_range`（跳到起点 + **样本计数卡终点**）；`seek` 重开时把 `ddb_range` 一起带上，否则一跳转就退回整文件。

最后一轨的时长是最容易错的地方：实测第一版把整张专辑的 3.0 秒当成了最后一轨的时长，列表里显示 3:00、进度条也按 3 秒走。修法是探一次文件时长当它的 `end`。

symhonia 那条路（不开 `DDB_ENGINE`）也能分轨，靠的是 `SymSource` 里的 `remaining: Option<u64>` 逐样本递减——按时间判断会在包边界附近多放几十毫秒。

## 两个必须记住的坑

**seek 为什么重开源**：rodio 0.20 的 `SeekError::NotSupported` 是**结构体变体**，且 `underlying_source` 只收 `&'static str`——装不下 ddb 的错误类型。所以 `DdbSource::try_seek` 固定返回不支持，真正的跳转由引擎层调 `DdbSource::seek_to`：`sink.stop()` + 用 `Some(target)` 重开一个源。代价是几十毫秒的重建延迟，换来跨轨跳转也准确（`RangeDecoder` 的区间裁剪在重开时重新生效）。

**f32 → i16 为什么不能直接 `as`**：Rust 的 `as i16` 是**饱和转换**，C 的 `cvttss2si` 是截断。直接用会让过载样本贴死在 32767，听感上是硬削顶。这里显式 `clamp(-1,1) * 32767.0` 再 `round()`。

## 怎么用

```bash
# 原路径（对照组）
cargo run --release -p audacious-rs

# ddb 解码
DDB_ENGINE=1 cargo run --release -p audacious-rs

# 无头机器（没有声卡，或声卡被 ALSA null 设备顶替）
AUDACIOUS_NO_AUDIO=1 DDB_ENGINE=1 cargo run --release -p audacious-rs
```

`AUDACIOUS_NO_AUDIO=1` 是这一轮补的：这台云主机没有声卡，但 ALSA 的 null 设备让 `OutputStream::try_default()` **假成功**，Sink 拿不到消费者就立刻 `empty()`，引擎于是"起播→判空→再起播"空转，位置永远是 0。设这个变量直接进静音解码路径，位置按真实时间轴推进，才能测出东西。

## 验证

`cargo test -p auddb` → **4 passed**：

- `opens_and_decodes_a_wav`：声道/采样率/时长正确，样本非静音
- `seek_moves_position`：`seek_to(0.05)` 后位置落在 0.05±0.03
- `decoded_samples_match_original_pcm`：**逐样本对拍** 4410 个样本与造 WAV 时写入的 PCM，误差 ≤2 LSB
- `range_keeps_only_the_requested_slice`：0.3 秒文件取 `[0.1, 0.2)`，样本数 4410±8，起点落在 0.1 秒的正相位附近（证明真的裁了区间，不是从 0 开始放）

`scripts/verify_auddb.sh` → **21/21**（无头真机，A/B 双模式跑同一份 3 秒 440Hz WAV + 一张切 3 轨的 CUE）：

```
ok   mode=1 入列表 1 首
ok   mode=1 时长 3.0、位置在推进（1.022 → 2.020）
ok   mode=1 解码来源标为 ddb（format=WAV · ddb）
ok   mode=1 日志确认走 ddb 内核
ok   mode=1 seek 1.2 后位置 2.198s
ok   mode=0 入列表 1 首 / 时长 3.0 / 位置推进 / 无 ddb 标记 / seek 正常
ok   mode=1 CUE 拆成 3 轨（count=3）
ok   mode=1 三轨时长都是 1.0（1.0/1.0/1.0）
ok   mode=1 第一轨时长 1.0、位置在推进（0.604s）
ok   mode=1 播的是第一轨（第一段）
ok   mode=1 轨内 seek 0.2 后位置 0.386s
ok   mode=1 第一轨放完自动进第二轨（index=1）
ok   mode=0 CUE 拆成 3 轨 / 三轨 1.0 / 位置推进 / 播第一轨 / 轨内 seek / 自动推进
```

另外手工验了两件脚本没覆盖的事：**重启后队列仍保留区间**（`已恢复上次的播放队列：3 首`，三轨仍是 1.0），以及 `cargo test --release -p audacious-rs` 新增的 `null_player_honours_range_and_finishes_at_end`（2 秒文件取 `[0.2,0.6)`，0.2 秒内位置不超过区间长度 0.4）。

`cargo check -p audacious-rs` 0 error；`cargo build --release -p audacious-rs -p audtool` 8m32s 通过，产物在 `target/release/`。

## `.ape` / `.wv`：不走 ddb，走 ffmpeg 转码 + 区间裁

这两个容器 vendored 的 ddb 内核（纯 symphonia）解不了，需要 C 插件 ABI 那一整套（`ddb-host`）。
本轮改成本机 ffmpeg 兜底，代价是首次播放要转码一次：

- `FFMPEG_EXTS` 里加了 `wv`（`ape` 本来就在）。命中这些扩展名时**不再白试一次 ddb**，直接交给 ffmpeg。
- `open_range_with_fallback()`：symphonia 能解就按原文件裁区间；解不了就先把**整个文件**转成无损 FLAC
  缓存一份，再在 flac 上 `SymSource::open_range(start, end)`。
  没有在 ffmpeg 上直接 `-ss/-t`：那会给每条 CUE 轨各生成一份整轨缓存（20 轨专辑就是 20 份），
  而且 fast-seek 会把切点落到帧边界上；flac 上 seek 是采样精确的，一份缓存服务整张专辑。
  缓存从 PCM WAV 换成 FLAC 是因为**一次 APE 实测**：flac L5 4.2s / 27.8MB，wav 4.0s / 43.5MB，
  时间几乎一样，体积小 36%；`-compression_level 0` 不会更快（4.2s）反而更大（29.6MB），所以保持默认。
- `engine::media_duration_any()`：CUE 最后一轨没有"下一轨起点"当终点，只能取文件总时长；
  ape/wv 上 symphonia 探不到时长，这里**先读 ffmpeg 打印的 `Duration:` 头**（`ffmpeg -i`，0.14s），
  读不出才转码读头。之前是"整盘转码后读 wav 头"，一张 4 分半的 APE 要 4 秒多，
  `playlist-add` 会把 IPC 的 3 秒超时顶穿（`os error 10060`）。
  否则最后一轨会把**整张专辑**的长度当成自己的（3 秒专辑里最后一轨显示 3.0 秒而不是 1.0 秒）。

验收里加了 `.wv` 一节（`verify_auddb.sh` 31 项）：三轨时长都是 1.0、第 3 轨从 2.0 秒按区间起播、
ddb 开/关两条路径都走通。

## 同文件连续轨之间的缝隙：一条 sink 排队

CUE 专辑每轨之间能听见的那一下「断」，来自「停旧 sink → 建新 sink → 等第一个缓冲填满」这段空档。
rodio 的 `Sink` 是独立混音源，`Sink::append` 才是同一混音源内的顺序排队，队列切换是采样连续的。

- 判断条件收紧到「**同一个文件**且上一轨终点 == 下一轨起点（容差 0.02s）」，乱序、随机、跨文件一概不排队。
- 接近段尾 0.45s 时 `prefetch_next()` 把下一段 `append` 进当前 sink，`chain` 记下这段的播放列表索引、时长与播完标记。
- **换段判定不用「位置突然变小」这种猜测**：rodio 的 `Sink::get_pos()` 是**当前源内**的位置，队列换段才归零，
  于是"seek 到段尾"这种「源已经播完但位置还没到长度」的情况会漏判，表现为位置冻住、索引不动。
  现在每个排队的源外面套一层 `SegSource`，读到 EOF 就置位一个 `Arc<AtomicBool>`，换段变成确定事件；
  位置突变只留作兜底。
- `seek` 在 CUE 轨上是「本轨段内位置」：重开 sink 后 `ddb_pos_base = target` 补回偏移，
  并把当前段重新放进 `chain`，所以拖到轨中间、甚至压到轨尾，都能无缝接着下一轨。
- 位置显示在段内（进度条 0..轨长），每换一轨曲名/艺人/专辑都会刷新（`refresh_titles()`）。

Windows 真机验收：3 秒 3 轨 / 10 秒 5 轨连续 CUE，日志里只有一次 `play #0`，每 2 秒一次
`衔接下一轨到同一个 sink` + `链上换段`，位置与索引逐轨跟随；`seek 1.0`、`seek 9`（压线）、暂停/恢复均正常。

换格式也验过（都是 ddb 原生解，走同一条链）：

- **FLAC**：10 秒 5 轨（每轨 2.0s），`format` 显示 `FLAC · ddb`，4 次衔接、10 秒放完。
- **MP3**：同一份 CUE 换 `tone10.mp3`，`MP3 · ddb`，五轨 2.0s 照样首尾相接，
  MP3 的编码器延迟由 ddb 的解码器内部消化，不会在轨边界上漂。
- **极短轨**：6 轨 ×0.2s（CUE 用 15 帧步进），0.2s 段长小于 0.45s 的预取阈值，
  `prefetch_next()` 在起播时就把后续段一段段排队，1 秒内 5 次换段，最后一段 2.0s 收口，位置/索引都对。

## 真实 APE 上的三轨：ffmpeg 兜底路径也走一条链

拿一张真的整轨 `.ape` 验了一遍（4 IN LOVE《一千零一个愿望》，44.1k / 16bit / 立体声 / 877kbps /
28MB / 4:18），自造 CUE 切成 60s / 60s / 138.333s 三轨：

- `format` 显示 `APE · FFmpeg`——走转码路径，不是 ddb；首次把 258 秒立体声转成
  29,098,218 B 的无损 FLAC（`%TEMP%\audacious-rs-ffmpeg\*.flac`，4.5 秒），之后同一文件命中缓存
  （再起播 0.34s）。转码前先写 `<key>.flac.part`，成功后原子改名，被杀/崩溃只会留一个垃圾 `.part`。
- `playlist-add` 0.40s：时长直接读 `ffmpeg -i` 打印的 `Duration: 00:04:18.33`（0.14s），不整盘转码。
- 播放只有一次 `play #0`，然后 `衔接下一轨到同一个 sink @60.000s` → `链上换段：第 1 段`、
  `@120.000s` → `第 2 段`，曲名/艺人逐轨跟随；末轨 138.333s 播完 `stopped`。
- 轨内 seek（这条路径不是 ddb，`Sink::try_seek` 跳完 `get_pos()` 的基准会乱，
  UI 会从跳转点继续往下淌原进度）：现在和 ddb 一样**重开 sink**，新源在段内 `target` 处起播，
  `ddb_pos_base = target`。实测 `seek 20` → 21.1s、`seek 55` → 59.6s 接第 2 轨、
  `seek 136`（末轨）→ 138.33s 收口 `stopped`，位置不再漂。
- 列表三轨 01:00 / 01:00 / 02:18，末轨时长来自 `ffmpeg -i` 的 `Duration:` 头，不再退化成整张专辑。

这一轮顺手修掉四个坑：

- **时长探测会把整张 APE 当 MP3 扫**：`auddb::media_duration` 对 ape 交了 symphonia，内置 mp3
  解复用器会逐帧跳过「垃圾」，28MB 文件刷出 5,465 行 warn，`playlist-add` 卡 0.35 秒（IPC 有超时风险）。
  现在 `auddb` 先按扩展名白名单判断（flac/mp3/wav/ogg/opus/m4a/aac/caf 才给 symphonia），
  ape/wv 直接判否、交给 `ffmpeg -i` 读头；同样一次 `playlist-add` 从 5,465 行、0.35s
  降到 5 行、0.07s。
- **`.part` 后缀会让 flac muxer 初始化失败**：写临时文件时 ffmpeg 按扩展名猜容器，
  `.flac.part` 猜不出来，报 `Error initializing the muxer ... Invalid argument`（exit -22）。
  必须显式 `-f flac`，不然后台多线程一重试就"转码失败"连环刷。
- **多条线程同时要同一份缓存会互踩**：起播、兜底重试、时长兜底都可能同时进 `transcode()`，
  两个 ffmpeg 往同一个文件写会互相截断、还可能留下半截 flac 被当成"转好了"。
  现在按缓存 key 一把 `Mutex`，进锁后二次查缓存，只有一个真正转。
- **`ffmpeg.disabled` 会静默关掉整个 ffmpeg 兜底**：设置页点「卸载」会在程序目录写这个 8 字节标记，
  之后 `ffmpeg_path()` 一律返回 None，`.ape/.wv` 全部报「没有找到 ffmpeg」。换机器/排查时先看
  程序目录里有没有它，删掉即可恢复。

## v5.44.2：冷起播从 4.5 秒压到 0.2 秒

`playlist-add` 之后不再等用户点播放才转码，而是立刻把一个后台任务挂上去：

- 三条入口都会触发预热：`audtool playlist-add`（`ipc_server.rs`）、拖拽/打开文件（`app::add_paths`）、
  扫描目录（`app::poll_scan`）。新增条目的路径从 `before..pl.len()` 里取，只转 `needs_ffmpeg` 的格式。
- 预热是**单线程串行**的（`WARM_RUNNING` 忙时丢弃新请求），和起播共用同一把 key 锁：
  用户真点播放时会等在锁上，拿到的是刚转好的缓存，不会重复转一遍。
- 底栏（队列旁边）显示 `转码缓存 0/1 文件名`，状态来自 `engine::warm_transcode_state()`。
- 实测（28MB / 258 秒真 APE，冷缓存）：`playlist-add` 171ms，预热 5.5s 后台转完，
  之后 `play → position 0.38s @0.5s`，即 **~0.2 秒出声**；此前冷缓存起播要 4.5 秒。

缓存也做成可见、可清：

- 设置页「解码插件」下多一行 `转码缓存 N 个文件 · X MB`，旁边「清理」调 `clear_transcode_cache()`
  一次删掉 `%TEMP%\audacious-rs-ffmpeg\*`，下次播放重新转。
- `transcode_key()` 把 path + 文件长度 + mtime 哈希成 key（`DefaultHasher` 固定 seed，跨进程一致），
  `transcode_cached()` 用来判断命中，避免旧逻辑里"转码前先 stat 输出文件"的重复代码。

`scripts/verify_auddb.sh` 加了两条断言（`.wv` 段内）：加列表后必须看到 `预热转码`（或已有 flac 缓存），
以及兜底路径 `seek 1.5` 后再放 0.65s，位置必须落在 1.45~2.45——位置基准没重置就会看到 ~0.6。

CI 也补上了（`.github/workflows/ci.yml`）：`ubuntu-22.04` 上装 openssl/alsa/wayland/xkb 依赖，
跑 `cargo build --release --workspace` + 三个 crate 的单测；另有一个 `verify` job 跑端到端脚本，
标了 `continue-on-error`——GitHub runner 没声卡，播放时钟可能推不动，只作参考不阻塞合并。


## v5.44.3：设置页能看见 ddb 内核在干什么

设置页「迷你模式」下面多了一节「解码内核 ddb」：

- `引擎开关 DDB_ENGINE 开 · 本次运行已解码 N`：`N` 是 `build_source` 里 ddb 分支成功打开源文件的次数
  （`DDB_OK`）。有回退时多一行 `回退 symphonia/ffmpeg X 次`（`DDB_FALLBACK`，ddb 打不开就 +1 再降级）。
  计数是本次进程的，重启归零——本来就想看「这一轮到底走了几条 ddb」。
- 原生格式一行写明 ddb 自己能解的（FLAC / MP3 / OGG-Vorbis / Opus / WAV / PCM / MP4-AAC），
  并点明 APE、WMA、DSD 仍走 FFmpeg，省得把「内核不懂」当成「播放器坏了」。
- 内核自检一行是静态文案：ddb-engine 55 项单测 + 集成 4/4/5、auddb 7 项、播放器 26 项，
  鼠标悬停能看到 `cargo test --release` 的完整口径。

顺手加了一条 IPC 命令：`{"cmd":"settings"}`（`open-settings` 同义）——外部置位一个 `AtomicBool`，
UI 下一帧消费并打开设置窗口。脚本里验 UI 时不用再去找齿轮按钮的坐标了。

> 计数只在 `build_source` 的 ddb 分支里 +1，所以预取（`prefetch_next`）和 CUE 逐段打开都会计入，
> 而 APE 这条 ffmpeg 路径永远不涨——这正好是「ddb 到底参与了多少」的真实口径。


## v5.44.4：预热改成真队列，能停，也不再丢请求

上一版的预热是「忙就丢」：`WARM_RUNNING.swap(true)` 成功才转，否则整批新请求直接扔掉。
拖一个大目录（或连续几次拖入）时几条入口会连着来几批路径，只有第一批被转，剩下的要等用户真去点
播放才补——预热的意义就白费了。

改成一条 `VecDeque` 待转队列：

- `warm_transcode_start()` 现在只做「过滤 + 去重 + 入队」，然后 `warm_arm()` 保证有且只有一个
  `transcode-warm` worker 在消费。忙的时候新请求只是往后排，不再丢。
- 去重口径：同一路径队列里已有、缓存里已有、文件不存在、不需要 ffmpeg 的，一律跳过；
  抽成纯函数 `warm_enqueue()`，单测 `warm_enqueue_dedups_and_filters` 用临时文件直接验。
- 收尾用 `warm_worker_done()`：worker 退出时先放 `WARM_RUNNING`，再看队列——空则收尾，非空就再起一轮。
  顺序反过来会出现「push 撞上退出」导致请求留在队列里没人转。
- `warm_transcode_cancel()` 清空队列（返回丢掉几个），正在转的那一个会转完——ffmpeg 子进程不硬杀，
  半截 `.flac.part` 反而更脏。

UI 与 IPC：

- 底栏「转码缓存 N/M 文件名」后面补 `（排队 K）`，有失败再补 `· 失败 J`。
- 设置页「解码插件」下多一行 `后台预热 N/M·排队 K·当前文件名·失败 J` 和「停止预热」按钮。
- 新 IPC：`{"cmd":"warm-status"}` 返回 `{running,done,total,pending,failed,current}`，
  `{"cmd":"warm-stop"}` 返回清掉的队列长度。脚本验队列不用再猜界面坐标。
- `warm_transcode_state()` 改成跑完也保留 `done/total`（底栏靠第一个字段决定显不显示），
  设置页和脚本都能回看这一轮转了多少。

验收：新增 `scripts/verify_warm_queue.sh`（5 条断言，Xvfb + 无头静音解码）——240 秒素材造 4 个 `.wv`，
三次独立 `playlist-add` 连着发，要求峰值排队 ≥2、采样期内看到 `running=true`、3 个 flac 全部落地、
收尾 `done==total` 且 `failed==0`；再灌一批后 `warm-stop` 要求 `pending` 归零。实测全部通过。
`scripts/verify_auddb.sh` 仍是 35 通过 / 0 失败，`cargo test --release`：auddb 7、ddb-engine 55
（+集成 4/4/5）、audacious-rs 27 passed / 1 ignored（新增的那条预热队列单测）。


## v5.44.5：起播插队 + 缓存按 LRU 压上限

上一版的队列是严格 FIFO：拖一张 20 轨专辑进来，用户点第 15 首，后台还在从头顺着转，
点中的那首排在队尾。这版补两件事。

**起播插队**

- `warm_transcode_boost(path)`：把这首先提到队首（已在队里就挪到队首，没排过就补一个）。
- 真正起播时除了插队还抬一个前台计数（`WARM_FOREGROUND` + `ForegroundGuard`），
  预热 worker 每取下一个任务前先 `warm_wait_foreground()`——用户点的那首在前台转的时候，
  后台不抢 CPU / 磁盘。队列空了就直接返回，不会白等。
- worker 每转一个前先问 `transcode_cached()`：前台已经转好的直接跳过，不重复烧一遍。
- 坏处是插队后那首还在队列里会被 worker 再看到一次，靠上面这条跳过兜住；`.part` 与原子改名不变。

**缓存上限（LRU）**

- 以前只有「7 天过期」，挡不住大专辑：一张 APE 专辑转出来 200~300MB，十几张就能把 `%TEMP%` 撑爆。
- 现在每转完一个就 `enforce_cache_limit()`：按 mtime 从旧到新删，直到总量回到上限以内。
  上限默认 2 GB，用 `AUDACIOUS_TRANSCODE_CACHE_MB` 调。
- **永远保留最新一份**：单个文件本身可能就比上限大（一整张专辑），一路按上限删会把刚转完的删掉，
  预热等于白转。淘汰逻辑抽成纯函数 `plan_evictions()`，单测直接喂 (路径, 大小, 时间)。
- 设置页那行改成 `转码缓存 N 个文件 · X / 2048.0 MB`，悬停说明上限与调法。

**验收**：`scripts/verify_warm_queue.sh` 扩到 8 条断言——连发不丢、峰值排队、全部落缓存、
收尾一致、`warm-boost` 让队尾那首插到 `track2/track3` 前面（实测顺序 `track1 → track4 → track2 → track3`）、
`warm-stop` 清队列、8MB 上限下转 4 个压不动的噪声文件只剩最新 1 个、日志出现「转码缓存超上限」。全过。
`verify_auddb.sh` 仍 35/0；`cargo test --release`：audacious-rs 28 passed / 1 ignored（新增 LRU 单测）。

Windows 真机（5.44.5 包，`DDB_ENGINE=1`、ffmpeg 在 PATH）：`audtool 5.44.5`；`zhang.ape` 258.333s
直接在播（`APE · FFmpeg`，3 秒后位置 2.49s）；`tone10.mp3` 显示 `MP3 · ddb`；日志
`预热转码入队：1 个文件（队列 1）` → `FFmpeg 转码完成（6.8s，缓存 27.8 MB）` → `预热转码队列已清空`。



## v5.44.8：转码失败不再是「一个数字」

**问题**：以前 ffmpeg 转码失败只在日志里留一行 `预热转码失败 …`，UI 上只多一个 `失败 1`。
用户知道「坏了一个」，但不知道**是哪个文件、ffmpeg 说了什么**——大目录里翻不出来，报 issue 也没法贴证据。

**做法**

- 引擎侧记一份失败清单：`TranscodeFailure { file, path, exit, reason, at }`，
  环形队列上限 20 条（`TRANSCODE_FAIL_CAP`），只存内存不落盘，重启即清。
- `transcode()` 失败分支里直接 `record_transcode_failure(path, exit_code, stderr_tail)`，
  所以**预热转码和手动起播转码**失败都会进清单，`reason` 就是 ffmpeg stderr 原文，不做加工。
- 底栏原来那串 `· 失败 1` 变成可点按钮 `转码失败 1`（强调色）；点开是一个窗口，
  逐条列出「文件名 · exit N · 几秒前」+ 报错原文（可选中复制，悬停看完整路径）。
  窗口在队列转完之后**仍然保留**——用户回头找的时候才是它有用的时候。
- 设置页那行预热进度也随之保留：转完从「后台预热」变成「上次预热 1/1 · 失败 1」，
  旁边就是「查看失败」；「停止预热」在空闲时置灰，不再是个能点但没用的按钮。
- 失败条数统一取自清单长度（`warm_queue_stats()` 不再读 `WarmJob.failed`），
  所以「清空记录」之后底栏和设置页的数字会一起归零。

**IPC**（脚本 / 截图用）

- `{"cmd":"warm-failures"}`（别名 `transcode-failures`）→ `[{file,path,exit,reason,at}]`，新的在前。
- `{"cmd":"warm-failures-clear"}` → 清掉的条数。
- `{"cmd":"open-failures"}` → 让播放器把失败窗口弹出来（省得用鼠标点）。

**验收**：`scripts/verify_warm_queue.sh` 扩到 14 条断言，新增 6 条走真实失败路径——
拿一个扩展名是 `.ape`、内容是文本的假文件（`ffmpeg: Invalid data found when processing input`），
断言「底栏能取到失败条数」「清单里有 broken.ape、带非 0 exit 码和 ffmpeg 原话」
「好文件没被误记进失败清单」「清空返回条数、清空后清单为空、失败计数跟着归零」。全过。
`verify_auddb.sh` 仍 35/0；`cargo test --release`：audacious-rs 29 passed / 1 ignored
（新增 `push_failure_keeps_newest_and_caps`：新的排最前、超上限挤掉最老的）。



## v5.44.9：预热能取消单条，失败能重试

v5.44.8 把「失败」变成了可查的清单，但这轮之前只有两个粗暴的出口：整队清空、清单清空。
补上真正的两个动作：

**单条取消**

- 右键播放列表里的某一首，菜单里多一项「取消预热」——**只在这个文件确实还在排队时出现**，
  免得点了一下什么也没发生。摘掉它，其余照转，正在转的那个照转。
- 引擎侧 `warm_cancel_path()` 从队列里 `retain` 掉这一条并同步 `pending`，返回是否真摘到；
  `warm_queued()` 给 UI 判断要不要显示菜单项。
- IPC：`{"cmd":"warm-cancel","args":["/path/a.wv"]}` → `true / false`。

**失败重试**

- 失败清单每一行多了「重试」：先把这个文件的旧失败记录摘掉，再重新排进预热队列；
  转成功它就彻底消失，还坏就带着新的 exit 码和 stderr 再记一次。
- 没有 ffmpeg 时不会假装排队，直接提示「先装上再重试」。
- IPC：`{"cmd":"warm-retry","args":["/path/a.wv"]}` → 是否摘掉了旧记录。

**验收**：`scripts/verify_warm_queue.sh` 14 → **21 项**。
新增两组真跑：单条取消（一条在转、三条排队，摘掉中间那条 → 返回 `true`、
取消不存在的返回 `false`、日志有「预热转码取消单条」、最终只转完 3 个且 `track3` 没被转）；
重试（对坏文件点重试 → 又失败 → 清单里重新出现同一个文件，证明重试真的重新排队过）。
全过。`verify_auddb.sh` 仍 35/0。

## v5.46.2：删掉的曲目不再继续预热

删一首歌、或者清空播放列表，以前后台照样把已经排进去的预热跑完——用户明明不要了，
还在烧磁盘和 CPU，转出来的缓存在设置页上看着也莫名其妙。

- 引擎 `warm_forget_paths(&[PathBuf])`：把队列里这些路径摘掉，返回撤掉几条。
  纯逻辑抽成 `forget_from_queue()`，单测直接喂 `VecDeque`（只摘指定的、别的照留、没排过返回 0）。
- 四个删除入口全部接上：歌曲页「删除所选」（多选一起删）、右键「从列表删除」、
  IPC `playlist-remove`、IPC/`audtool` 的 `playlist-clear`（清空就是整队撤，走 `warm_transcode_cancel`）。
- 正在转的那一个照转完——半途杀 ffmpeg 会把缓存写成半截；下次起播发现缓存不完整反而更糟。
- 删掉后底栏/设置页的「排队 N」立刻少掉对应数字；有撤销动作时弹一句 toast。

**验收**：`scripts/verify_warm_queue.sh` 21 → **27 项**。新增两组真跑：
IPC 删第 3 首 → 日志出现「删除曲目：撤掉」、`track3` 没被转、其余三条照转完；
清空列表 → 日志「预热转码已清空队列」、最多只转完正在转的那 1 个、收尾 `pending=0`。全过。
`verify_auddb.sh` 仍 35/0；`cargo test --release`：audacious-rs 30 passed / 1 ignored。

## 没做到的（下一轮）

- **`.ape` / `.wv` 仍是 ffmpeg 兜底，不是原生解码**：没有 ffmpeg 的机器上这两种格式还是打不开；
  要原生解，得把 `ddb-host` 与 C 插件二进制一起接进来。
- **依赖已 vendored**：`ddb-abi`、`ddb-engine` 已放进本仓库 `crates/` 下，`crates/auddb` 依赖 `../ddb-abi`、`../ddb-engine`，clone 后直接可编；`ddb-host`（C 插件 ABI 那套）没有引入，`open_decoder` 由 auddb 自带 20 行实现。
- **真机出声没验**：云主机没声卡，只验到"解码 + 时间轴 + 分轨行为"；Windows 真机这条路是真实
  输出设备（日志没有「音频输出不可用」、没有走静音解码），但有没有声音要靠耳朵确认。
- **CUE 的 `INDEX 00` pre-gap 已按 CD 语义处理**：`INDEX 01` 仍是音轨起点，`INDEX 00` 记成 `CueTrack.pregap`，上一轨的终点取下一轨的 pre-gap 起点（没有再退到 `INDEX 01`）。pre-gap 这段音频本身不单独成轨——它属于下一轨但通常是静音，丢掉即可；残留在上一轨尾部的反而是错的。
- **多 FILE 的 CUE 已支持**（`CueTrack.file` 记每轨所属 `FILE`，图级 `file` 只保留第一个做兼容；同文件内才按下一轨起点收口，跨文件按本文件总时长）。仍有的小限制：跨文件那轨的终点只能取整文件时长，若某文件**尾部还有未写的静音或下一段的脏数据**，会长出一点尾巴；CUE 里所有 `FILE` 必须是 CUE 同目录的相对路径。
