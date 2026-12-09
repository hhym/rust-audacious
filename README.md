# rust-audacious

Audacious 内核的 Rust 重写。二进制名沿用原版命名：`audacious-rs`（播放器）与 `audtool`（命令行控制）。

[Audacious](https://github.com/hhym/audacious) 内核的 Rust 重写：把原来 C/C++ 的
`libaudcore` + GTK 界面 + `audtool` 三件套，用 Rust 重新实现成一个单二进制的
桌面播放器，界面按 Audacious 的 GTK 主窗口布局排列。

![主界面](docs/screenshot-main.png)

## 现在能做什么

- **播放**：MP3 / FLAC / Ogg Vorbis / Opus / WAV / AAC(M4A) / Matroska 等，解码走
  `symphonia`（经 `rodio`），输出走 `cpal`（WASAPI / ALSA / CoreAudio）
- **播放列表**：多列（# / 标题 / 艺人 / 专辑 / 时长 / 格式）、双击播放、右键菜单
  （播放 / 删除 / 上移 / 下移）、拖文件进窗口、添加目录、M3U / PLS 读写
- **播放控制**：上一首 / 播放暂停 / 停止 / 下一首、进度拖动、音量、随机、循环
  （关 / 列表 / 单曲）、播放结束自动下一首
- **标签**：用 `lofty` 读标题、艺人、专辑、时长、容器格式，缺标签时退回文件名
- **十段均衡器**：31.5Hz–16kHz，每段 ±24dB，播放中实时生效（`biquad` peaking 滤波）
- **频谱**：采样旁路 + Goertzel 频段能量，16 段 log 频谱，信息带里跳动
- **九套主题**：护眼绿、橘黄、深青、暗夜金、樱粉、深色、浅色、天空蓝、绚丽紫，工具栏右下角「衣服图标」一点即换，配置随存
- **在线插件（MusicFree / MyGo 标准）**：MusicFree 的 `.js` 直接丢进插件目录；MyGo 的插件目录（`plugin.json` + ES 模块）同样丢进去即可。两种标准都会出现在「插件 → 在线插件」和「在线搜索」里，搜到歌点 ▶ 就能直接播放网络音源（详见 [PLUGINS.md](PLUGINS.md)）
- **主面板六个标签**：首页 / 搜索 / 电台 / 喜欢 / 播单 / 乐库。首页显示当前音源、歌曲与喜欢的数量、快捷入口；
  搜索页直接搜当前音源（结果行有 ▶ / ＋ / ☆）；喜欢页收藏本地和在线歌曲（右键歌曲或搜索结果里的 ☆ 都能加入，
  存在 `<config>/audacious-rs/liked.json`）；播放列表页列出保存过的 M3U，点「载入」或「播放」恢复
- **电台**：侧栏「电台」按 radio-browser 公开目录列中文热门台（也能按台名搜），点「收听」直接边下边放直播流，
  顶部工具栏与底部播放条显示「● 直播中」，没有假进度条也不支持拖动
- **本地音乐源**：音源列表第一位固定是「本地音乐」，把播放列表与「喜欢」里的本地文件聚成一个源，可搜、可按歌手/文件夹浏览，取流直接用文件本身
- **音源切换**：标签栏右侧显示当前插件名（如 `iTunes (MyGo) · MyGo`），下拉即可切换插件接口
- **audtool 控制**：本地 TCP 控制协议，25 条命令，脚本可驱动播放器
- **无设备兜底**：机器没有声卡时自动进入静音解码模式，进度、频谱、切歌照常

界面：菜单栏 / 工具栏 / 播放列表 / Now Playing 信息带 / 状态栏。三套配色一键切换，
强调色可自定义，支持迷你模式（窗口缩成 420×140 的深色圆角卡片，圆形封面 + 喜欢 / 上一首 / 播放 / 下一首 / 待播 / 关闭）。

| 橘黄（默认） | 浅色 | 深色 |
|---|---|---|
| ![橘黄](docs/screenshot-main.png) | ![浅色](docs/screenshot-light.png) | ![深色](docs/screenshot-dark.png) |

工具栏最右侧是主题按钮，图标是一件 T 恤（「换一件衣服」），点开是三选一的小菜单：

![主题菜单](docs/screenshot-theme-menu.png)

主面板：标签栏右侧就是音源选择器。

| 首页 | 搜索 |
|---|---|
| ![首页](docs/screenshot-home.png) | ![搜索](docs/screenshot-search-tab.png) |

| 喜欢 |
|---|
| ![喜欢](docs/screenshot-liked.png) |

| 均衡器 | 迷你模式 |
|---|---|
| ![均衡器](docs/screenshot-eq.png) | ![迷你](docs/screenshot-mini.png) |

MyGo 标准插件（示例 iTunes）在「在线搜索」里出结果并直接播放：

![MyGo 插件](docs/screenshot-mygo.png)

## 和原版的结构对应

原版是 Meson + C/C++ 的多进程/多 so 架构；Rust 版保持同样的职责切分，
但把它们放进一个 cargo workspace，插件用 trait 而不是 `.so` 动态加载。

| 原版（C/C++） | Rust 版 | 说明 |
|---|---|---|
| `src/libaudcore/playlist.c` | `crates/audcore/src/playlist.rs` | 列表模型、选中/播放索引、随机与循环推进 |
| `src/libaudcore/audconfig.c` | `crates/audcore/src/config.rs` | JSON 配置持久化、时间格式化 |
| `src/libaudtag/*` | `crates/audcore/src/tags.rs` | `lofty` 读标签，扩展名兜底 |
| `src/libaudcore/plugin*.c` | `crates/audcore/src/plugin.rs` | 插件 trait、插件元信息、M3U/PLS 实现 |
| `src/libaudcore/playback.c` + output 插件 | `crates/audacious/src/engine.rs` | 引擎线程、命令/状态快照、rodio 输出、静音兜底 |
| equalizer 插件 | `crates/audacious/src/effects.rs` | 十段 biquad，参数热更新 |
| visualization 插件 | `crates/audcore/src/spectrum.rs` | 环形采样缓冲 + Goertzel |
| `src/audacious/`（GTK UI） | `crates/audacious/src/app.rs` | egui 复刻五段式布局 |
| `src/audtool/` | `crates/audtool/src/main.rs` + `ipc_server.rs` | clap 子命令 ↔ 行分隔 JSON 协议 |
| `plugins/*`（C 插件） | `crates/audplugins` | MusicFree 标准 JS 插件宿主（boa_engine + 自写 polyfill） |

### 有意没做（或换了实现方式）

- **Winamp 2 皮肤**：原版的 `skins` 插件没重写，改用主题配色 + 强调色
- **动态 so 插件**：解码/输出这类内核插件仍是编译期注册的 trait；需要运行期热插拔的是「在线音源」这一类，走 MusicFree 标准的 JS 插件
- **MPRIS / DBus**：暂时没接，控制通道换成本地 TCP（`control.port`）
- **专辑封面**：还没从标签里抽图，信息带用首字母色块占位
- **ReplayGain、gapless、可视化插件框架**：在路线图里

## 构建与运行

需要 Rust 1.80+（本项目在 1.100 上验证）。Linux 上还需要 `libasound2-dev`、`pkg-config`
和 X11/GL 开发头文件（Debian/Ubuntu：`libasound2-dev pkg-config libx11-dev libgl1-mesa-dev libxkbcommon-dev`）。

```bash
cargo build --release
./target/release/audacious-rs              # 打开界面
./target/release/audacious-rs song.mp3 dir # 启动时把文件/目录入列
./target/release/audacious-rs --headless   # 只跑引擎 + 控制服务，无界面
```

Windows 用 MSVC 工具链即可（`cargo build --release`，无额外系统依赖）；
macOS 需要 Xcode command line tools。

### audtool

```bash
cargo build --release
./target/release/audtool                    # 状态摘要
./target/release/audtool playback-status    # playing / paused / stopped / error
./target/release/audtool current-info       # JSON：title/artist/album/length/position/index
./target/release/audtool playlist-add ~/Music
./target/release/audtool playlist-play 3
./target/release/audtool volume 60
./target/release/audtool eq-gain 5 6        # 第 5 段 +6dB
./target/release/audtool playlist-save ~/list.m3u
./target/release/audtool quit
```

完整子命令：`playback-status current-song current-info playlist-count playlist-song
playlist-play playlist-save playlist-load playlist-add playlist-clear playlist-shuffle
playlist-repeat play-pause play pause stop next previous seek seek-relative get-volume
volume eq-enable eq-gain version quit`。

控制端口写入 `<config>/audacious-rs/control.port`（默认尝试 6600）。

### 快捷键

- `空格` 播放 / 暂停
- `←` `→` 上一首 / 下一首

## 配置文件

```
<config>/audacious-rs/config.json      # 音量、循环、随机、EQ、主题、迷你模式、上次目录
<config>/audacious-rs/control.port     # audtool 连接用的端口
<config>/audacious-rs/playlists/*.m3u  # 「保存列表」默认落点
<config>/audacious-rs/plugins/*.js     # MusicFree 标准在线插件
<config>/audacious-rs/plugins/<dir>/   # MyGo 标准插件（含 plugin.json）
<config>/audacious-rs/plugin-cache.json # 插件扫描结果缓存（删掉即强制重扫）
<config>/audacious-rs/mygo-data/<id>/  # MyGo 插件的 dataDir
<config>/audacious-rs/plugin-storage.json  # 插件用到的持久化键值
<cache>/audacious-rs/streams/          # 在线音源下载缓存
```

## 测试

```bash
cargo test
```

覆盖：列表推进/删除索引修正、M3U 往返、Goertzel 频段定位、EQ 增益与旁通、
静音解码器的实时推进、MusicFree 插件加载/cheerio 搜索/取播放地址与歌词、
MyGo 插件的 ES 模块改写/搜索/取地址/歌词/设置项。共 32 个用例。

## 版本

版本号统一在 `Cargo.toml` 的 `workspace.package.version` 维护，按习惯从 **5.0** 起标，当前 **5.43.2**：

- 5.0.0 首个可运行版本
- 5.0.1 修掉 Windows 发布版弹出控制台窗口的问题，日志改写到 `%APPDATA%\audacious-rs\app.log`
- 5.1.0 三套主题（橘黄 / 浅色 / 深色）与工具栏换肤按钮，默认橘黄
- 5.43.2 修本地音乐名字乱码：国内老 MP3 的 ID3v1 标签是按 GBK 写进去的，而 ID3v1 规范里这字段是 ISO-8859-1，lofty 照规范解出来就是「¶­ÎÄ»ª」这种。现在读标签后过一道还原——先试 UTF-8，再试 GBK，只有确实解出中文才替换，法语 `Café` 这类真 Latin-1 文本原样保留；同时收尾去掉 ID3v1 补位的空格和 NUL。已经存在 `queue.json` / `liked.json` 里的乱码标题也会在读取时自动修一遍，不用重新把本地库加进来
- 5.43.1 插件宿主补上 `atob` / `btoa`：装进整库（136 个 MyGo 目录 + 29 个 MusicFree `.js`）后体检发现 17 个插件用 `atob` 解接口密文，之前直接抛 `atob is not defined`（米粒音乐这类整条搜索挂掉），现在按浏览器语义实现——`atob` 忽略空白、兼容 base64url 的 `-` `_`、非法字符抛 `RangeError`，`btoa` 只接受 0-255 字符、不足 4 位自动补 `=`
- 5.43.0 本地音乐变成一个「源」并钉在第一位：侧栏音源列表最前面固定是**本地音乐**，内容是播放列表里的本地文件 + 「喜欢」里的本地文件（按路径去重），于是搜索框、首页、批量加入、喜欢、歌词这些流程和在线源完全一致——搜「艺人 / 歌名 / 专辑 / 路径」任意关键词都能过滤，首页给出「本地歌手」「按文件夹」「本地歌曲」三段，点歌手或文件夹能翻进去；取流不再走「解析 → 下载缓存」，本地条目直接按文件入列（不重复下载、不占缓存），歌词仍走同名 `.lrc` / 内嵌标签。插件页里它是单独一行「内置 · 固定第一位」，跟着显示收了多少首，带「刷新」按钮，没有卸载/停用/检测（它不是真插件）。扫插件返回后选择会落回本地音乐，不会被顶到某个在线插件上
- 5.42.0 插件宿主补齐三个缺口：`URLSearchParams` 支持 `[[k, v], ...]` 数组初始化（网易云这类用数组传参的插件之前会被拼成 `0=s%2C...`，直接 400）、补上 `TextEncoder` / `TextDecoder`（酷狗等插件解 CBC 响应要用）、补上 `escape` / `unescape`；单次插件调用预算从 8 秒放宽到 20 秒，大插件冷启动不再被误判超时
- 5.41.2 重连失败不再把电台打断：服务端歇十几秒很正常，现在重连失败只更新提示「电台断流，正在重连…」，播放状态保持「播放中」，按 12 / 24 / 48 / 60 秒继续试，服务端一回来就自动接着放（实测断开后自动恢复）；单包卡顿日志阈值从 800ms 放宽到 5 秒，慢速流不再每秒刷一行
- 5.41.1 电台断流自动重连：直播流卡住（CDN 挂住不发数据、连接被掐）时位置会停住不动，现在引擎盯住播放位置，12 秒没前进就自动重开同一台，连不上就按 12/24/48/60 秒退避，恢复后自动回到 12 秒；播放条下面会先显示「电台断流，正在重连…」。顺带给拉流线程补了日志：读包失败、解码中断、取包卡顿都会留一行，便于排查具体是服务端挂了还是本地网络断了
- 5.41.0 电台（直播流）：侧栏新增「电台」入口，目录走 radio-browser 公开接口（留空看中文热门台、输入台名搜台），列表带国家 / 标签 / 码率；点「收听」即播，条目以「电台流」入队、没有时长也不参与续播。播放改成边下边放：后台线程拉流 + symphonia 解码，PCM 通过通道喂给 rodio，不会像在线曲目那样整首下到缓存（直播流永远下不完）；seek 对直播流直接忽略，顶部工具栏与底部播放条改成「● 直播中 / ● 直播」静态条，不再摆一根永远 0:00 的假进度。CDN 挑到挂点会 503 或连上不发数据，所以每次开流都带 12 秒看门狗并重试 3 次，目录请求失败也会换节点整轮重来
- 5.40.0 托盘图标（Windows）：右下角常驻图标，右键菜单可显示主窗口、播放/暂停、上一首、下一首、最小化到任务栏、退出；托盘线程自己泵 Win32 消息，菜单点击直接翻译成引擎命令，界面不动也能控制
- 5.39.0 弹窗不再被小窗口切掉：设置/均衡器/插件/在线搜索等所有弹窗的默认高度和最大高度都跟着窗口实际高度走（窗口高 520 时设置窗收到 400，插件窗从 720 收到 400），bottom 按钮永远够得着；「插件检测结论几天后算旧」可以在设置页改，默认 7 天，超过后行内变灰提示复检
- 5.38.0 键盘媒体键能用：Linux 走 MPRIS（桌面顶栏媒体面板、耳机上的播放键都认它，能读到曲名/歌手/时长与进度，也能反向控制播放暂停、上下曲、跳转、音量），Windows 直接抢注播放/暂停、停止、上一首、下一首四个媒体键；被别的播放器占用时只记日志不弹窗
- 5.37.0 续播上次的进度：退出时连同「播到第几秒」一起记进 `queue.json`，下次启动恢复队列后，只要开播的是同一首就自动跳到那个位置（按播放、双击、空格都算）；已经播到结尾 3 秒内或停在开头 3 秒内则不续，直接从头放。实测：停在第 2131 秒退出 → 重开点播放，日志「续播：第 1 首从 2131s 继续」，从该位置接着放
- 5.36.0 搜索结果能翻页、三个列表都能批量加：搜索页底部加「加载更多」，同一个关键词按页往后翻（MyGo 一页 20 条，原来永远只有第一页），追加时按 id/标题去重，翻到空页才显示「已经到底了」；搜索页和喜欢页补上勾选列 + 全选 / 批量加入播放列表，喜欢页还多一个「删除所选」，本地歌直接入列、在线歌逐条解析，跨插件也能混着加（队列里每条记着自己的插件）；批量过程中单条取地址失败不再中断整批，跳过并在末尾报「成功 N 首，M 首被跳过」，进度条也不会停在 n-1/n
- 5.35.0 关掉再开还在：播放队列写进 `queue.json`（连在线曲目的插件出处一起），下次启动原样接上，光标停在上次那首，点播放从它继续——重启后再播在线歌照样能换到新地址；窗口尺寸也记住了，迷你模式退出回到你调好的大小，不再跳回 1180×720；设置里可以关掉「启动时恢复上次的播放队列」。顺带修中文列宽估算：原来按西文字宽估，窗口拉宽后专辑列文字会压到时长列上，现在中文按全角、西文按半角分开算
- 5.34.0 在线歌曲记住出处：条目里除地址外还存「哪个插件 + 原始条目」，播放前先回插件换一个新地址——B 站这类音源的 CDN 地址带 `deadline`，几小时就过期，旧版第二天点同一行只能 403；重解析放在引擎的播放入口，自动切下一首同样生效，换不到就沿用旧地址并在日志留一行警告。顺带：切换音源时清掉还没解析完的批量队列（原来会用新插件去解析旧插件的条目）、封面纹理超过 160 张淘汰旧图（原来只插不删持续吃显存）、解析遇到播放列表锁忙不再整段跳过（歌词和后续队列会跟着停）
- 5.33.9 播单每行与专辑视图加「播放全部」：侧栏「我的歌单」每行 hover 出 ▶ 全部，专辑分组头同样一键入队并播放
- 5.33.8 首页列表支持勾选 / 全选 + 批量添加到播放列表（逐条解析，失败中断并提示进度）
- 5.33.7 设置页「解码插件」支持安装 / 卸载 FFmpeg（后台下载带进度，卸载删随包文件）
- 5.33.6 插件可调 ffmpeg（HE-AAC 等转码兜底）+ 支持 `file://` 本地媒体路径
- 5.32.4 错误改成弹窗：播放地址解析失败、保存失败、载入失败、解析线程中断统一走一个居中弹窗（标题 + 可滚动可选中正文 + 复制 / 关闭，Esc 也能关），不再把长 JS 栈塞进顶部一行小字
- 5.32.3 侧边栏改名与精简：「待播清单」→「播单」、「歌曲」→「乐库」（页标题同步），去掉「歌词」入口（底部播放条的「词」按钮仍可进歌词页）；乐库用文件夹图标（Tabler 无 24px folder PNG，按同网格手绘）
- 5.32.2 侧边栏加图标：首页/搜索/喜欢/待播清单/歌曲/歌词 六项统一成「图标 + 文字 + 右侧计数」，图标 17×17、选中态跟强调色、未选中用弱色，计数仍右对齐（看齐设计稿那版侧栏）
- 5.32.1 exe 加图标与版本信息：`build.rs` 调 `windres` 把 `assets/app.ico`（16–256 七种尺寸，圆角透明底）和 VERSIONINFO（产品名、版本、hhym）写进 PE 资源；运行时窗口图标也换成同一张图
- 5.32.0 插件可停用：行尾加「停用 / 启用」，停用后名字变灰、不参与「全部检测」（跳过时不占检测名额），旧结论与「换源」链接一并隐藏，免得永远失败的插件一直占用结果列表；状态存 `config.json` 的 `disabled_plugins`（按路径记），重启仍在
- 5.31.1 检测加 12 秒超时兜底：插件内部请求卡死时线程不返回，旧版会让「检测中 N」永远转圈、每帧空转重绘，且该插件再也测不了；现在超时即判失败并恢复正常
- 5.31.0 检测体验三件事：①插件页顶部加「全部检测」，一键排队测完所有插件（标题栏显示「检测中 N」，测完自动落盘）；②失败插件行内给「换源」链接，按插件名 + 标准（MyGo / MusicFree）去 GitHub 搜同标准仓库；③结论超过 7 天自动变灰显示「可用（旧）」，hover 提示「建议复检」；行内只留「可用 / 失败」两个字，条数、耗时、完整错误全收进 tooltip，避免把右侧按钮挤掉
- 5.30.0 检测结论落盘：结果写进 `plugin-checks.json`（和扫描缓存 `plugin-cache.json` 分开，删缓存不会丢结论），重启后行内标签仍在，并附带「刚刚 / N 分钟前 / N 小时前 / N 天前」的时间提示；插件被删掉后记录自动不再显示，重装同名插件可直接看到旧结论（记得按时间判断是否过期）
- 5.29.0 插件检测两处改进：①宿主默认方法预算 3 秒 → 8 秒（GD音乐台这类慢但能用的源不再被误杀，扫码登录的 30 秒预算不变）；②检测结论直接挂在插件行内——通过显示绿色「✓ N 条 · Xms」，失败显示红色「✗ 第一行错误」，hover 看全文，不用再抢 4 秒 toast；支持一次点多个插件并行检测，各自 spinner 互不打断，重新扫描时清空旧结论
- 5.28.0 插件列表每行加「检测」按钮（在「删除」左侧）：点一下后台线程用关键词 `test` 跑一次 `search_tracks`，先转 spinner，完成后 toast 出结果——通过显示返回条数与耗时，失败给 `friendly_error` 的第一行（如「接口返回 403」）；检测期间界面持续重绘，不卡主线程
- 5.27.0 两件事合并：①插件排错可读化——`friendly_error` 新增「残留 export」专条（带行号 + 建议），`ResponseBody.arrayBuffer()` 拿不到二进制时直接抛可读原因（HTTP 状态 / 需要 Cookie / 网络权限），插件错误行可 hover 看全文；②滚动条样式收进 `scroll_style()`——非浮动滚动条的轨道原来用近黑的 `extreme_bg_color` 铺满，浅色主题下一根黑棒，现在轨道用面板色、手柄走文字色，插件/设置/均衡器三窗共用一份
- 5.26.0 插件页每行加「删除」按钮（右对齐）：点击先弹确认框，显示插件名与真实路径；确认后删掉插件目录或 .js 文件并重新扫描，可选「同时清除登录数据」勾选框（清掉 `plugin-storage.json` 里该插件的键和 `mygo-data/<id>`）
- 5.25.0 设置窗口、均衡器窗口统一成「可拉伸 + 内容溢出时滚动」：两窗都套 `ScrollArea`（滚动条样式同插件窗口：常驻、9px、手柄最短长度），`resizable(true)`，设置默认 400×520（最高 760）、均衡器 560×320（最高 700）；内容不多时不出滚动条，缩窗或以后加主题/加设置项才出现
- 5.24.0 插件加载与扫码登录的健壮性：ES 模块改写补齐再导出 `export { x } from`、`export * from`、`export * as ns from`、`export default class`、`export function*`、解构导出 `export const { a: b }`；`fetch` 支持 `data:` URI（二维码常以 data URI 内嵌，之前会当网络地址失败、拿到空 buffer 报「unknown JPEG marker 0」）；登录窗口的错误只显示第一行并给提示，完整堆栈收进 tooltip，不再把整段 `at parse (unknown...)` 糊在脸上
- 5.23.0 插件窗口加滚动条：整窗套 `ScrollArea`（在线插件几十个也能滚到底），滚动条 `floating=false` 常驻、宽 9px、手柄最小高度加大，浅色主题下不会淡出看不见；窗口默认 560×720、可拉伸、最高 820
- 5.22.0 按 `docs/ICON_MAP.md` 接入 Tabler Icons（MIT）：菜单栏 8 个、工具栏 4 个、播放条 5 个、迷你窗 6 个图标全部换成 Tabler 的 SVG 光栅图（白像素 + alpha，绘制时按主题 tint 上色），图标纹理按名字缓存；`assets/tabler/` 附带 LICENSE；Tabler 24 网格留白较大，绘制时统一放大 1.12 倍、圆底里的播放/暂停再内缩 20%，否则视觉偏小
- 5.21.0 工具栏也换成手绘图标：菜单栏那一排「添加文件 / 添加目录 / 保存列表 / 均衡器 / 插件 / 设置 / 迷你 / 关于」全部改成 30px 图标按钮（悬停变亮加底色 + tooltip），工具栏上的上一首/播放/停止/下一首改用同一套 painter 图标（播放键是强调色圆底）；不再有 `◀◀`/`■` 字符
- 5.20.0 播放条按钮照迷你卡片那套重画：♥ 喜欢（实心心形，点一下直接加入/取消喜欢）、上一首（竖条+左三角）、强调色圆底播放键（播放中变双竖条）、下一首、停止、待播清单（三横线带箭头）；图标全部 painter 手绘、圆形按下区 30–40px，不再依赖 `◀◀`/`❚❚` 这类字体符号
- 5.19.0 暗夜金的强调色从香槟金 `#d4a858` 换成更亮的纯金 `#e8c05a`：播放键、进度条、选中行、导航高亮都跟着变亮，夜里看更接近「黑金」质感
- 5.18.0 再添两套主题并把菜单按你定的次序排：暗夜金（近黑底 #141311 + 香槟金强调 #d4a858）、樱粉（淡樱粉纸底 #fdf0f4 + 玫粉强调 #ce527a）；主题列表顺序改为 护眼绿 → 橘黄 → 深青 → 暗夜金 → 樱粉 → 深色 → 浅色 → 天空蓝 → 绚丽紫；暗夜金算深色系
- 5.17.0 强调色可跟着封面自动取：打开「跟随封面取色」后，每换一首歌就从内嵌封面里挑主色——4bit 量化分桶统计、跳过灰白黑像素、挑最鲜艳那桶的平均色，再把饱和度拉到 0.58 以上、深色主题提亮到 205、浅色主题压到 185，保证强调色不会糊成粉彩或看不清；专辑/曲线缓存，同一张专辑只算一次；主题菜单和设置「强调色」旁都能开关，关掉立刻回到手选颜色
- 5.16.0 主题从 4 套扩到 7 套：新增护眼绿（豆沙绿纸底 #c7edcc，长时间看歌词不刺眼）、天空蓝（浅蓝底 #e2f0fd + 天蓝强调 #1c74cd）、绚丽紫（深紫底 #1a1226 + 亮紫强调 #b26cff）；主题菜单和设置里的「外观」都跟着多出三项（设置里改成自动换行，窄窗口不再挤出去），深色系判定把绚丽紫算进去
- 5.15.0 迷你播放器按设计稿重做：整窗换成深色圆角卡片（#181a1e、圆角 18、细边），左边圆形封面压出卡片边缘（按圆心把四角 alpha 抠掉，边缘一像素抗锯齿），中间一排 ♥ / 上一首 / 青绿圆播放键 / 下一首 / 待播清单，右上 × 回主界面，底边一条 2px 细进度；图标全部用 painter 手绘，不依赖字体符号；心形按钮直接读写 liked.json（点了变红、再点取消），待播按钮回到主界面播放列表页；窗口从 660×150 收到 420×140
- 5.14.1 修「signin 没有返回结果」：插件调用改成带等待预算——普通方法 8 秒、`signIn` 30 秒，插件等扫码期间不会半路被判失败；超预算时 `signIn` 以「二维码已显示、等手机确认」的形式返回，登录窗口显示外层信息而不是红字错误；`home` 这类稍慢的网络方法也不会几毫秒就超时
- 5.14.0 宿主 `fetch` 响应补齐 `arrayBuffer()` / `bytes()` / `blob()`：原生层同时返回文本和 base64 原始字节，JS 侧用纯 JS 解 base64 成 `Uint8Array`，QQ Music 插件扫码登录里那句「这版宿主不支持 arrayBuffer」不再出现；新增一个本地 TCP 服务器的回归测试，验证三字节二进制（0x00 0x01 0xFF）能原样取回
- 5.13.1 修侧栏「切换」点了没反应：音源选择弹层原来画在 236px 宽的侧栏面板里会被裁掉，且「点外面收起」会和打开它的同一次点击打架、同帧关掉；现在两处（侧栏 / 顶部「音」）都把弹层画到面板外面，并把打开那一帧的外点判断跳过
- 5.13.0 新增「深青主题」：墨青底（#0d1b1d）+ 青绿强调（#2dbdb0），字色冷白、次要文字偏青灰，表格选中行/进度条/播放按钮全部跟随青绿；主题列表从 3 套变 4 套（橘黄 / 浅色 / 深色 / 深青），右上角主题菜单的小色块加了强调色圆点与选中描边
- 5.12.3 本地曲目也有歌词了：`audcore::tags::read_lyric()` 先找同目录同名 `.lrc`，找不到再读内嵌歌词标签（ID3 USLT / FLAC LYRICS），歌词页对本地曲目同样走 LRC 解析、滚动定位与卡拉OK 逐字扫色，没有词时给出「放一个同名 .lrc」的提示；插件选择弹层的标题改成「插件 当前音源 · 第 x/y 页」，顺带修掉同一次点击把弹层立刻关掉的老问题
- 5.12.2 界面按设计稿继续维护（二）：顶部搜索条右侧补了「音 / ≡ / 随」三个小方按钮——「音」贴着按钮弹出音源选择层（每页 16 个那套，点外面收起）、「≡」跳待播清单、「随」切换随机播放并写回配置；新增 `audcore::tags::read_art()` 读内嵌封面（ID3 APIC / FLAC PICTURE），侧栏播放封面、底部播放条封面、按专辑每行的小封面都改用真实缩略图（40px 解码缓存，读不到才退回字母块），按专辑行高 30px、封面 22px
- 5.12.1 界面按设计稿维护：歌词页把「卡拉OK / 整段滚动」做成右上角模式胶囊（选中实心、未选中描边），副标题改为「跟着唱，可切卡拉OK / 整段滚动」，对齐方式收成一行小字；侧栏顶部改成「圆形音源 logo + 当前音源 + 共 N 个音源 + 切换」，下面是 52px 播放封面 + 「＋」添加文件双格；播放条右侧新增「词 / ≡」两个方按钮（一键跳歌词页 / 待播清单），待播清单显示已保存歌单数；按专辑条目加了圆角小封面块
- 5.12.0 宿主补齐 MyGo 登录与子进程协议：`host.signInPrompt()` 把插件推来的二维码显示成扫码窗（QQ Music 0.3.0 可直接扫码登录），`host.spawn()` 按 `permissions.process` 白名单拉起插件自带 helper（`write/readLine/kill/closeStdin/wait` 全套）；顺带补 `URLSearchParams.sort()` 与 `Headers.getSetCookie()`，修掉汽水音乐 1.0.12 登录即报「not a callable function」；扫描线程栈加大到 16MB，QQ Music 0.3.0 的混淆 dist 不再把宿主扫崩（45 用例）
- 5.11.1 修复 MyGo 模块改写：跨多行的 `export { a,\n b as c };` 现在能正确拆开（汽水音乐 1.0.12、QQ Music 0.3.0 之前因残留 `export` 报语法错）；新增 `examples/try_plugins` 插件体检工具
- 5.11.0 插件窗口重写安装区：网址 / zip / 文件夹 / 拖拽四种装法统一走 `audplugins::install`，装完自动重扫并提示装到了哪个目录
- 5.10.0 歌词页三种对齐（居左/居中/居右）+ 两种模式（滚动歌词 / 卡拉OK）；卡拉OK 按行时长做扫色高亮，上一行/下一行淡显；选择写进 config.json（老配置缺字段自动补默认值）
- 5.9.3 首页「插件主页」那行在「刷新」后面加了「扫码登录」：当前 MyGo 插件实现 loginQr / loginPoll 时才出现，点了直接弹二维码窗口
- 5.9.2 插件选择器每页 16 个（两列八行），底部加「« 第一页」直接回首页；首页「当前在线音源」卡片的方法标签也改成中文
- 5.9.1 插件设置项中文化：MyGo 插件声明的 label / help 走中文对照表（LRCLLib、LX 自定义源、目录浏览、下载音质等），没收录的原样显示；方法标签也改成「搜索 / 取流 / 歌词」；值为 null/undefined 的输入框显示为空并提示「未设置」
- 5.9.0 换应用图标：橙色圆角「a」接入窗口图标、侧栏 Logo、未播放时的占位封面，并附 `dist/icon.png` / `dist/icon.ico`
- 5.8.0 三件补齐新布局：歌词页按时间轴滚动高亮（走插件 `getLyric` / `lyrics`，LRC 解析 + 自动滚动）、侧栏「按专辑」可点进专辑视图（列出这张专辑的曲目、点行即播）、底部播放条压成一条细条（封面+信息+上一首/播放/下一首/停止+音量+频谱，下方通栏自绘进度条）
- 5.7.0 主界面改成「左侧栏 + 顶部搜索条 + 内容区」：侧栏放应用名/当前音源/六个导航（首页·搜索·喜欢·待播清单·歌曲·歌词）/我的歌单/按专辑；搜索框常驻顶部，回车即搜；内容区统一「页头标题 + 说明 + 计数」；新增歌词页（先展示正在播放的曲目）
- 5.6.2 插件选择改成翻页弹层（每页 8 个、上一页/下一页、点外部收起），插件多了不用再滚一长条；主面板与搜索页共用同一份页码
- 5.6.1 插件返回的 `headers`（Referer / User-Agent / Cookie）随取流请求一起发，修 B 站等需要防盗链的插件「解析成功但播放出错」；在线音源缓存按 url + headers 取指纹，`.m4s` 按 m4a 缓存
- 5.6.0 主面板四个页面打通两套插件：搜索（统一结果表）、首页（MyGo `home` / MusicFree `getTopLists`）、喜欢（两套插件的条目都能回放，页面底部同样显示插件主页）、歌曲页新增「全选 / 取消选择 / 删除所选」批量操作（Ctrl 多选、Shift 连选）
- 5.5.0 MyGo 插件支持扫码登录：导出 `loginQr` / `loginPoll` 的插件会多出「扫码登录」按钮，宿主渲染二维码（PNG/JPEG，支持 data URL 与 http 图片地址）、每 2 秒轮询状态，登录态由插件自己用 `host.storage` 保存
- 5.4.1 两种插件宿主都补上 `AbortController` / `AbortSignal`（`aborted` / `reason` / `addEventListener` / `AbortSignal.abort()` / `AbortSignal.timeout()`，`fetch` 与 `axios` 支持 `signal`），修掉 Bilibili 等插件取播放地址时报 `AbortController is not defined`
- 5.4.0 主面板加五个标签（首页 / 搜索 / 歌曲 / 喜欢 / 播放列表）和音源切换器；喜欢列表跨会话保存，播放列表页可直接载入/播放已保存的 M3U
- 5.3.1 「重新扫描」改为后台扫描：不再执行插件代码、只做语法检查和静态取元信息，结果按「路径+修改时间+大小」缓存到 `plugin-cache.json`，76 个插件首次 3.5 秒、再次 24 毫秒；扫描失败/超时不再拖死窗口，语法错误改为中文提示并显示插件名
- 5.3.0 在线插件支持 MyGo 标准（目录 + `plugin.json` + ES 模块，`search`/`stream`/`lyrics`、`host`/`fetch`/设置项），两种标准在界面里统一展示；新增示例插件 `examples/mygo-plugins/itunes`
- 5.2.1 插件垫片补齐 `CryptoJS.AES`（CBC/ECB + PKCS7）与完整 `big-integer`（含 `modPow`），修掉真实网易插件 `cannot convert null to object at AES` 报错；`require` 模块补 `default` 自引用，兼容 TS 产物 `axios_1.default(...)` 调用
- 5.2.0 MusicFree 标准插件系统（在线搜索 / 取播放地址 / 歌词），在线音源直接播放；解码器换成自带 symphonia 源，修掉 M4A `SeekError` 崩溃

## 许可证

BSD-2-Clause，与原项目一致。UI 布局参考 Audacious 的 GTK 界面，
原项目版权归 Audacious 作者所有，本项目是对其内核思路的独立 Rust 实现。

## 路线图

1. 专辑封面（从标签抽图）+ 歌词面板
2. MPRIS / DBus 接口，Linux 桌面媒体键
3. 可视化插件（VU 表、波形）
4. ReplayGain 与无缝衔接播放
5. 插件设置页（`userVariables` 表单）与榜单 / 专辑 / 歌单类方法
