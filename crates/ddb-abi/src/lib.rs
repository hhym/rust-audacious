//! DeaDBeeF C ABI 的 Rust 镜像。
//!
//! 本 crate 是**唯一**允许出现 `unsafe` 与非安全 FFI 类型的地方，其它 crate 一律
//! `#![deny(unsafe_code)]`。
//!
//! 布局规则（与 `include/deadbeef/deadbeef.h` 逐字段对应，API level 20）：
//! - `DbApi`：`{ int vmajor; int vminor; void (*fn)() … }`，348 个函数指针，
//!   64 位下每槽 8 字节 → 首槽偏移 8，`size_of == 8 + 348*8`。
//! - `Plugin` / `Decoder`：字段顺序与 C 完全一致，`Decoder` 以 `Plugin` 开头。
//!
//! 偏移是否真的对上，由 `tools/abi_offset_check.c` 与 `cargo test -p ddb-abi` 双向校验。

#![allow(non_snake_case)]

use std::ffi::{c_char, c_int, c_void};

pub mod generated;
pub mod traps;
pub use generated::slot;

pub const DB_API_VERSION_MAJOR: i16 = 1;
pub const DB_API_VERSION_MINOR: i16 = 20;

// ---------------------------------------------------------------- 基础枚举

pub const DB_PLUGIN_DECODER: i32 = 1;
pub const DB_PLUGIN_OUTPUT: i32 = 2;
pub const DB_PLUGIN_DSP: i32 = 3;
pub const DB_PLUGIN_MISC: i32 = 4;
pub const DB_PLUGIN_VFS: i32 = 5;
pub const DB_PLUGIN_PLAYLIST: i32 = 6;
pub const DB_PLUGIN_GUI: i32 = 7;

pub const DDB_DECODER_HINT_16BIT: u32 = 0x1;
pub const DDB_DECODER_HINT_NEED_BITRATE: u32 = 0x2;
pub const DDB_DECODER_HINT_CAN_LOOP: u32 = 0x4;
pub const DDB_DECODER_HINT_RAW_SIGNAL: u32 = 0x8;

/// `ddb_waveformat_t`
///
/// 注意字段顺序是 **bps / channels / samplerate / channelmask / is_float / flags**，
/// 不是直觉上的 channels 打头——这是 M0 用 C 的 `offsetof` 逼出来的第一处修正。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveFormat {
    pub bps: c_int,
    pub channels: c_int,
    pub samplerate: c_int,
    pub channelmask: u32,
    pub is_float: c_int,
    pub flags: u32,
}

impl Default for WaveFormat {
    fn default() -> Self {
        Self { bps: 16, channels: 2, samplerate: 44100, channelmask: 3, is_float: 0, flags: 0 }
    }
}

impl WaveFormat {
    pub fn frame_size(&self) -> usize {
        (self.bps as usize / 8) * self.channels as usize
    }
    pub fn is_valid(&self) -> bool {
        self.channels > 0 && self.channels <= 32 && self.samplerate > 0 && (self.bps == 8 || self.bps == 16 || self.bps == 24 || self.bps == 32)
    }
    /// 每秒字节数，用于把解码位置换算成秒。
    pub fn byte_rate(&self) -> usize {
        self.frame_size() * self.samplerate as usize
    }
}

/// `DB_fileinfo_t` —— 解码器实例的公共头部。
#[repr(C)]
pub struct FileInfo {
    pub plugin: *mut Decoder,
    pub fmt: WaveFormat,
    pub readpos: f32,
    pub file: *mut c_void, // DB_FILE*
}

/// `DB_plugin_t` —— 所有插件的公共头部（144 字节）。
#[repr(C)]
pub struct Plugin {
    pub r#type: i32,
    pub api_vmajor: i16,
    pub api_vminor: i16,
    pub version_major: i16,
    pub version_minor: i16,
    pub flags: u32,
    pub reserved1: u32,
    pub reserved2: u32,
    pub reserved3: u32,
    pub id: *const c_char,
    pub name: *const c_char,
    pub descr: *const c_char,
    pub copyright: *const c_char,
    pub website: *const c_char,
    pub command: Option<unsafe extern "C" fn(c_int, ...) -> c_int>,
    pub start: Option<unsafe extern "C" fn() -> c_int>,
    pub stop: Option<unsafe extern "C" fn() -> c_int>,
    pub connect: Option<unsafe extern "C" fn() -> c_int>,
    pub disconnect: Option<unsafe extern "C" fn() -> c_int>,
    pub exec_cmdline: Option<unsafe extern "C" fn(*const c_char, c_int, *mut c_void) -> c_int>,
    pub get_actions: Option<unsafe extern "C" fn(*mut c_void) -> *mut c_void>,
    pub message: Option<unsafe extern "C" fn(u32, usize, u32, u32) -> c_int>,
    pub configdialog: *const c_char,
}

/// `DB_decoder_t` —— 解码器插件（256 字节，`Plugin` 打头）。
#[repr(C)]
pub struct Decoder {
    pub plugin: Plugin,

    pub open: Option<unsafe extern "C" fn(hints: u32) -> *mut FileInfo>,
    pub init: Option<unsafe extern "C" fn(info: *mut FileInfo, it: *mut c_void) -> c_int>,
    pub free: Option<unsafe extern "C" fn(info: *mut FileInfo)>,
    pub read: Option<unsafe extern "C" fn(info: *mut FileInfo, buffer: *mut c_char, nbytes: c_int) -> c_int>,
    pub seek: Option<unsafe extern "C" fn(info: *mut FileInfo, seconds: f32) -> c_int>,
    pub seek_sample: Option<unsafe extern "C" fn(info: *mut FileInfo, sample: c_int) -> c_int>,
    pub insert: Option<unsafe extern "C" fn(plt: *mut c_void, after: *mut c_void, fname: *const c_char) -> *mut c_void>,
    pub numvoices: Option<unsafe extern "C" fn(info: *mut FileInfo) -> c_int>,
    pub mutevoice: Option<unsafe extern "C" fn(info: *mut FileInfo, voice: c_int, mute: c_int)>,
    pub read_metadata: Option<unsafe extern "C" fn(it: *mut c_void) -> c_int>,
    pub write_metadata: Option<unsafe extern "C" fn(it: *mut c_void) -> c_int>,
    pub exts: *const *const c_char,
    pub prefixes: *const *const c_char,
    pub open2: Option<unsafe extern "C" fn(hints: u32, it: *mut c_void) -> *mut FileInfo>,
}

/// `ddb_dsp_context_t` —— DSP 插件实例的上下文。
///
/// C 侧最后一个成员是 `unsigned enabled : 1` 位域，占 4 字节（对齐 8 后整体 24 字节）。
#[repr(C)]
pub struct DspContext {
    pub plugin: *mut Dsp,
    pub next: *mut DspContext,
    pub enabled: u32,
}

unsafe impl Send for DspContext {}
unsafe impl Sync for DspContext {}

/// `DB_dsp_t` —— DSP 插件。
///
/// `process(ctx, samples, frames, maxframes, fmt, ratio)` 就地处理交错 f32；
/// 返回值是**输出帧数**，并且允许插件改 `fmt`（声道/采样率）。
#[repr(C)]
pub struct Dsp {
    pub plugin: Plugin,
    pub open: Option<unsafe extern "C" fn() -> *mut DspContext>,
    pub close: Option<unsafe extern "C" fn(*mut DspContext)>,
    pub process: Option<
        unsafe extern "C" fn(
            *mut DspContext,
            *mut f32,
            c_int,
            c_int,
            *mut WaveFormat,
            *mut f32,
        ) -> c_int,
    >,
    pub reset: Option<unsafe extern "C" fn(*mut DspContext)>,
    pub num_params: Option<unsafe extern "C" fn() -> c_int>,
    pub get_param_name: Option<unsafe extern "C" fn(c_int) -> *const c_char>,
    pub set_param: Option<unsafe extern "C" fn(*mut DspContext, c_int, *const c_char)>,
    pub get_param: Option<unsafe extern "C" fn(*mut DspContext, c_int, *mut c_char, c_int)>,
    pub configdialog: *const c_char,
    pub can_bypass: Option<unsafe extern "C" fn(*mut DspContext, *mut WaveFormat) -> c_int>,
}

unsafe impl Send for Dsp {}
unsafe impl Sync for Dsp {}

/// `DB_vfs_t` —— 文件系统插件（VFS）。
///
/// 插件的 `DB_FILE->vfs` 指向它，所以宿主必须提供一张**真实的** vtable，
/// 不能是空指针：`flac` 插件在 `_detect_is_ogg` 里第一件事就是
/// `info->file->vfs->is_streaming()`。
#[repr(C)]
pub struct Vfs {
    pub plugin: Plugin,
    pub get_schemes: Option<unsafe extern "C" fn() -> *const *const c_char>,
    pub is_streaming: Option<unsafe extern "C" fn() -> c_int>,
    pub is_container: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
    pub abort: Option<unsafe extern "C" fn(*mut c_void)>,
    pub open: Option<unsafe extern "C" fn(*const c_char) -> *mut c_void>,
    pub close: Option<unsafe extern "C" fn(*mut c_void)>,
    pub read: Option<unsafe extern "C" fn(*mut c_void, usize, usize, *mut c_void) -> usize>,
    pub seek: Option<unsafe extern "C" fn(*mut c_void, i64, c_int) -> c_int>,
    pub tell: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    pub rewind: Option<unsafe extern "C" fn(*mut c_void)>,
    pub getlength: Option<unsafe extern "C" fn(*mut c_void) -> i64>,
    pub get_content_type: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    pub set_track: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    pub scandir: Option<unsafe extern "C" fn(*const c_char, *mut c_void, *mut c_void, *mut c_void) -> c_int>,
    pub get_scheme_for_name: Option<unsafe extern "C" fn(*const c_char) -> *const c_char>,
    pub get_identifier: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
    pub abort_with_identifier: Option<unsafe extern "C" fn(u64)>,
}

// VFS vtable 在宿主里是 `static` 的不可变表（全是函数指针和静态字符串指针），
// 允许跨线程共享是安全的。
unsafe impl Send for Vfs {}
unsafe impl Sync for Vfs {}

/// `DB_functions_t` 的布局视图。
///
/// 只暴露两个 int 头 + 一块不透明的指针数组；具体某个 API 通过下标（见 [`slot`]）取值。
/// 之所以不把 348 个字段都声明成具名函数指针：类型会随上游签名漂移，而**布局不能漂移**，
/// 所以布局固定、类型按需在调用点 cast。
#[repr(C)]
pub struct DbApi {
    pub vmajor: c_int,
    pub vminor: c_int,
    slots: [*mut c_void; generated::API_SLOT_COUNT],
}

impl DbApi {
    pub fn new() -> Self {
        Self { vmajor: DB_API_VERSION_MAJOR as c_int, vminor: DB_API_VERSION_MINOR as c_int, slots: [std::ptr::null_mut(); generated::API_SLOT_COUNT] }
    }

    #[inline]
    pub unsafe fn slot(&self, idx: usize) -> *mut c_void {
        *self.slots.get_unchecked(idx)
    }

    #[inline]
    pub unsafe fn set_slot(&mut self, idx: usize, f: *mut c_void) {
        *self.slots.get_unchecked_mut(idx) = f;
    }

    #[inline]
    pub unsafe fn set_fn<F>(&mut self, idx: usize, f: F)
    where
        F: Copy,
    {
        assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>(), "函数指针尺寸必须与指针相同");
        self.set_slot(idx, std::mem::transmute_copy(&f));
    }

    /// 取回一个函数指针；未填充的槽返回 `None`（对应 C 侧的 NULL，插件会自己处理）。
    #[inline]
    pub unsafe fn get_fn<F>(&self, idx: usize) -> Option<F>
    where
        F: Copy,
    {
        let p = self.slot(idx);
        if p.is_null() {
            return None;
        }
        Some(std::mem::transmute_copy(&p))
    }

    /// 把全部槽位指向"未实现"陷阱。之后再逐个 `set_fn` 覆盖成真实实现。
    ///
    /// 这不是生产行为：它把"漏实现某个 API"从**段错误**变成**一句明确的报错**。
    pub fn install_traps(&mut self) {
        for (i, f) in crate::traps::TRAMPS.iter().enumerate() {
            unsafe { self.set_slot(i, *f as *mut c_void) };
        }
    }

    pub fn as_ptr(&mut self) -> *mut Self {
        self as *mut Self
    }

    /// 把某个槽明确置成 NULL——C 里"这个指针本来就没有"的情形
    /// （`do_not_call` 从未赋值、`do_not_call2` 注释写明永远是 NULL）。
    #[inline]
    pub fn set_null(&mut self, idx: usize) {
        assert!(idx < generated::API_SLOT_COUNT, "槽位越界: {idx}");
        unsafe { self.set_slot(idx, std::ptr::null_mut()) };
    }

    /// 该槽是不是"C 里本来就是 NULL"。
    #[inline]
    pub fn is_null(&self, idx: usize) -> bool {
        idx < generated::API_SLOT_COUNT && unsafe { self.slot(idx) }.is_null()
    }

    /// 仍是陷阱：既不是真实现，也不是空槽。
    #[inline]
    pub fn is_trap(&self, idx: usize) -> bool {
        idx < generated::API_SLOT_COUNT && !self.is_null(idx) && !self.is_implemented(idx)
    }

    /// 某个槽位是否已经换成了真实实现（即不再指向 `install_traps` 装的陷阱，也不是 NULL）。
    pub fn is_implemented(&self, idx: usize) -> bool {
        if idx >= generated::API_SLOT_COUNT {
            return false;
        }
        let cur = unsafe { self.slot(idx) };
        if cur.is_null() {
            return false;
        }
        let trap = crate::traps::TRAMPS[idx] as usize;
        cur as usize != trap
    }

    /// 显式留空的槽位清单（C 里本来就该是 NULL 的那两个）。
    pub fn nulls(&self) -> Vec<(usize, &'static str)> {
        (0..generated::API_SLOT_COUNT)
            .filter(|i| self.is_null(*i))
            .map(|i| (i, generated::SLOT_NAMES[i]))
            .collect()
    }

    /// 已实现的槽位数量，以及按槽号升序的清单（名字取 `SLOT_NAMES`）。
    pub fn coverage(&self) -> Vec<(usize, &'static str)> {
        (0..generated::API_SLOT_COUNT)
            .filter(|i| self.is_implemented(*i))
            .map(|i| (i, generated::SLOT_NAMES[i]))
            .collect()
    }
}

impl Default for DbApi {
    fn default() -> Self {
        Self::new()
    }
}

// ------------------------------------------------- 少量被真实调用到的 API 类型

pub type ConfGetIntFn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
pub type ConfSetIntFn = unsafe extern "C" fn(*const c_char, c_int);
pub type StreamerSetBitrateFn = unsafe extern "C" fn(c_int);
pub type PlItemAllocFn = unsafe extern "C" fn() -> *mut c_void;
pub type LogFn = unsafe extern "C" fn(*const c_char, ...);

/// 便捷读取：`api.conf_get_int` 之类。缺槽时返回默认值。
pub unsafe fn conf_get_int(api: &DbApi, key: *const c_char, def: c_int) -> c_int {
    match api.get_fn::<ConfGetIntFn>(slot::CONF_GET_INT) {
        Some(f) => f(key, def),
        None => def,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveformat_layout() {
        assert_eq!(std::mem::size_of::<WaveFormat>(), 24);
        assert_eq!(std::mem::offset_of!(WaveFormat, bps), 0);
        assert_eq!(std::mem::offset_of!(WaveFormat, channels), 4);
        assert_eq!(std::mem::offset_of!(WaveFormat, samplerate), 8);
        assert_eq!(std::mem::offset_of!(WaveFormat, channelmask), 12);
        assert_eq!(std::mem::offset_of!(WaveFormat, is_float), 16);
        assert_eq!(std::mem::offset_of!(WaveFormat, flags), 20);
    }

    #[test]
    fn plugin_layout_matches_c() {
        // 与 C 侧 offsetof 对齐；数值见 tools/abi_offset_check.c 的输出
        assert_eq!(std::mem::size_of::<Plugin>(), 144);
        assert_eq!(std::mem::offset_of!(Plugin, flags), 12);
        assert_eq!(std::mem::offset_of!(Plugin, id), 32);
        assert_eq!(std::mem::offset_of!(Plugin, command), 72);
        assert_eq!(std::mem::offset_of!(Plugin, configdialog), 136);
    }

    #[test]
    fn decoder_layout_matches_c() {
        assert_eq!(std::mem::size_of::<Decoder>(), 256);
        assert_eq!(std::mem::offset_of!(Decoder, open), 144);
        assert_eq!(std::mem::offset_of!(Decoder, read), 168);
        assert_eq!(std::mem::offset_of!(Decoder, exts), 232);
        assert_eq!(std::mem::offset_of!(Decoder, open2), 248);
    }

    #[test]
    fn dsp_layout_matches_c() {
        assert_eq!(std::mem::size_of::<Dsp>(), 224);
        assert_eq!(std::mem::offset_of!(Dsp, open), 144);
        assert_eq!(std::mem::offset_of!(Dsp, process), 160);
        assert_eq!(std::mem::offset_of!(Dsp, reset), 168);
        assert_eq!(std::mem::offset_of!(Dsp, configdialog), 208);
        assert_eq!(std::mem::offset_of!(Dsp, can_bypass), 216);
        assert_eq!(std::mem::size_of::<DspContext>(), 24);
    }

    #[test]
    fn vfs_layout_matches_c() {
        assert_eq!(std::mem::size_of::<Vfs>(), 280);
        assert_eq!(std::mem::offset_of!(Vfs, is_streaming), 152);
        assert_eq!(std::mem::offset_of!(Vfs, open), 176);
        assert_eq!(std::mem::offset_of!(Vfs, read), 192);
        assert_eq!(std::mem::offset_of!(Vfs, get_content_type), 232);
        assert_eq!(std::mem::offset_of!(Vfs, set_track), 240);
        assert_eq!(std::mem::offset_of!(Vfs, get_identifier), 264);
    }

    #[test]
    fn dbapi_layout() {
        assert_eq!(std::mem::offset_of!(DbApi, vmajor), 0);
        assert_eq!(std::mem::size_of::<DbApi>(), 8 + generated::API_SLOT_COUNT * 8);
        assert_eq!(generated::API_SLOT_COUNT, 348);
    }
}