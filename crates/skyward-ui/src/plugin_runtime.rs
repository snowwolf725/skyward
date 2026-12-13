//! Loading a plug-in's `payload` into the recovery process, for the first
//! prototype of the plug-in boundary.
//!
//! The recovery keeps both `/dev/dri/card0` and `/dev/input/event*`. A
//! plug-in only gets a canvas rectangle and the events for it. This module
//! is the host side of [`skyward_plugin::abi`]; the UI page draws its frame
//! through [`draw`], and the input code forwards touches and keys here.

use crate::canvas::Canvas;
use crate::plugin_net;
use crate::color::Rgba;
use crate::font::Fonts;
use skyward_plugin::abi::{self, HostApi, PluginExports, TouchEvent, ABI_VERSION, ENTRY_SYMBOL};
use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// Android's libc exports these directly; a Linux host needs libdl.
#[cfg(target_os = "android")]
unsafe extern "C" {
    fn dlopen(path: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *const c_char;
}

#[cfg(not(target_os = "android"))]
#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(path: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *const c_char;
}

const RTLD_NOW: c_int = 2;

/// Where a plug-in's rectangle starts. The large page title is not drawn on
/// its runtime page, so the content rises to just below the bar that still
/// holds the back arrow; touches use this same origin.
pub fn content_top(t: &crate::theme::Theme) -> f32 {
    crate::widgets::bar_bottom(t) + t.m.dp(12.0)
}

/// The host pointer the callbacks receive. It points at a value living only
/// for the duration of one `draw` call, never kept by the plug-in.
#[repr(C)]
struct HostData {
    canvas: *mut Canvas,
    fonts: *const Fonts,
    ox: f32,
    oy: f32,
}

fn rgba(color: u32) -> Rgba {
    let a = (color >> 24) as u8;
    Rgba {
        r: (color >> 16) as u8,
        g: (color >> 8) as u8,
        b: color as u8,
        // A colour written without alpha is opaque, as Android paints it.
        a: if a == 0 { 255 } else { a },
    }
}

/// # Safety
/// `data` must be the pointer the host passed into a plug-in callback.
unsafe extern "C" fn fill_rect(data: *mut c_void, x: f32, y: f32, w: f32, h: f32, color: abi::Color) {
    let d = unsafe { &*(data as *const HostData) };
    unsafe { (*d.canvas).fill_rect(x + d.ox, y + d.oy, w, h, rgba(color)) };
}

/// # Safety
/// `data` must be the pointer the host passed into a plug-in callback.
unsafe extern "C" fn fill_round_rect(
    data: *mut c_void,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: abi::Color,
) {
    let d = unsafe { &*(data as *const HostData) };
    unsafe { (*d.canvas).fill_round_rect(x + d.ox, y + d.oy, w, h, r, rgba(color)) };
}

/// # Safety
/// `data` must be the pointer the host passed into a plug-in callback, and
/// `text` must point at `len` readable UTF-8 bytes.
unsafe extern "C" fn text(data: *mut c_void, x: f32, baseline: f32, px: f32, color: abi::Color, text: *const u8, len: usize) {
    let d = unsafe { &*(data as *const HostData) };
    let bytes = unsafe { std::slice::from_raw_parts(text, len) };
    let Ok(s) = std::str::from_utf8(bytes) else { return };
    unsafe { (*d.canvas).text(&(*d.fonts).body, s, x + d.ox, baseline + d.oy, px, rgba(color), None) };
}

/// # Safety
/// `data` must be the pointer the host passed into a plug-in callback, and
/// `text` must point at `len` readable UTF-8 bytes.
unsafe extern "C" fn text_width(data: *mut c_void, px: f32, text: *const u8, len: usize) -> f32 {
    let d = unsafe { &*(data as *const HostData) };
    let bytes = unsafe { std::slice::from_raw_parts(text, len) };
    let Ok(s) = std::str::from_utf8(bytes) else { return 0.0 };
    unsafe { (*d.canvas).text_width(&(*d.fonts).body, s, px) }
}

extern "C" fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// # Safety
/// `url` must point at `url_len` readable UTF-8 bytes.
unsafe extern "C" fn http_get(url: *const u8, url_len: usize) -> i32 {
    if url.is_null() || url_len == 0 {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(url, url_len) };
    let Ok(asked) = std::str::from_utf8(bytes) else { return 0 };
    plugin_net::get(asked)
}

/// # Safety
/// `buf` must point at `cap` writable bytes.
unsafe extern "C" fn http_poll(id: i32, buf: *mut u8, cap: usize) -> i32 {
    if buf.is_null() || cap == 0 {
        return -3;
    }
    let out = unsafe { std::slice::from_raw_parts_mut(buf, cap) };
    plugin_net::poll(id, out)
}

static HOST: HostApi = HostApi {
    version: ABI_VERSION,
    fill_rect,
    fill_round_rect,
    text,
    text_width,
    now,
    http_get,
    http_poll,
};

/// A loaded library and the one instance made from it.
struct Active {
    handle: *mut c_void,
    exports: *const PluginExports,
    instance: *mut c_void,
    /// A copy made where the linker may map executable pages, when shared
    /// storage is mounted `noexec`.
    temp: Option<PathBuf>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    static ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn dlerror_text() -> String {
    let p = unsafe { dlerror() };
    if p.is_null() {
        "the loader gave no reason".into()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

fn hash(path: &str) -> u64 {
    path.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// A place under `/data` where the linker can map the library when
/// `/sdcard` cannot be mapped executable.
fn copy_to_data(path: &Path) -> Result<PathBuf, String> {
    let at = PathBuf::from("/data/local/tmp").join(format!("skyward-plugin-{:016x}.so", hash(&path.to_string_lossy())));
    fs::create_dir_all("/data/local/tmp").map_err(|e| e.to_string())?;
    fs::copy(path, &at).map_err(|e| e.to_string())?;
    fs::set_permissions(&at, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    Ok(at)
}

/// Open `path`, find the entry table and make one instance. A failure
/// leaves nothing loaded and says why in the returned text.
pub fn load(path: &Path) -> Result<(), String> {
    unload();
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| "a plug-in path holds a NUL byte".to_string())?;
    let mut handle = unsafe { dlopen(name.as_ptr(), RTLD_NOW) };
    let mut temp = None;
    if handle.is_null() {
        let reason = dlerror_text();
        let copied = copy_to_data(path).map_err(|e| format!("{reason}; a copy could not be made: {e}"))?;
        let at = CString::new(copied.as_os_str().as_bytes()).map_err(|_| "a plug-in path holds a NUL byte".to_string())?;
        handle = unsafe { dlopen(at.as_ptr(), RTLD_NOW) };
        if handle.is_null() {
            let reason = dlerror_text();
            let _ = fs::remove_file(&copied);
            return Err(reason);
        }
        temp = Some(copied);
    }
    let symbol = CString::new(ENTRY_SYMBOL).expect("the entry symbol has no NUL");
    let found = unsafe { dlsym(handle, symbol.as_ptr()) };
    if found.is_null() {
        unsafe { dlclose(handle) };
        if let Some(at) = temp {
            let _ = fs::remove_file(at);
        }
        return Err(format!("{} has no {ENTRY_SYMBOL}", path.display()));
    }
    let entry: abi::EntryFn = unsafe { std::mem::transmute(found) };
    let exports = unsafe { entry() };
    if exports.is_null() {
        unsafe { dlclose(handle) };
        if let Some(at) = temp {
            let _ = fs::remove_file(at);
        }
        return Err(format!("{} gave no plug-in table", path.display()));
    }
    let version = unsafe { (*exports).version };
    if version != ABI_VERSION {
        unsafe { dlclose(handle) };
        if let Some(at) = temp {
            let _ = fs::remove_file(at);
        }
        return Err(format!("plug-in speaks ABI {version}, the recovery speaks {ABI_VERSION}"));
    }
    let instance = unsafe { ((*exports).create)(&HOST) };
    if instance.is_null() {
        unsafe { dlclose(handle) };
        if let Some(at) = temp {
            let _ = fs::remove_file(at);
        }
        return Err(format!("{} could not be started", path.display()));
    }
    ACTIVE.with(|a| {
        *a.borrow_mut() = Some(Active { handle, exports, instance, temp });
    });
    ERROR.with(|e| *e.borrow_mut() = None);
    Ok(())
}

/// Destroy the instance, unmap the library and remove a temporary copy.
pub fn unload() {
    plugin_net::clear();
    let taken = ACTIVE.with(|a| a.borrow_mut().take());
    if let Some(active) = taken {
        unsafe {
            ((*active.exports).destroy)(active.instance);
            dlclose(active.handle);
        }
        if let Some(at) = active.temp {
            let _ = fs::remove_file(at);
        }
    }
}

/// Whether a plug-in library is loaded.
pub fn is_active() -> bool {
    ACTIVE.with(|a| a.borrow().is_some())
}

/// Why the last load failed, if it did.
pub fn error() -> Option<String> {
    ERROR.with(|e| e.borrow().clone())
}

/// Draw the active plug-in into `canvas`, with its origin at `(ox, oy)`
/// and a viewport `w` by `h`. Returns whether it drew anything.
pub fn draw(canvas: &mut Canvas, fonts: &Fonts, ox: f32, oy: f32, w: u32, h: u32) -> bool {
    let exports = ACTIVE.with(|a| a.borrow().as_ref().map(|active| active.exports));
    let Some(exports) = exports else { return false };
    let instance = ACTIVE.with(|a| a.borrow().as_ref().map(|active| active.instance));
    let Some(instance) = instance else { return false };
    let mut data = HostData { canvas, fonts, ox, oy };
    unsafe { ((*exports).render)(instance, &mut data as *mut HostData as *mut c_void, w, h) };
    true
}

/// Give a finger to the plug-in. Returns true when it used the event.
pub fn touch(event: TouchEvent) -> bool {
    let pair = ACTIVE.with(|a| a.borrow().as_ref().map(|active| (active.exports, active.instance)));
    let Some((exports, instance)) = pair else { return false };
    unsafe { ((*exports).touch)(instance, event) != 0 }
}

/// Give a key to the plug-in. Returns true when it used the key.
pub fn key(key: u32) -> bool {
    let pair = ACTIVE.with(|a| a.borrow().as_ref().map(|active| (active.exports, active.instance)));
    let Some((exports, instance)) = pair else { return false };
    unsafe { ((*exports).key)(instance, key) != 0 }
}
