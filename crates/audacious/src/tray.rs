//! 托盘图标（仅 Windows）：右键菜单控制播放、最小化、退出。
//!
//! eframe 自己占着 winit 事件循环，托盘得另起一条线程自己泵消息，所以这里
//! 手写一个 PeekMessage 循环，把菜单点击翻译成引擎 `Cmd` 或发给界面的信号。

use crate::engine::Shared;

/// 托盘菜单里需要界面配合的动作（引擎管不到的）。
#[derive(Default)]
pub struct TraySignals {
    /// 恢复/显示主窗口
    pub show: bool,
    /// 最小化到任务栏
    pub minimize: bool,
    /// 正常退出（走一次会话落盘）
    pub close: bool,
}

static SIGNALS: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<TraySignals>>> =
    std::sync::OnceLock::new();

/// 界面每帧取一次：把待处理的托盘动作取走并清零。
pub fn take_signals() -> TraySignals {
    let Some(cell) = SIGNALS.get() else {
        return TraySignals::default();
    };
    match cell.lock() {
        Ok(mut s) => std::mem::take(&mut *s),
        Err(_) => TraySignals::default(),
    }
}

#[cfg(windows)]
fn signals() -> &'static std::sync::Arc<std::sync::Mutex<TraySignals>> {
    SIGNALS.get_or_init(|| std::sync::Arc::new(std::sync::Mutex::new(TraySignals::default())))
}

pub fn spawn(shared: Shared) {
    #[cfg(windows)]
    windows::spawn(shared);

    #[cfg(not(windows))]
    {
        let _ = shared;
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use std::time::Duration;
    use tray_icon::{Icon, TrayIconBuilder};

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: *mut core::ffi::c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    const PM_REMOVE: u32 = 0x0001;

    #[link(name = "user32")]
    extern "system" {
        fn PeekMessageW(
            msg: *mut Msg,
            hwnd: *mut core::ffi::c_void,
            min: u32,
            max: u32,
            remove: u32,
        ) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
    }

    pub fn spawn(shared: Shared) {
        let _ = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || run(shared));
    }

    fn icon() -> Option<Icon> {
        let bytes = include_bytes!("../assets/app-icon-256.png");
        let img = image::load_from_memory(bytes).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        Icon::from_rgba(img.into_raw(), w, h).ok()
    }

    const ID_SHOW: &str = "show";
    const ID_TOGGLE: &str = "toggle";
    const ID_PREV: &str = "prev";
    const ID_NEXT: &str = "next";
    const ID_MIN: &str = "minimize";
    const ID_QUIT: &str = "quit";

    fn run(shared: Shared) {
        let menu = Menu::new();
        let show = MenuItem::with_id(ID_SHOW, "显示主窗口", true, None);
        let toggle = MenuItem::with_id(ID_TOGGLE, "播放 / 暂停", true, None);
        let prev = MenuItem::with_id(ID_PREV, "上一首", true, None);
        let next = MenuItem::with_id(ID_NEXT, "下一首", true, None);
        let minimize = MenuItem::with_id(ID_MIN, "最小化到任务栏", true, None);
        let quit = MenuItem::with_id(ID_QUIT, "退出", true, None);
        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        if menu
            .append_items(&[
                &show,
                &sep1,
                &toggle,
                &prev,
                &next,
                &sep2,
                &minimize,
                &quit,
            ])
            .is_err()
        {
            log::warn!("托盘菜单构建失败，跳过托盘");
            return;
        }

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Audacious RS");
        if let Some(icon) = icon() {
            builder = builder.with_icon(icon);
        }
        let _tray = match builder.build() {
            Ok(tray) => tray,
            Err(err) => {
                log::warn!("托盘创建失败（{err}），跳过托盘");
                return;
            }
        };
        log::info!("托盘图标已就绪");

        let receiver = MenuEvent::receiver();
        let mut msg = Msg {
            hwnd: core::ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point { x: 0, y: 0 },
            l_private: 0,
        };
        loop {
            if shared.is_shutdown() {
                return;
            }
            // 先把 Win32 消息泵完，托盘/菜单的点击才会变成 MenuEvent
            loop {
                let has = unsafe {
                    PeekMessageW(
                        &mut msg,
                        core::ptr::null_mut(),
                        0,
                        0,
                        PM_REMOVE,
                    )
                };
                if has == 0 {
                    break;
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            match receiver.recv_timeout(Duration::from_millis(120)) {
                Ok(event) => match event.id().0.as_str() {
                    ID_SHOW => {
                        if let Ok(mut s) = signals().lock() {
                            s.show = true;
                        }
                    }
                    ID_MIN => {
                        if let Ok(mut s) = signals().lock() {
                            s.minimize = true;
                        }
                    }
                    ID_QUIT => {
                        if let Ok(mut s) = signals().lock() {
                            s.close = true;
                        }
                    }
                    ID_TOGGLE => shared.send(crate::engine::Cmd::Toggle),
                    ID_PREV => shared.send(crate::engine::Cmd::Prev),
                    ID_NEXT => shared.send(crate::engine::Cmd::Next),
                    _ => {}
                },
                // 超时或通道断开都不影响：下一轮继续泵消息
                Err(_) => {}
            }
        }
    }
}