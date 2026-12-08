//! 系统媒体键：Linux 走 MPRIS（桌面媒体键、顶栏媒体面板都认它），
//! Windows 直接抢注媒体键（RegisterHotKey），不额外拉依赖。
//!
//! 两边都只是把外部事件翻译成引擎的 `Cmd`，界面自己不用关心从哪来的。

use crate::engine::{Cmd, Shared};

/// 起一条后台线程收媒体键事件；失败只记日志，不影响播放。
pub fn spawn(shared: Shared) {
    #[cfg(target_os = "linux")]
    linux::spawn(shared);

    #[cfg(windows)]
    windows::spawn(shared);

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = shared;
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use souvlaki::{
        MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition,
        PlatformConfig, SeekDirection,
    };
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    pub fn spawn(shared: Shared) {
        let _ = std::thread::Builder::new()
            .name("mpris".into())
            .spawn(move || run(shared));
    }

    fn run(shared: Shared) {
        let config = PlatformConfig {
            dbus_name: "audacious_rs",
            display_name: "Audacious RS",
            hwnd: None,
        };
        let mut controls = match MediaControls::new(config) {
            Ok(controls) => controls,
            Err(err) => {
                log::warn!("MPRIS 不可用（{err:?}），桌面媒体键失效");
                return;
            }
        };

        // attach 的回调跑在 dbus 线程里，不能直接碰 controls，转一手 channel
        let (tx, rx) = mpsc::channel::<MediaControlEvent>();
        if let Err(err) = controls.attach(move |event| {
            let _ = tx.send(event);
        }) {
            log::warn!("MPRIS 事件订阅失败（{err:?}），桌面媒体键失效");
            return;
        }
        log::info!("MPRIS 已就绪，桌面媒体键可用");

        let mut last: Option<(String, String, String, String)> = None;
        let mut last_tick = Instant::now();
        loop {
            if shared.is_shutdown() {
                return;
            }
            while let Ok(event) = rx.try_recv() {
                match event {
                    MediaControlEvent::Play => shared.send(Cmd::Play),
                    MediaControlEvent::Pause => shared.send(Cmd::Pause),
                    MediaControlEvent::Toggle => shared.send(Cmd::Toggle),
                    MediaControlEvent::Next => shared.send(Cmd::Next),
                    MediaControlEvent::Previous => shared.send(Cmd::Prev),
                    MediaControlEvent::Stop => shared.send(Cmd::Stop),
                    MediaControlEvent::Seek(dir) => {
                        let delta = match dir {
                            SeekDirection::Forward => 10.0,
                            SeekDirection::Backward => -10.0,
                        };
                        shared.send(Cmd::SeekRelative(delta));
                    }
                    MediaControlEvent::SeekBy(dir, amount) => {
                        let secs = amount.as_secs_f64();
                        let delta = match dir {
                            SeekDirection::Forward => secs,
                            SeekDirection::Backward => -secs,
                        };
                        shared.send(Cmd::SeekRelative(delta));
                    }
                    MediaControlEvent::SetPosition(pos) => {
                        shared.send(Cmd::Seek(pos.0.as_secs_f64()));
                    }
                    MediaControlEvent::SetVolume(volume) => {
                        let volume = volume.clamp(0.0, 1.0) as f32;
                        shared.send(Cmd::SetVolume(volume));
                        // MPRIS 要求处理完回报一次，不然桌面面板音量条会卡住
                        let _ = controls.set_volume(volume as f64);
                    }
                    MediaControlEvent::Raise | MediaControlEvent::Quit => {}
                    _ => {}
                }
            }

            let snapshot = match shared.state.lock() {
                Ok(state) => (
                    state.status,
                    state.title.clone(),
                    state.artist.clone(),
                    state.album.clone(),
                    state.position,
                    state.length,
                ),
                Err(_) => return,
            };
            let (status, title, artist, album, position, length) = snapshot;

            let key = (
                title.clone(),
                artist.clone(),
                album.clone(),
                format!("{status:?}"),
            );
            if last.as_ref() != Some(&key) {
                last = Some(key);
                let _ = controls.set_metadata(MediaMetadata {
                    title: if title.is_empty() {
                        None
                    } else {
                        Some(title.as_str())
                    },
                    artist: if artist.is_empty() || artist == "—" {
                        None
                    } else {
                        Some(artist.as_str())
                    },
                    album: if album.is_empty() || album == "—" {
                        None
                    } else {
                        Some(album.as_str())
                    },
                    cover_url: None,
                    duration: (length > 0.0).then(|| Duration::from_secs_f64(length)),
                });
            }

            // 进度每秒推一次就够，推太勤 dbus 上全是流量
            if last_tick.elapsed() >= Duration::from_secs(1) {
                last_tick = Instant::now();
                let progress = Some(MediaPosition(Duration::from_secs_f64(position.max(0.0))));
                let playback = match status {
                    crate::engine::Status::Playing => MediaPlayback::Playing { progress },
                    crate::engine::Status::Paused => MediaPlayback::Paused { progress },
                    _ => MediaPlayback::Stopped,
                };
                let _ = controls.set_playback(playback);
            }

            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    const MOD_NOREPEAT: u32 = 0x4000;
    const WM_HOTKEY: u32 = 0x0312;
    const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
    const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
    const VK_MEDIA_STOP: u32 = 0xB2;
    const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;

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

    #[link(name = "user32")]
    extern "system" {
        fn RegisterHotKey(hwnd: *mut core::ffi::c_void, id: i32, modifiers: u32, vk: u32) -> i32;
        fn GetMessageW(msg: *mut Msg, hwnd: *mut core::ffi::c_void, min: u32, max: u32) -> i32;
    }

    pub fn spawn(shared: Shared) {
        let _ = std::thread::Builder::new()
            .name("media-keys".into())
            .spawn(move || run(shared));
    }

    fn run(shared: Shared) {
        // id → 动作，和注册顺序一一对应
        let keys = [
            (1i32, VK_MEDIA_PLAY_PAUSE),
            (2, VK_MEDIA_STOP),
            (3, VK_MEDIA_NEXT_TRACK),
            (4, VK_MEDIA_PREV_TRACK),
        ];
        let mut registered = 0usize;
        for (id, vk) in keys {
            // 注册失败一般是别的播放器先抢了，忽略但不报错
            if unsafe {
                RegisterHotKey(
                    core::ptr::null_mut(),
                    id,
                    MOD_NOREPEAT,
                    vk,
                )
            } != 0
            {
                registered += 1;
            }
        }
        if registered == 0 {
            log::warn!("媒体键注册失败（可能被其他播放器占用），键盘媒体键不可用");
            return;
        }
        log::info!("媒体键已注册 {registered} 个，键盘媒体键可用");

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
            let got = unsafe { GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0) };
            if got <= 0 {
                return;
            }
            if msg.message != WM_HOTKEY {
                continue;
            }
            match msg.w_param as i32 {
                1 => shared.send(Cmd::Toggle),
                2 => shared.send(Cmd::Stop),
                3 => shared.send(Cmd::Next),
                4 => shared.send(Cmd::Prev),
                _ => {}
            }
        }
    }
}