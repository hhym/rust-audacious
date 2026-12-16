//! 本地控制服务：给 `audtool` 用的 IPC 服务端。
//!
//! 监听 127.0.0.1 随机端口，端口号写入 `control.port`，
//! 与 Audacious 里 audtool ↔ GUI 的关系一致。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};

use audcore::ipc::{Response, Request, port_file, DEFAULT_PORT};
use audcore::plugin;
use serde_json::json;

use crate::engine::{Cmd, Shared};

/// 启动控制服务，返回实际监听端口。
pub fn serve(shared: Shared) -> anyhow::Result<u16> {
    let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)) {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))?,
    };
    let port = listener.local_addr()?.port();

    let path = port_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&path, port.to_string())?;
    log::info!("控制端口 {port}（audtool 可连接）");

    let shared_for_thread = shared.clone();
    std::thread::Builder::new()
        .name("audacious-ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = shared_for_thread.clone();
                std::thread::spawn(move || {
                    if let Err(err) = handle_client(stream, shared) {
                        log::debug!("控制连接结束: {err}");
                    }
                });
            }
        })?;

    Ok(port)
}

fn handle_client(mut stream: TcpStream, shared: Shared) -> anyhow::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        return Ok(());
    }
    let response = match serde_json::from_str::<Request>(line.trim()) {
        Ok(req) => dispatch(&req, &shared),
        Err(err) => Response::err(format!("请求格式错误: {err}")),
    };
    stream.write_all(serde_json::to_string(&response)?.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

/// 处理一条命令。
pub fn dispatch(req: &Request, shared: &Shared) -> Response {
    let state = shared.state();
    let mut pl = match shared.playlist.lock() {
        Ok(p) => p,
        Err(_) => return Response::err("播放列表被占用"),
    };

    let cmd = req.cmd.to_lowercase();
    match cmd.as_str() {
        "ping" | "version" => Response::ok(json!(audcore::VERSION)),
        "status" | "playback-status" => Response::ok(json!(state.status.as_str())),
        "current-song" => Response::ok(json!(if state.title.is_empty() {
            String::new()
        } else {
            state.title.clone()
        })),
        "current-info" => Response::ok(json!({
            "title": state.title,
            "artist": state.artist,
            "album": state.album,
            "format": state.format,
            "length": state.length,
            "position": state.position,
            "index": state.current,
            "status": state.status.as_str(),
        })),
        "play-pause" | "toggle" => {
            shared.send(Cmd::Toggle);
            Response::empty()
        }
        "play" => {
            if let Some(i) = req.arg_u64(0) {
                shared.send(Cmd::PlayIndex(i as usize));
                Response::empty()
            } else {
                shared.send(Cmd::Play);
                Response::empty()
            }
        }
        "pause" => {
            shared.send(Cmd::Pause);
            Response::empty()
        }
        "stop" => {
            shared.send(Cmd::Stop);
            Response::empty()
        }
        "next" => {
            shared.send(Cmd::Next);
            Response::empty()
        }
        "prev" | "previous" => {
            shared.send(Cmd::Prev);
            Response::empty()
        }
        "seek" => match req.arg_f64(0) {
            Some(pos) => {
                shared.send(Cmd::Seek(pos));
                Response::empty()
            }
            None => Response::err("seek 需要一个秒数参数"),
        },
        "seek-relative" => match req.arg_f64(0) {
            Some(delta) => {
                shared.send(Cmd::SeekRelative(delta));
                Response::empty()
            }
            None => Response::err("seek-relative 需要一个秒数参数"),
        },
        "volume" => match req.arg_f64(0) {
            Some(percent) => {
                let volume = (percent / 100.0).clamp(0.0, 1.0) as f32;
                shared.send(Cmd::SetVolume(volume));
                if let Ok(mut cfg) = shared.config.lock() {
                    cfg.volume = volume;
                    let _ = cfg.save();
                }
                Response::ok(json!(percent))
            }
            None => Response::ok(json!((state.volume * 100.0).round())),
        },
        "get-volume" => Response::ok(json!((state.volume * 100.0).round())),
        "playlist-count" => Response::ok(json!(pl.len())),
        "playlist-total-length" => Response::ok(json!(pl.total_duration())),
        "playlist-song" => match req.arg_u64(0) {
            Some(one_based) => {
                let idx = one_based.saturating_sub(1) as usize;
                match pl.get(idx) {
                    Some(e) => Response::ok(json!({
                        "index": one_based,
                        "title": e.display_title(),
                        "artist": e.display_artist(),
                        "album": e.display_album(),
                        "length": e.length,
                        "format": e.format,
                        "path": e.path,
                    })),
                    None => Response::err("没有这一行"),
                }
            }
            None => Response::err("playlist-song 需要行号（从 1 开始）"),
        },
        "playlist-play" => match req.arg_u64(0) {
            Some(one_based) => {
                shared.send(Cmd::PlayIndex(one_based.saturating_sub(1) as usize));
                Response::empty()
            }
            None => Response::err("playlist-play 需要行号（从 1 开始）"),
        },
        "playlist-next" => {
            shared.send(Cmd::Next);
            Response::empty()
        }
        "settings" | "open-settings" => {
            crate::engine::request_open_settings();
            Response::empty()
        }
        // 预热队列：脚本/audtool 侧也能看进度、清队列
        "warm-status" => {
            let (running, done, total, current) = crate::engine::warm_transcode_state();
            let (pending, failed) = crate::engine::warm_queue_stats();
            Response::ok(json!({
                "running": running,
                "done": done,
                "total": total,
                "pending": pending,
                "failed": failed,
                "current": current,
            }))
        }
        "warm-stop" => Response::ok(json!(crate::engine::warm_transcode_cancel())),
        // 转码失败清单：脚本/设置页都能看是哪几个文件坏了、ffmpeg 报了什么
        "warm-failures" | "transcode-failures" => {
            let list: Vec<serde_json::Value> = crate::engine::transcode_failures()
                .into_iter()
                .map(|f| {
                    json!({
                        "file": f.file,
                        "path": f.path,
                        "exit": f.exit,
                        "reason": f.reason,
                        "at": f.at,
                    })
                })
                .collect();
            Response::ok(json!(list))
        }
        "warm-failures-clear" => Response::ok(json!(
            crate::engine::clear_transcode_failures()
        )),
        // 让播放器把「转码失败」窗口弹出来（截图 / 手不方便点时用）
        // 单条取消 / 失败条目重试
        "warm-cancel" => {
            let p = req.arg_str(0).unwrap_or_default();
            Response::ok(json!(crate::engine::warm_cancel_path(Path::new(&p))))
        }
        "warm-retry" => {
            let p = req.arg_str(0).unwrap_or_default();
            let path = Path::new(&p);
            let dropped = crate::engine::drop_transcode_failure(path);
            crate::engine::warm_transcode_start(vec![path.to_path_buf()]);
            Response::ok(json!(dropped))
        }
        "failures" | "open-failures" => {
            crate::engine::request_open_failures();
            Response::ok(json!(true))
        }
        // 起播插队 / 手工把某个文件提到队首，脚本验优先级用
        "warm-boost" => match req.arg_str(0) {
            Some(path) => Response::ok(json!(crate::engine::warm_transcode_boost(
                &PathBuf::from(path)
            ))),
            None => Response::err("warm-boost 需要文件路径"),
        },
        "playlist-remove" => match req.arg_u64(0) {
            Some(one_based) => {
                let idx = one_based.saturating_sub(1) as usize;
                let gone = pl
                    .entries
                    .get(idx)
                    .map(|e| PathBuf::from(&e.path))
                    .into_iter()
                    .collect::<Vec<_>>();
                pl.remove(idx);
                crate::engine::warm_forget_paths(&gone);
                shared.send(Cmd::Refresh);
                Response::empty()
            }
            None => Response::err("playlist-remove 需要行号"),
        },
        "playlist-clear" => {
            pl.clear();
            // 列表空了，预热也没意义：整队撤掉（正在转的那个会转完）
            crate::engine::warm_transcode_cancel();
            shared.send(Cmd::Stop);
            Response::empty()
        }
        "playlist-add" => {
            // 先把要加的文件列出来（只碰目录，快），把锁放掉再读标签：
            // 拿着锁读 1600 个文件的标签会把界面冻住二十多秒。
            let targets = collect_targets(&pl, &paths_from(&req));
            let files: Vec<PathBuf> = targets
                .iter()
                .filter_map(|t| match t {
                    AddTarget::File(p) => Some(p.clone()),
                    AddTarget::Cue(_) => None,
                })
                .collect();
            let cues: Vec<PathBuf> = targets
                .into_iter()
                .filter_map(|t| match t {
                    AddTarget::Cue(p) => Some(p),
                    AddTarget::File(_) => None,
                })
                .collect();
            drop(pl);
            let entries = read_entries_parallel(&files);
            let mut pl = shared.playlist.lock().unwrap_or_else(|e| e.into_inner());
            let before = pl.len();
            for e in entries {
                let path = e.path.clone();
                if !pl.entries.iter().any(|x| x.path == path && path.exists()) {
                    pl.entries.push(e);
                }
            }
            for cue in &cues {
                add_cue(&mut pl, cue);
            }
            let added = pl.len().saturating_sub(before);
            let new_paths: Vec<PathBuf> = (before..pl.len())
                .filter_map(|i| pl.get(i).map(|e| e.path.clone()))
                .collect();
            drop(pl);
            crate::engine::warm_transcode_start(new_paths);
            Response::ok(json!(added))
        }
        "playlist-shuffle" => {
            let arg = req.arg_str(0).map(|s| s.to_lowercase());
            pl.shuffle = match arg.as_deref() {
                Some("on") | Some("1") | Some("true") => true,
                Some("off") | Some("0") | Some("false") => false,
                _ => !pl.shuffle,
            };
            let on = pl.shuffle;
            drop(pl);
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.shuffle = on;
                let _ = cfg.save();
            }
            Response::ok(json!(on))
        }
        "playlist-repeat" => {
            let arg = req.arg_str(0).map(|s| s.to_lowercase());
            pl.repeat = match arg.as_deref() {
                Some("off") | Some("0") => audcore::RepeatMode::Off,
                Some("all") | Some("playlist") | Some("1") => audcore::RepeatMode::All,
                Some("track") | Some("song") | Some("one") => audcore::RepeatMode::Track,
                _ => pl.repeat.cycle(),
            };
            let mode = pl.repeat;
            drop(pl);
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.repeat = mode;
                let _ = cfg.save();
            }
            Response::ok(json!(match mode {
                audcore::RepeatMode::Off => "off",
                audcore::RepeatMode::All => "all",
                audcore::RepeatMode::Track => "track",
            }))
        }
        "playlist-save" => match req.arg_str(0) {
            Some(path) => {
                let entries = pl.entries.clone();
                drop(pl);
                match plugin::save_playlist(std::path::Path::new(path), &entries) {
                    Ok(()) => Response::empty(),
                    Err(err) => Response::err(err.to_string()),
                }
            }
            None => Response::err("playlist-save 需要文件路径"),
        },
        "playlist-load" => match req.arg_str(0) {
            Some(path) => {
                let path = PathBuf::from(path);
                match plugin::load_playlist(&path) {
                    Ok(paths) => {
                        let count = paths.len();
                        for p in &paths {
                            if audcore::tags::is_audio_file(&p) {
                                pl.add_path(&p);
                            }
                        }
                        Response::ok(json!(count))
                    }
                    Err(err) => Response::err(err.to_string()),
                }
            }
            None => Response::err("playlist-load 需要文件路径"),
        },
        "eq-enable" => {
            let on = match req.arg_str(0).map(|s| s.to_lowercase()).as_deref() {
                Some("on") | Some("1") | Some("true") => true,
                Some("off") | Some("0") | Some("false") => false,
                _ => {
                    let current = shared.config.lock().map(|c| c.eq_enabled).unwrap_or(false);
                    !current
                }
            };
            drop(pl);
            shared.eq.set_enabled(on);
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.eq_enabled = on;
                let _ = cfg.save();
            }
            Response::ok(json!(on))
        }
        "eq-gain" => {
            let Some(band) = req.arg_u64(0) else {
                return Response::err("eq-gain 需要频段序号");
            };
            let Some(gain) = req.arg_f64(1) else {
                return Response::err("eq-gain 需要增益值（dB）");
            };
            drop(pl);
            let gains = {
                let mut cfg = match shared.config.lock() {
                    Ok(c) => c,
                    Err(_) => return Response::err("配置被占用"),
                };
                let idx = band as usize;
                if idx >= cfg.eq_gains.len() {
                    return Response::err("频段超出范围");
                }
                cfg.eq_gains[idx] = (gain as f32).clamp(-24.0, 24.0);
                let gains = cfg.eq_gains.clone();
                let _ = cfg.save();
                gains
            };
            shared.eq.set_gains(&gains);
            Response::ok(json!(gains))
        }
        "quit" => {
            drop(pl);
            shared.shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
            shared.send(Cmd::Shutdown);
            Response::empty()
        }
        other => Response::err(format!("未知命令: {other}")),
    }
}

/// 带进度与取消的版本：`seen` 记扫描过的条目数，`stop` 置 true 立刻收手。
pub fn collect_audio_files_with(
    dir: &std::path::Path,
    out: &mut Vec<PathBuf>,
    depth: usize,
    seen: Option<&std::sync::atomic::AtomicUsize>,
    stop: Option<&std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    if depth > 32 {
        return;
    }
    if let Some(stop) = stop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_symlink() {
            continue;
        }
        if let Some(seen) = seen {
            seen.fetch_add(1, Ordering::Relaxed);
        }
        if meta.is_dir() {
            // 跳过隐藏目录和常见的工程 / 系统垃圾目录，别在 .cache、target 里翻歌
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.')
                || matches!(
                    name,
                    "node_modules"
                        | "target"
                        | "System Volume Information"
                        | "$RECYCLE.BIN"
                        | "AppData"
                )
            {
                continue;
            }
            collect_audio_files_with(&path, out, depth + 1, seen, stop);
        } else if audcore::tags::is_audio_file(&path) {
            out.push(path);
        }
    }
}

/// 扩展名是不是 CUE 表。
pub fn is_cue(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false)
}

/// 把一张 CUE 拆成 N 轨加进列表，返回轨数。
///
/// 入列表的是 CUE 里 `FILE` 行指向的**那个音频文件**，每条笔记住自己的
/// `[start, end)`；播放时由引擎按区间裁，列表里看到的是 N 首独立的歌。
/// 失败只警告不入列——一张坏 CUE 不该让整批添加失败。
pub fn add_cue(pl: &mut audcore::Playlist, cue: &std::path::Path) -> usize {
    match auddb::cue_tracks(cue) {
        Ok(tracks) => {
            let mut n = 0;
            for t in tracks {
                // 最后一轨没有"下一轨起点"可当终点，只能取文件总时长；
                // ape/wv 上 symphonia 探不出来，这里再用 ffmpeg 探一次，
                // 否则列表会把整张专辑的长度当成最后一首的时长。
                let end = match t.end {
                    Some(e) => Some(e),
                    None => crate::engine::media_duration_any(&t.audio),
                };
                pl.add_range(&t.audio, t.start, end, &t.title, &t.artist);
                n += 1;
            }
            n
        }
        Err(err) => {
            log::warn!("CUE 解析失败 {}：{err}", cue.display());
            0
        }
    }
}

/// 请求参数里的路径列表。
fn paths_from(req: &Request) -> Vec<PathBuf> {
    (0..req.args.len())
        .filter_map(|i| req.arg_str(i).map(PathBuf::from))
        .collect()
}

fn add_folder(pl: &mut audcore::Playlist, dir: &std::path::Path) -> usize {
    let mut count = 0;
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            count += add_folder(pl, &path);
        } else if is_cue(&path) {
            count += add_cue(pl, &path);
        } else if audcore::tags::is_audio_file(&path) {
            pl.add_path(&path);
            count += 1;
        }
    }
    count
}

/// 待添加项：文件直接读标签，CUE 要拆轨（依赖播放列表）。
#[derive(Debug, Clone)]
pub enum AddTarget {
    File(PathBuf),
    Cue(PathBuf),
}

/// 只「找出要加哪些文件」，不读标签。
///
/// 读标签（lofty 解析 1600 多个 MP3）很慢，实测一台 2 核机上要 20 多秒。
/// 以前是拿着播放列表锁一路读完再放开，界面每帧都要这把锁，于是整窗卡死；
/// 现在先快速列出文件清单（这一步只碰目录），把锁放掉，标签另开线程读。
pub fn collect_targets(pl: &audcore::Playlist, paths: &[PathBuf]) -> Vec<AddTarget> {
    let mut out = Vec::new();
    for path in paths {
        if path.is_dir() {
            collect_folder(pl, path, &mut out);
        } else if is_cue(path) {
            out.push(AddTarget::Cue(path.clone()));
        } else if audcore::tags::is_audio_file(path) {
            out.push(AddTarget::File(path.clone()));
        } else if plugin::playlist_plugin_for(path).is_some() {
            if let Ok(items) = plugin::load_playlist(path) {
                for p in items {
                    if audcore::tags::is_audio_file(&p) {
                        out.push(AddTarget::File(p));
                    }
                }
            }
        }
    }
    out
}

fn collect_folder(pl: &audcore::Playlist, dir: &std::path::Path, out: &mut Vec<AddTarget>) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut sub: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
    sub.sort();
    for path in sub {
        if path.is_dir() {
            collect_folder(pl, &path, out);
        } else if is_cue(&path) {
            out.push(AddTarget::Cue(path));
        } else if audcore::tags::is_audio_file(&path) {
            // 已在列表里的不重复加（和 Playlist::add_path 的判断保持一致）
            let exists = pl.entries.iter().any(|e| e.path == path && path.exists());
            if !exists {
                out.push(AddTarget::File(path));
            }
        }
    }
}

/// 读标签，生成列表条目。这一步不碰播放列表锁，可以慢慢跑。
pub fn read_entries(files: &[PathBuf]) -> Vec<audcore::Entry> {
    files.iter().map(|p| audcore::Entry::from_path(p)).collect()
}

/// 多线程读标签：一台 2 核机上 1600 首从 25 秒降到 12 秒上下。
pub fn read_entries_parallel(files: &[PathBuf]) -> Vec<audcore::Entry> {
    if files.len() < 50 {
        return read_entries(files);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 4);
    let queue = std::sync::Arc::new(std::sync::Mutex::new(
        files.iter().cloned().enumerate().collect::<std::collections::VecDeque<_>>(),
    ));
    let done = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for _ in 0..workers {
        let queue = queue.clone();
        let done = done.clone();
        handles.push(std::thread::spawn(move || loop {
            let next = queue.lock().ok().and_then(|mut q| q.pop_front());
            let Some((idx, path)) = next else { break };
            let entry = audcore::Entry::from_path(&path);
            if let Ok(mut list) = done.lock() {
                list.push((idx, entry));
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    let mut list = done.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
    list.sort_by_key(|(idx, _)| *idx);
    list.into_iter().map(|(_, e)| e).collect()
}

/// 供 UI 复用：添加路径（文件/目录/播放列表），返回新增数量。
pub fn add_paths(playlist: &mut audcore::Playlist, paths: &[PathBuf]) -> usize {
    let mut added = 0;
    for path in paths {
        if path.is_dir() {
            added += add_folder(playlist, path);
        } else if is_cue(path) {
            added += add_cue(playlist, path);
        } else if audcore::tags::is_audio_file(path) {
            playlist.add_path(path);
            added += 1;
        } else if plugin::playlist_plugin_for(path).is_some() {
            if let Ok(items) = plugin::load_playlist(path) {
                for p in items {
                    if audcore::tags::is_audio_file(&p) {
                        playlist.add_path(&p);
                        added += 1;
                    }
                }
            }
        }
    }
    added
}
