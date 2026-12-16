//! audacious-rs 入口：加载配置 → 启动播放引擎 → 启动 audtool 控制服务 → 打开界面。

// 发布版在 Windows 上以 GUI 子系统启动，避免弹出一个黑色控制台窗口。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod effects;
mod engine;
mod ipc_server;
mod liked;
mod login;
mod media_keys;
mod session;
mod stream;
mod theme;
mod tray;

use audcore::Config;
use engine::{Cmd, Shared};

fn main() {
    init_logging();
    match run() {
        Ok(()) => {}
        Err(err) => {
            if !try_software_gl(&err) {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }
}

/// 建 GL 上下文失败时，如果程序目录带 `mesa\`，自动拷 DLL 并用软件渲染重启一次。
/// （老 Intel 核显驱动缺 WGL ES 扩展，会直接报 "extension to create ES context with wgl"）
fn try_software_gl(err: &eframe::Error) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    // 已经拷过 mesa 还是失败，就别循环了
    if dir.join("opengl32.dll").is_file() && dir.join("libgallium_wgl.dll").is_file() {
        return false;
    }
    let mesa = dir.join("mesa");
    let (gl, gallium) = (mesa.join("opengl32.dll"), mesa.join("libgallium_wgl.dll"));
    if !gl.is_file() || !gallium.is_file() {
        return false;
    }
    if std::fs::copy(&gl, dir.join("opengl32.dll")).is_err()
        || std::fs::copy(&gallium, dir.join("libgallium_wgl.dll")).is_err()
    {
        return false;
    }
    log::warn!("硬件 OpenGL 不可用（{err}），已启用 Mesa 软件渲染并重启");
    let _ = std::process::Command::new(&exe)
        .args(std::env::args().skip(1))
        .spawn();
    true
}

fn run() -> eframe::Result<()> {

    let config = Config::load();
    let shared = Shared::spawn(config.clone());

    // 命令行带上文件/目录/播放列表就直接入列
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = app::paths_from_args(&args);
    if !paths.is_empty() {
        if let Ok(mut pl) = shared.playlist.lock() {
            let added = ipc_server::add_paths(&mut pl, &paths);
            log::info!("命令行添加 {added} 首");
        }
        shared.send(Cmd::Refresh);
    }

    // 没带命令行文件、也不是 headless 时，接着上次的队列
    let headless = args.iter().any(|a| a == "--headless");
    if paths.is_empty() && !headless && config.restore_queue {
        if let Some((saved, position)) = session::load() {
            let mut resume: Option<(usize, f64)> = None;
            if let Ok(mut pl) = shared.playlist.lock() {
                let (shuffle, repeat) = (pl.shuffle, pl.repeat);
                let last = saved.playing.or(saved.selected);
                *pl = saved;
                pl.shuffle = shuffle;
                pl.repeat = repeat;
                // 恢复成「停在那儿」：不自动出声，光标落在上次那首，
                // 点播放就从它继续，免得一开窗先响一声。
                pl.playing = None;
                pl.selected = last.filter(|i| *i < pl.entries.len());
                // 上次停在 3 秒之后才值得续播，太靠前就直接从头放
                if let Some(i) = pl.selected {
                    if position > 3.0 {
                        resume = Some((i, position));
                    }
                }
                log::info!(
                    "已恢复上次的播放队列：{} 首{}",
                    pl.entries.len(),
                    match resume {
                        Some((_, pos)) => format!("，进度 {:.0}s", pos),
                        None => String::new(),
                    }
                );
            }
            if let Some((index, position)) = resume {
                shared.set_resume(index, position);
            }
        }
    }

    let port = ipc_server::serve(shared.clone()).unwrap_or(0);
    media_keys::spawn(shared.clone());
    tray::spawn(shared.clone());

    // 无界面模式：只跑引擎 + 控制服务，方便脚本/CI 验证 audtool 协议
    if headless {
        log::info!("headless 模式，控制端口 {port}，用 audtool 操作或 quit 退出");
        while !shared.is_shutdown() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        shared.send(Cmd::Shutdown);
        return Ok(());
    }

    // 上次退出时的窗口尺寸优先，没有就用默认 1180×720
    let inner = config
        .window_size
        .map(|[w, h]| [w.clamp(520.0, 10000.0), h.clamp(130.0, 10000.0)])
        .unwrap_or([1180.0, 720.0]);
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(inner)
        .with_min_inner_size([520.0, 130.0]);
    // 上次退出时窗口在哪就在哪开；坐标明显是「最小化后的 -32000」这类脏值就忽略
    if let Some([x, y]) = config
        .window_pos
        .filter(|[x, y]| x.is_finite() && y.is_finite() && *x > -10000.0 && *y > -10000.0)
    {
        viewport = viewport.with_position(egui::Pos2::new(x, y));
    }
    let viewport = viewport
        .with_icon(AppIcon::build())
        .with_title(format!("Audacious RS {}", audcore::VERSION));

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Audacious RS",
        options,
        Box::new(move |cc| {
            let app = app::App::new(cc, shared, config, port);
            Ok(Box::new(app))
        }),
    )
}

/// 程序图标：用 `assets/icon.png`（橙色圆角「a」），编译时嵌进二进制。
struct AppIcon;

impl AppIcon {
    /// 嵌入的原始 PNG 字节。
    fn bytes() -> &'static [u8] {
        include_bytes!("../assets/app-icon-256.png")
    }

    fn build() -> egui::IconData {
        match image::load_from_memory(Self::bytes()) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (width, height) = rgba.dimensions();
                egui::IconData {
                    rgba: rgba.into_raw(),
                    width,
                    height,
                }
            }
            Err(err) => {
                log::warn!("图标解码失败：{err}，退回纯色方块");
                let size = 64usize;
                egui::IconData {
                    rgba: vec![210, 120, 34, 255].repeat(size * size),
                    width: size as u32,
                    height: size as u32,
                }
            }
        }
    }
}

/// 日志：平时打到 stderr；Windows 发布版没有控制台，改写到配置目录下的 app.log。
fn init_logging() {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));

    #[cfg(all(windows, not(debug_assertions)))]
    {
        let dir = dirs::config_dir()
            .map(|d| d.join("audacious-rs"))
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let _ = std::fs::create_dir_all(&dir);
        // 上一次的日志留一份：出问题时至少还能看到崩溃前那一轮
        let log_path = dir.join("app.log");
        if let Ok(meta) = std::fs::metadata(&log_path) {
            if meta.len() > 0 {
                let _ = std::fs::rename(&log_path, dir.join("app.log.1"));
            }
        }
        if let Ok(file) = std::fs::File::create(&log_path) {
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        }
    }

    let _ = builder.try_init();
}
