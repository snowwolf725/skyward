//! One plug-in's own process.
//!
//! The recovery starts this as a hidden subcommand with the plug-in library
//! on stdin/stdout. This process owns nothing but the plug-in instance: the
//! display, the touchscreen, the sockets and the files stay with the parent.
//! Every `HostApi` call is a message asking the parent to do the work.

use anyhow::{Context, Result};
use skyward_plugin::abi::{
    self, DirEntry, EntryFn, FileStat, HostApi, PluginExports, TouchEvent, ABI_VERSION, ENTRY_SYMBOL, IMAGE_BAD, IMAGE_IO,
    IMAGE_OK, LOCALE_ERROR, LOCALE_TOO_LONG,
};
use skyward_plugin::ipc::{self, BinaryMeta, FromChild, ToChild, MAX_BITMAP_BYTES};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{self, BufReader, BufWriter};
use std::os::raw::c_void;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

struct Io {
    input: BufReader<io::Stdin>,
    output: BufWriter<io::Stdout>,
}

thread_local! {
    static IO: RefCell<Io> = RefCell::new(Io {
        input: BufReader::new(io::stdin()),
        output: BufWriter::new(io::stdout()),
    });
    /// Answers that arrived while a callback waited for its own reply.
    static WAITING: RefCell<VecDeque<ToChild>> = const { RefCell::new(VecDeque::new()) };
    static NEXT_REQ: Cell<u32> = const { Cell::new(1) };
}

fn send(msg: FromChild) {
    if let Err(why) = IO.with(|cell| ipc::write(&mut cell.borrow_mut().output, &msg)) {
        eprintln!("plug-in cannot answer the recovery: {why}");
    }
}

/// Send a decoded bitmap in a binary frame. Unlike `send`, this reports
/// whether the write succeeded so the C callback can return an error code.
fn send_bitmap(meta: &BinaryMeta, pixels: &[u8]) -> bool {
    IO.with(|cell| ipc::write_bitmap(&mut cell.borrow_mut().output, meta, pixels).is_ok())
}

fn next_message() -> io::Result<Option<ToChild>> {
    if let Some(msg) = WAITING.with(|w| w.borrow_mut().pop_front()) {
        return Ok(Some(msg));
    }
    IO.with(|cell| ipc::read(&mut cell.borrow_mut().input))
}

/// Send a request and wait for the matching answer. Other messages that
/// arrive first are kept for the main loop rather than lost.
fn ask(out: FromChild, matching: impl Fn(&ToChild) -> bool) -> Option<ToChild> {
    send(out);
    // Look for the answer among messages parked by an earlier request. If
    // none matches, read the channel directly: asking `next_message` again
    // would hand back the same parked frames forever and never get to the
    // answer waiting in the socket.
    if let Some(at) = WAITING.with(|w| w.borrow().iter().position(&matching)) {
        return WAITING.with(|w| w.borrow_mut().remove(at));
    }
    loop {
        let msg = IO.with(|cell| ipc::read(&mut cell.borrow_mut().input)).ok()??;
        if matching(&msg) {
            return Some(msg);
        }
        WAITING.with(|w| w.borrow_mut().push_back(msg));
    }
}

fn req() -> u32 {
    NEXT_REQ.with(|n| {
        let id = n.get();
        n.set(if id == u32::MAX { 1 } else { id + 1 });
        id
    })
}

/// # Safety
/// The recovery owns the canvas; this stub only names the rectangle to fill.
unsafe extern "C" fn fill_rect(_data: *mut c_void, x: f32, y: f32, w: f32, h: f32, color: abi::Color) {
    let _ = std::panic::catch_unwind(|| {
        send(FromChild::FillRect { x, y, w, h, color });
    });
}

/// # Safety
/// The recovery owns the canvas; this stub only names the shape to fill.
unsafe extern "C" fn fill_round_rect(
    _data: *mut c_void,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: abi::Color,
) {
    let _ = std::panic::catch_unwind(|| {
        send(FromChild::FillRoundRect { x, y, w, h, r, color });
    });
}

/// # Safety
/// `text` must point at `len` readable UTF-8 bytes.
unsafe extern "C" fn text(
    _data: *mut c_void,
    x: f32,
    baseline: f32,
    px: f32,
    color: abi::Color,
    text: *const u8,
    len: usize,
) {
    let _ = std::panic::catch_unwind(|| {
        if text.is_null() {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(text, len) };
        let Ok(words) = std::str::from_utf8(bytes) else { return };
        send(FromChild::Text { x, baseline, px, color, text: words.to_string() });
    });
}

/// # Safety
/// `text` must point at `len` readable UTF-8 bytes.
unsafe extern "C" fn text_width(_data: *mut c_void, px: f32, text: *const u8, len: usize) -> f32 {
    std::panic::catch_unwind(|| {
        if text.is_null() {
            return 0.0;
        }
        let bytes = unsafe { std::slice::from_raw_parts(text, len) };
        let Ok(words) = std::str::from_utf8(bytes) else { return 0.0 };
        let id = req();
        let answer = ask(
            FromChild::TextWidthReq { req: id, px, text: words.to_string() },
            |msg| matches!(msg, ToChild::TextWidth { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::TextWidth { width, .. }) => width,
            _ => 0.0,
        }
    })
    .unwrap_or(0.0)
}

/// # Safety
/// `path` must point at `len` UTF-8 bytes.
unsafe extern "C" fn file_open(
    _data: *mut c_void,
    path: *const u8,
    len: usize,
    flags: u32,
) -> abi::FileHandle {
    std::panic::catch_unwind(|| {
        if path.is_null() || len == 0 {
            return abi::FILE_DENIED;
        }
        let bytes = unsafe { std::slice::from_raw_parts(path, len) };
        let id = req();
        let answer = ask(
            FromChild::FileOpenReq { req: id, path: bytes.to_vec(), flags },
            |msg| matches!(msg, ToChild::FileOpen { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::FileOpen { handle, .. }) => handle,
            _ => abi::FILE_IO,
        }
    })
    .unwrap_or(abi::FILE_IO)
}

/// # Safety
/// `buf` must point at `cap` writable bytes when `cap` is not zero.
unsafe extern "C" fn file_read(
    _data: *mut c_void,
    handle: abi::FileHandle,
    buf: *mut u8,
    cap: usize,
) -> i64 {
    std::panic::catch_unwind(|| {
        if buf.is_null() && cap > 0 {
            return abi::FILE_IO;
        }
        let id = req();
        let answer = ask(
            FromChild::FileReadReq { req: id, handle, cap },
            |msg| matches!(msg, ToChild::FileRead { req, .. } if *req == id),
        );
        let Some(ToChild::FileRead { code, buf: bytes, .. }) = answer else { return abi::FILE_IO };
        if code > 0 && cap > 0 {
            let out = unsafe { std::slice::from_raw_parts_mut(buf, cap) };
            let n = (code as usize).min(cap).min(bytes.len());
            out[..n].copy_from_slice(&bytes[..n]);
        }
        code
    })
    .unwrap_or(abi::FILE_IO)
}

/// # Safety
/// `buf` must point at `len` readable bytes when `len` is not zero.
unsafe extern "C" fn file_write(
    _data: *mut c_void,
    handle: abi::FileHandle,
    buf: *const u8,
    len: usize,
) -> i64 {
    std::panic::catch_unwind(|| {
        if buf.is_null() && len > 0 {
            return abi::FILE_IO;
        }
        let bytes = if len == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(buf, len) }.to_vec() };
        let id = req();
        let answer = ask(
            FromChild::FileWriteReq { req: id, handle, buf: bytes },
            |msg| matches!(msg, ToChild::FileWrite { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::FileWrite { n, .. }) => n,
            _ => abi::FILE_IO,
        }
    })
    .unwrap_or(abi::FILE_IO)
}

extern "C" fn file_seek(
    _data: *mut c_void,
    handle: abi::FileHandle,
    offset: i64,
    whence: u8,
) -> i64 {
    std::panic::catch_unwind(|| {
        let id = req();
        let answer = ask(
            FromChild::FileSeekReq { req: id, handle, offset, whence },
            |msg| matches!(msg, ToChild::FileSeek { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::FileSeek { pos, .. }) => pos,
            _ => abi::FILE_IO,
        }
    })
    .unwrap_or(abi::FILE_IO)
}

extern "C" fn file_close(_data: *mut c_void, handle: abi::FileHandle) -> i32 {
    std::panic::catch_unwind(|| {
        let id = req();
        let answer = ask(
            FromChild::FileCloseReq { req: id, handle },
            |msg| matches!(msg, ToChild::FileClose { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::FileClose { code, .. }) => code,
            _ => abi::FILE_IO as i32,
        }
    })
    .unwrap_or(abi::FILE_IO as i32)
}

/// # Safety
/// `path` must point at `len` UTF-8 bytes.
unsafe extern "C" fn file_remove(_data: *mut c_void, path: *const u8, len: usize) -> i32 {
    std::panic::catch_unwind(|| {
        if path.is_null() || len == 0 {
            return abi::FILE_DENIED as i32;
        }
        let bytes = unsafe { std::slice::from_raw_parts(path, len) };
        let id = req();
        let answer = ask(
            FromChild::FileRemoveReq { req: id, path: bytes.to_vec() },
            |msg| matches!(msg, ToChild::FileRemove { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::FileRemove { code, .. }) => code,
            _ => abi::FILE_IO as i32,
        }
    })
    .unwrap_or(abi::FILE_IO as i32)
}

/// # Safety
/// `url` must point at `url_len` readable UTF-8 bytes.
unsafe extern "C" fn http_get(url: *const u8, url_len: usize) -> i32 {
    std::panic::catch_unwind(|| {
        if url.is_null() || url_len == 0 {
            return 0;
        }
        let bytes = unsafe { std::slice::from_raw_parts(url, url_len) };
        let Ok(asked) = std::str::from_utf8(bytes) else { return 0 };
        let id = req();
        let answer = ask(
            FromChild::HttpGetReq { req: id, url: asked.to_string() },
            |msg| matches!(msg, ToChild::HttpGet { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::HttpGet { id, .. }) => id,
            _ => 0,
        }
    })
    .unwrap_or(0)
}

/// # Safety
/// `buf` must point at `cap` writable bytes.
unsafe extern "C" fn http_poll(id: i32, buf: *mut u8, cap: usize) -> i32 {
    std::panic::catch_unwind(|| {
        if buf.is_null() || cap == 0 {
            return -3;
        }
        let req_id = req();
        let answer = ask(
            FromChild::HttpPollReq { req: req_id, id, cap },
            |msg| matches!(msg, ToChild::HttpPoll { req, .. } if *req == req_id),
        );
        let Some(ToChild::HttpPoll { code, buf: bytes, .. }) = answer else { return -3 };
        let out = unsafe { std::slice::from_raw_parts_mut(buf, cap) };
        let n = bytes.len().min(cap);
        out[..n].copy_from_slice(&bytes[..n]);
        code
    })
    .unwrap_or(-3)
}

/// # Safety
/// `path` must point at `len` readable bytes.
unsafe extern "C" fn dir_open(_data: *mut c_void, path: *const u8, len: usize) -> abi::DirHandle {
    std::panic::catch_unwind(|| {
        if path.is_null() || len == 0 {
            return abi::FILE_DENIED;
        }
        let bytes = unsafe { std::slice::from_raw_parts(path, len) };
        let id = req();
        let answer = ask(
            FromChild::DirOpenReq { req: id, path: bytes.to_vec() },
            |msg| matches!(msg, ToChild::DirOpen { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::DirOpen { handle, .. }) => handle,
            _ => abi::FILE_IO,
        }
    })
    .unwrap_or(abi::FILE_IO)
}

/// # Safety
/// `entry` and `name` must be writable; `name` must hold `name_cap` bytes.
unsafe extern "C" fn dir_next(
    _data: *mut c_void,
    handle: abi::DirHandle,
    entry: *mut DirEntry,
    name: *mut u8,
    name_cap: usize,
) -> i64 {
    std::panic::catch_unwind(|| {
        if entry.is_null() || name.is_null() {
            return abi::FILE_BAD_ARG;
        }
        let id = req();
        let answer = ask(
            FromChild::DirNextReq { req: id, handle, name_cap },
            |msg| matches!(msg, ToChild::DirNext { req, .. } if *req == id),
        );
        let Some(ToChild::DirNext { status, kind, name_len, name: bytes, size, modified, .. }) = answer else {
            return abi::FILE_IO;
        };
        let mut filled = DirEntry::default();
        filled.kind = kind;
        filled.name_len = name_len;
        filled.size = size;
        filled.modified = modified;
        unsafe { std::ptr::write(entry, filled) };
        if status == 1 {
            let n = bytes.len().min(name_cap);
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), name, n) };
        }
        status
    })
    .unwrap_or(abi::FILE_IO)
}

extern "C" fn dir_close(_data: *mut c_void, handle: abi::DirHandle) -> i32 {
    std::panic::catch_unwind(|| {
        let id = req();
        let answer = ask(
            FromChild::DirCloseReq { req: id, handle },
            |msg| matches!(msg, ToChild::DirClose { req, .. } if *req == id),
        );
        match answer {
            Some(ToChild::DirClose { code, .. }) => code,
            _ => abi::FILE_IO as i32,
        }
    })
    .unwrap_or(abi::FILE_IO as i32)
}

/// # Safety
/// `path` must point at `len` readable bytes; `info` must be writable.
unsafe extern "C" fn stat(_data: *mut c_void, path: *const u8, len: usize, info: *mut FileStat) -> i32 {
    std::panic::catch_unwind(|| {
        if path.is_null() || len == 0 || info.is_null() {
            return abi::FILE_BAD_ARG as i32;
        }
        let bytes = unsafe { std::slice::from_raw_parts(path, len) };
        let id = req();
        let answer = ask(
            FromChild::StatReq { req: id, path: bytes.to_vec() },
            |msg| matches!(msg, ToChild::Stat { req, .. } if *req == id),
        );
        let Some(ToChild::Stat { status, kind, size, modified, .. }) = answer else {
            return abi::FILE_IO as i32;
        };
        let mut filled = FileStat::default();
        filled.kind = kind;
        filled.size = size;
        filled.modified = modified;
        unsafe { std::ptr::write(info, filled) };
        status
    })
    .unwrap_or(abi::FILE_IO as i32)
}

/// # Safety
/// `rgba` must point at `len` readable bytes when `len` is not zero, and
/// `len` must be `src_w * src_h * 4`.
unsafe extern "C" fn bitmap_draw(
    _data: *mut c_void,
    x: f32,
    y: f32,
    w: u32,
    h: u32,
    src_w: u32,
    src_h: u32,
    rgba: *const u8,
    len: usize,
) -> i32 {
    std::panic::catch_unwind(|| {
        if rgba.is_null() || w == 0 || h == 0 || len == 0 || len > MAX_BITMAP_BYTES {
            return IMAGE_BAD;
        }
        let expected = (src_w as usize)
            .checked_mul(src_h as usize)
            .and_then(|pixels| pixels.checked_mul(4));
        if expected != Some(len) {
            return IMAGE_BAD;
        }
        let pixels = unsafe { std::slice::from_raw_parts(rgba, len) };
        let meta = BinaryMeta::BitmapDraw { req: req(), x, y, w, h, src_w, src_h, len: len as u64 };
        if send_bitmap(&meta, pixels) { IMAGE_OK } else { IMAGE_IO }
    })
    .unwrap_or(IMAGE_BAD)
}

/// # Safety
/// `buf` must point at `cap` writable bytes when `cap` is not zero.
unsafe extern "C" fn locale(_data: *mut c_void, buf: *mut u8, cap: usize) -> i32 {
    std::panic::catch_unwind(|| {
        let id = req();
        let answer = ask(
            FromChild::LocaleReq { req: id, cap },
            |msg| matches!(msg, ToChild::Locale { req, .. } if *req == id),
        );
        let Some(ToChild::Locale { text, .. }) = answer else { return LOCALE_ERROR };
        let bytes = text.as_bytes();
        if cap == 0 {
            return i32::try_from(bytes.len()).unwrap_or(LOCALE_ERROR);
        }
        if buf.is_null() {
            return LOCALE_ERROR;
        }
        if bytes.len() > cap {
            return LOCALE_TOO_LONG;
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len()) };
        bytes.len() as i32
    })
    .unwrap_or(LOCALE_ERROR)
}

static HOST: HostApi = HostApi {
    version: ABI_VERSION,
    fill_rect,
    fill_round_rect,
    text,
    text_width,
    http_get,
    http_poll,
    file_open,
    file_read,
    file_write,
    file_seek,
    file_close,
    file_remove,
    dir_open,
    dir_next,
    dir_close,
    stat,
    bitmap_draw,
    locale,
};

fn dlerror_text() -> String {
    let p = unsafe { libc::dlerror() };
    if p.is_null() {
        "the loader gave no reason".into()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// Copy the whole folder, not just the payload: a plug-in may load helper
/// libraries or read assets that sit beside it. A stale copy left by a
/// crash is removed first.
fn copy_plugin_dir(plugin_dir: &Path) -> Result<PathBuf, String> {
    let at = skyward_plugin::runtime_dir(plugin_dir)?;
    let _ = fs::remove_dir_all(&at);
    skyward_plugin::copy_tree(plugin_dir, &at)?;
    Ok(at)
}

/// The mapped library and, when the installed folder could not execute it,
/// the private copy it came from. Dropping this removes both.
struct Library {
    handle: *mut c_void,
    temp: Option<PathBuf>,
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self.handle) };
        if let Some(at) = &self.temp {
            let _ = fs::remove_dir_all(at);
        }
    }
}

struct Loaded {
    // Fields drop in order: destroy the instance before the library goes
    // away, and remove the private copy only after `dlclose`.
    exports: *const PluginExports,
    instance: *mut c_void,
    _library: Library,
}

impl Drop for Loaded {
    fn drop(&mut self) {
        if !self.instance.is_null() {
            unsafe { ((*self.exports).destroy)(self.instance) };
        }
    }
}

/// Try the installed payload first; only a failed load pays for a copy.
fn open_library(path: &Path) -> Result<Library, String> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| "a plug-in path holds a NUL byte".to_string())?;
    let mut handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
    let mut temp = None;
    if handle.is_null() {
        let reason = dlerror_text();
        let dir = path.parent().ok_or_else(|| "a plug-in has no folder".to_string())?;
        let copied = copy_plugin_dir(dir).map_err(|e| format!("{reason}; the folder could not be copied: {e}"))?;
        let payload = path.file_name().ok_or_else(|| "a plug-in has no payload name".to_string())?;
        let at = copied.join(payload);
        if !at.is_file() {
            let _ = fs::remove_dir_all(&copied);
            return Err(format!("the copy has no payload at {}", at.display()));
        }
        let at_name = CString::new(at.as_os_str().as_bytes())
            .map_err(|_| "a plug-in path holds a NUL byte".to_string())?;
        handle = unsafe { libc::dlopen(at_name.as_ptr(), libc::RTLD_NOW) };
        if handle.is_null() {
            let why = dlerror_text();
            let _ = fs::remove_dir_all(&copied);
            return Err(format!("{reason}; the copy at {} could not be loaded: {why}", at.display()));
        }
        temp = Some(copied);
    }
    Ok(Library { handle, temp })
}

fn load(path: &Path) -> Result<Loaded, String> {
    let library = open_library(path)?;
    let symbol = CString::new(ENTRY_SYMBOL).expect("the entry symbol has no NUL");
    let found = unsafe { libc::dlsym(library.handle, symbol.as_ptr()) };
    if found.is_null() {
        return Err(format!("{} has no {ENTRY_SYMBOL}", path.display()));
    }
    let entry: EntryFn = unsafe { std::mem::transmute(found) };
    let exports = unsafe { entry() };
    if exports.is_null() {
        return Err(format!("{} gave no plug-in table", path.display()));
    }
    let version = unsafe { (*exports).version };
    if version != ABI_VERSION {
        return Err(format!("plug-in speaks ABI {version}, the recovery speaks {ABI_VERSION}"));
    }
    let instance = unsafe { ((*exports).create)(&HOST) };
    if instance.is_null() {
        return Err(format!("{} could not be started", path.display()));
    }
    Ok(Loaded { exports, instance, _library: library })
}

/// Run one plug-in until the recovery closes the channel or kills us.
pub fn run(plugin: &str) -> Result<()> {
    let path = Path::new(plugin);
    let loaded = match load(path) {
        Ok(loaded) => loaded,
        Err(why) => {
            send(FromChild::Failed { why });
            return Ok(());
        }
    };
    send(FromChild::Ready);

    loop {
        let Some(msg) = next_message().context("read the recovery's channel")? else { break };
        match msg {
            ToChild::Frame { id, w, h } => {
                // The callbacks use the request's own state; this host has
                // no canvas pointer to hand them.
                unsafe { ((*loaded.exports).render)(loaded.instance, std::ptr::null_mut(), w, h) };
                send(FromChild::FrameDone { id });
            }
            ToChild::Touch { kind, finger, count, x, y } => {
                let event = TouchEvent::new(kind, finger, count, x, y);
                let consumed = unsafe { ((*loaded.exports).touch)(loaded.instance, event) != 0 };
                send(FromChild::TouchRes { consumed });
            }
            ToChild::TouchFrame { points } => {
                // One answer for the whole report: the plug-in sees every
                // finger before it draws the frame that follows.
                let mut consumed = false;
                for point in points {
                    let event = TouchEvent::new(point.kind, point.finger, point.count, point.x, point.y);
                    consumed |= unsafe { ((*loaded.exports).touch)(loaded.instance, event) != 0 };
                }
                send(FromChild::TouchRes { consumed });
            }
            ToChild::Key { code } => {
                let consumed = unsafe { ((*loaded.exports).key)(loaded.instance, code) != 0 };
                send(FromChild::KeyRes { consumed });
            }
            ToChild::TextWidth { .. }
            | ToChild::HttpGet { .. }
            | ToChild::HttpPoll { .. }
            | ToChild::FileOpen { .. }
            | ToChild::FileRead { .. }
            | ToChild::FileWrite { .. }
            | ToChild::FileSeek { .. }
            | ToChild::FileClose { .. }
            | ToChild::FileRemove { .. }
            | ToChild::DirOpen { .. }
            | ToChild::DirNext { .. }
            | ToChild::DirClose { .. }
            | ToChild::Stat { .. }
            | ToChild::Locale { .. } => {
                // An answer whose request already ended. Nothing to do.
            }
            ToChild::Shutdown => break,
        }
    }
    Ok(())
}
