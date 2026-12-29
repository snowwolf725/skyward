//! One plug-in, one process.
//!
//! The recovery keeps `/dev/dri/card0`, `/dev/input/event*` and every
//! socket. A plug-in runs in its own process with only a channel to this
//! module: it asks for rectangles, text, input and HTTP through messages,
//! and this module draws what it asks for inside its rectangle. A plug-in
//! that crashes or hangs cannot take the recovery with it.

use crate::canvas::Canvas;
use crate::color::Rgba;
use crate::font::Fonts;
use crate::plugin_net;
use skyward_plugin::abi::{self, DirHandle, FileHandle, TouchEvent};
use skyward_plugin::ipc::{self, FromChild, ToChild, TouchPoint, MAX_BITMAP_BYTES};
use skyward_plugin::{Capabilities, CAP_STORAGE};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions, ReadDir};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// How long the child has to load its library and answer Ready.
const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a touch or key waits for the plug-in to say whether it used it.
const REPLY_TIMEOUT: Duration = Duration::from_millis(50);
/// A plug-in that has not answered for this long is stopped.
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);

struct Active {
    child: Child,
    /// The recovery writes to the child's stdin.
    input: BufWriter<UnixStream>,
    /// The child's stdout, read without blocking the UI loop.
    output: BufReader<UnixStream>,
    caps: Capabilities,
    /// Where file requests start: `/` with `storage`, else the plug-in folder.
    file_root: PathBuf,
    /// The locale the user chose when this plug-in started, as a
    /// `localizations` key for the child to read through `HostApi::locale`.
    locale: String,
    /// Files opened for the plug-in, keyed by the opaque handles we gave it.
    files: HashMap<FileHandle, File>,
    next_handle: FileHandle,
    /// Open directories, keyed by the opaque handles given to the plug-in.
    dirs: HashMap<DirHandle, ReadDir>,
    next_dir_handle: DirHandle,
    /// Incremental IPC reader; keeps partial JSON or bitmap frames across
    /// polls of the non-blocking channel.
    decoder: ipc::Decoder,
    /// Messages that need the canvas or a caller's answer, kept until then.
    pending: VecDeque<FromChild>,
    last_reply: Instant,
    frame: u32,
    /// A frame was sent and its `FrameDone` has not come back yet.
    frame_in_flight: bool,
    /// The plug-in's current frame, retained while the UI loop repaints the
    /// rest of the page before the child has produced its next full frame.
    surface: Option<Canvas>,
    surface_size: (u32, u32),
    dead: bool,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    static ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    static WARNINGS: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

fn set_error(why: impl Into<String>) {
    let why = why.into();
    let _ = skyward_sys::kmsg(&format!("plug-in runtime: {why}"));
    ERROR.with(|e| {
        if e.borrow().is_none() {
            *e.borrow_mut() = Some(why);
        }
    });
}

/// Where a plug-in's rectangle starts. The large page title is not drawn on
/// its runtime page, so the content rises to just below the bar that still
/// holds the back arrow; touches use this same origin.
pub fn content_top(t: &crate::theme::Theme) -> f32 {
    crate::widgets::bar_bottom(t) + t.m.dp(12.0)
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

/// Where a plug-in's file calls are allowed to start.
fn file_root(caps: &Capabilities, dir: &Path) -> PathBuf {
    if caps.has(CAP_STORAGE) {
        PathBuf::from("/")
    } else {
        dir.to_path_buf()
    }
}

/// Turn a plug-in's UTF-8 path into a host path inside `root`.
///
/// Absolute paths are refused for a scoped plug-in, `..` is refused for
/// everyone, and symlinks may not lead out of the root. A path that does
/// not exist yet is resolved through its parent, so creation cannot follow
/// a symlink at the final component either.
fn resolve_path(root: &Path, raw: &[u8]) -> Result<PathBuf, i64> {
    let text = std::str::from_utf8(raw).map_err(|_| abi::FILE_DENIED)?;
    if text.contains('\0') {
        return Err(abi::FILE_DENIED);
    }
    let asked = Path::new(text);
    if asked.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(abi::FILE_DENIED);
    }
    if asked.is_absolute() && root != Path::new("/") {
        return Err(abi::FILE_DENIED);
    }

    let joined = if asked.is_absolute() { asked.to_path_buf() } else { root.join(asked) };
    let candidate: PathBuf = joined.components().collect();
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

    if let Ok(canon) = fs::canonicalize(&candidate) {
        return if canon.starts_with(&canon_root) { Ok(canon) } else { Err(abi::FILE_DENIED) };
    }

    let parent = candidate.parent().unwrap_or(root);
    let canon_parent = fs::canonicalize(parent).map_err(|_| abi::FILE_IO)?;
    if !canon_parent.starts_with(&canon_root) {
        return Err(abi::FILE_DENIED);
    }
    let name = candidate.file_name().ok_or(abi::FILE_DENIED)?;
    let final_path = canon_parent.join(name);
    if fs::symlink_metadata(&final_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(abi::FILE_DENIED);
    }
    Ok(final_path)
}

fn open_file(root: &Path, raw: &[u8], flags: u32) -> Result<File, i64> {
    let read = flags & abi::FILE_READ != 0;
    let write = flags & abi::FILE_WRITE != 0;
    if !read && !write {
        return Err(abi::FILE_DENIED);
    }
    let path = resolve_path(root, raw)?;
    OpenOptions::new()
        .read(read)
        .write(write)
        .append(flags & abi::FILE_APPEND != 0)
        .create(flags & abi::FILE_CREATE != 0)
        .truncate(flags & abi::FILE_TRUNCATE != 0)
        .open(path)
        .map_err(|_| abi::FILE_IO)
}

fn kind_of(meta: &fs::Metadata) -> u8 {
    if meta.is_file() {
        abi::KIND_FILE
    } else if meta.is_dir() {
        abi::KIND_DIR
    } else {
        abi::KIND_OTHER
    }
}

fn modified_of(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_secs()).ok())
        .unwrap_or(-1)
}

/// Answer directory and stat requests. Like file requests, these never need
/// the canvas and are handled inside `pump`.
fn answer_dir(a: &mut Active, msg: FromChild) {
    let root = a.file_root.clone();
    match msg {
        FromChild::DirOpenReq { req, path } => {
            let handle = match resolve_path(&root, &path).and_then(|dir| fs::read_dir(dir).map_err(|_| abi::FILE_IO)) {
                Ok(iter) => {
                    let id = a.next_dir_handle;
                    a.next_dir_handle = a.next_dir_handle.wrapping_add(1).max(1);
                    a.dirs.insert(id, iter);
                    id
                }
                Err(code) => code,
            };
            let _ = send(a, ToChild::DirOpen { req, handle });
        }
        FromChild::DirNextReq { req, handle, name_cap } => {
            let (status, kind, name_len, name, size, modified) = match a.dirs.get_mut(&handle) {
                None => (abi::FILE_BAD_HANDLE, 0, 0, Vec::new(), 0, -1),
                Some(iter) => match iter.next() {
                    None => (0, 0, 0, Vec::new(), 0, -1),
                    Some(Err(_)) => (abi::FILE_IO, 0, 0, Vec::new(), 0, -1),
                    Some(Ok(entry)) => {
                        let file_name = entry.file_name();
                        let raw = file_name.as_os_str().as_bytes();
                        let meta = entry.metadata().ok();
                        let kind = entry
                            .file_type()
                            .map(|kind| {
                                if kind.is_file() {
                                    abi::KIND_FILE
                                } else if kind.is_dir() {
                                    abi::KIND_DIR
                                } else {
                                    abi::KIND_OTHER
                                }
                            })
                            .unwrap_or(abi::KIND_OTHER);
                        let name_len = u32::try_from(raw.len()).unwrap_or(u32::MAX);
                        if raw.len() > name_cap {
                            (abi::FILE_NAME_TOO_LONG, kind, name_len, Vec::new(), 0, -1)
                        } else {
                            let (size, modified) = meta
                                .as_ref()
                                .map(|m| (m.len(), modified_of(m)))
                                .unwrap_or((0, -1));
                            (1, kind, name_len, raw.to_vec(), size, modified)
                        }
                    }
                },
            };
            let _ = send(a, ToChild::DirNext { req, status, kind, name_len, name, size, modified });
        }
        FromChild::DirCloseReq { req, handle } => {
            let code = if a.dirs.remove(&handle).is_some() { 0 } else { abi::FILE_BAD_HANDLE as i32 };
            let _ = send(a, ToChild::DirClose { req, code });
        }
        FromChild::StatReq { req, path } => {
            let filled = resolve_path(&root, &path)
                .and_then(|p| fs::metadata(p).map_err(|_| abi::FILE_IO))
                .ok();
            let (status, kind, size, modified) = match filled {
                Some(meta) => (0, kind_of(&meta), meta.len(), modified_of(&meta)),
                None => (abi::FILE_IO as i32, 0, 0, -1),
            };
            let _ = send(a, ToChild::Stat { req, status, kind, size, modified });
        }
        _ => return,
    }
    a.last_reply = Instant::now();
}

struct Bitmap {
    x: f32,
    y: f32,
    w: u32,
    h: u32,
    src_w: u32,
    src_h: u32,
    pixels: Vec<u8>,
}

/// Copy decoded RGBA8 pixels into a layer, scaling to the plug-in's wanted
/// size, then composite it at the requested position. Nearest-neighbour is
/// deliberate: it is cheap and keeps the transport format simple.
fn draw_bitmap(canvas: &mut Canvas, ox: f32, oy: f32, bitmap: Bitmap) {
    let Bitmap { x, y, w, h, src_w, src_h, pixels } = bitmap;
    let expected = (src_w as usize).checked_mul(src_h as usize).and_then(|n| n.checked_mul(4));
    if w == 0 || h == 0 || expected != Some(pixels.len()) {
        return;
    }
    let layer = if w == src_w && h == src_h {
        Canvas::from_rgba(w, h, pixels)
    } else {
        let needed = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4));
        let Some(needed) = needed else { return };
        if needed > MAX_BITMAP_BYTES {
            return;
        }
        let mut scaled = vec![0u8; needed];
        for dy in 0..h as usize {
            let sy = (dy * src_h as usize / h as usize).min(src_h as usize - 1);
            for dx in 0..w as usize {
                let sx = (dx * src_w as usize / w as usize).min(src_w as usize - 1);
                let from = (sy * src_w as usize + sx) * 4;
                let to = (dy * w as usize + dx) * 4;
                scaled[to..to + 4].copy_from_slice(&pixels[from..from + 4]);
            }
        }
        Canvas::from_rgba(w, h, scaled)
    };
    // A decoded picture covers its rectangle. Copy RGBA bytes directly so
    // the caller's alpha survives; `lay` mixes alpha with the page instead.
    canvas.blit_at(&layer, (x + ox).max(0.0) as u32, (y + oy).max(0.0) as u32);
}

/// Answer a file request. These never need the canvas, so they are handled
/// in the same pump that handles the network requests.
fn answer_file(a: &mut Active, msg: FromChild) {
    let root = a.file_root.clone();
    match msg {
        FromChild::FileOpenReq { req, path, flags } => {
            let handle = match open_file(&root, &path, flags) {
                Ok(file) => {
                    let id = a.next_handle;
                    a.next_handle = a.next_handle.wrapping_add(1).max(1);
                    a.files.insert(id, file);
                    id
                }
                Err(code) => code,
            };
            let _ = send(a, ToChild::FileOpen { req, handle });
        }
        FromChild::FileReadReq { req, handle, cap } => {
            let mut buf = vec![0u8; cap];
            let code = match a.files.get_mut(&handle) {
                Some(file) => file.read(&mut buf).map(|n| n as i64).unwrap_or(abi::FILE_IO),
                None => abi::FILE_BAD_HANDLE,
            };
            let _ = send(a, ToChild::FileRead { req, code, buf });
        }
        FromChild::FileWriteReq { req, handle, buf } => {
            let n = match a.files.get_mut(&handle) {
                Some(file) => file.write(&buf).map(|n| n as i64).unwrap_or(abi::FILE_IO),
                None => abi::FILE_BAD_HANDLE,
            };
            let _ = send(a, ToChild::FileWrite { req, n });
        }
        FromChild::FileSeekReq { req, handle, offset, whence } => {
            let from = match whence {
                abi::FILE_SEEK_SET => u64::try_from(offset).map(SeekFrom::Start).map_err(|_| abi::FILE_IO),
                abi::FILE_SEEK_CUR => Ok(SeekFrom::Current(offset)),
                abi::FILE_SEEK_END => Ok(SeekFrom::End(offset)),
                _ => Err(abi::FILE_BAD_HANDLE),
            };
            let pos = match from {
                Ok(from) => match a.files.get_mut(&handle) {
                    Some(file) => file.seek(from).map(|p| p as i64).unwrap_or(abi::FILE_IO),
                    None => abi::FILE_BAD_HANDLE,
                },
                Err(code) => code,
            };
            let _ = send(a, ToChild::FileSeek { req, pos });
        }
        FromChild::FileCloseReq { req, handle } => {
            let code = if a.files.remove(&handle).is_some() { 0 } else { abi::FILE_BAD_HANDLE as i32 };
            let _ = send(a, ToChild::FileClose { req, code });
        }
        FromChild::FileRemoveReq { req, path } => {
            let code = match resolve_path(&root, &path).and_then(|p| fs::remove_file(p).map_err(|_| abi::FILE_IO)) {
                Ok(()) => 0,
                Err(code) => code as i32,
            };
            let _ = send(a, ToChild::FileRemove { req, code });
        }
        _ => return,
    }
    a.last_reply = Instant::now();
}

fn send(a: &mut Active, msg: ToChild) -> io::Result<()> {
    ipc::write(&mut a.input, &msg)
}

/// Read everything the child has said, answering the requests that need no
/// canvas. Requests that do need one are kept for [`draw`].
fn pump(a: &mut Active) {
    if a.dead {
        return;
    }
    if let Ok(Some(status)) = a.child.try_wait() {
        a.dead = true;
        set_error(format!("the plug-in process ended with {status}"));
        return;
    }
    loop {
        match a.decoder.poll::<_, FromChild>(&mut a.output) {
            Ok(Some(msg)) => match msg {
                FromChild::HttpGetReq { req, url } => {
                    // The only network gate: without the permission the
                    // child is never given a request id.
                    let id = if a.caps.network() { plugin_net::get(&url) } else { 0 };
                    let _ = send(a, ToChild::HttpGet { req, id });
                    a.last_reply = Instant::now();
                }
                FromChild::HttpPollReq { req, id, cap } => {
                    let mut buf = vec![0u8; cap];
                    let code = plugin_net::poll(id, &mut buf);
                    // Only the bytes actually used travel over the channel.
                    // Sending the whole cap as JSON would make the child
                    // parse tens of kilobytes of zeroes on every poll.
                    if code >= 0 {
                        buf.truncate(code as usize);
                    } else if code == -2 {
                        let used = buf.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
                        buf.truncate(used);
                    } else {
                        buf.clear();
                    }
                    let _ = send(a, ToChild::HttpPoll { req, code, buf });
                    a.last_reply = Instant::now();
                }
                FromChild::FileOpenReq { .. }
                | FromChild::FileReadReq { .. }
                | FromChild::FileWriteReq { .. }
                | FromChild::FileSeekReq { .. }
                | FromChild::FileCloseReq { .. }
                | FromChild::FileRemoveReq { .. } => answer_file(a, msg),
                FromChild::DirOpenReq { .. }
                | FromChild::DirNextReq { .. }
                | FromChild::DirCloseReq { .. }
                | FromChild::StatReq { .. } => answer_dir(a, msg),
                FromChild::LocaleReq { req, .. } => {
                    let _ = send(a, ToChild::Locale { req, text: a.locale.clone() });
                    a.last_reply = Instant::now();
                }
                FromChild::Warning { text } => {
                    WARNINGS.with(|w| w.borrow_mut().push_back(text));
                    a.last_reply = Instant::now();
                }
                FromChild::Failed { why } => {
                    a.dead = true;
                    set_error(why);
                }
                other => a.pending.push_back(other),
            },
            Ok(None) => {
                a.dead = true;
                set_error("the plug-in process closed its channel");
                break;
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => break,
            Err(e) => {
                a.dead = true;
                set_error(format!("cannot read the plug-in: {e}"));
                break;
            }
        }
    }
}

/// Take the first message that matches, if it arrived already.
fn take(a: &mut Active, matching: impl Fn(&FromChild) -> bool) -> Option<FromChild> {
    let at = a.pending.iter().position(matching)?;
    a.pending.remove(at)
}

fn wait_for(a: &mut Active, matching: impl Fn(&FromChild) -> bool, timeout: Duration) -> Option<FromChild> {
    let until = Instant::now() + timeout;
    loop {
        if let Some(msg) = take(a, &matching) {
            return Some(msg);
        }
        pump(a);
        if a.dead {
            return None;
        }
        if Instant::now() >= until {
            return None;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Start one plug-in in its own process and wait for its library to load.
/// `locale` is the `localizations` key for the language the user chose.
pub fn load(path: &Path, locale: &str) -> Result<(), String> {
    unload();
    ERROR.with(|e| *e.borrow_mut() = None);
    let dir = path.parent().ok_or_else(|| "a plug-in has no folder".to_string())?;
    let caps = skyward_plugin::capabilities_from_dir(dir)?;
    let exe = std::env::current_exe().map_err(|e| format!("find the recovery binary: {e}"))?;

    let (to_child, child_in) = UnixStream::pair().map_err(|e| e.to_string())?;
    let (from_child, parent_in) = UnixStream::pair().map_err(|e| e.to_string())?;

    let mut child = Command::new(exe)
        .arg("plugin-host")
        .arg("--plugin")
        .arg(path)
        .stdin(Stdio::from(OwnedFd::from(child_in)))
        .stdout(Stdio::from(OwnedFd::from(from_child)))
        .spawn()
        .map_err(|e| format!("start the plug-in process: {e}"))?;

    let input = BufWriter::new(to_child);
    let mut output = BufReader::new(parent_in);
    output.get_mut().set_read_timeout(Some(READY_TIMEOUT)).map_err(|e| e.to_string())?;
    let ready = match ipc::read::<_, FromChild>(&mut output) {
        Ok(Some(FromChild::Ready)) => Ok(()),
        Ok(Some(FromChild::Failed { why })) => Err(why),
        Ok(Some(_)) => Err("the plug-in spoke before it was ready".into()),
        Ok(None) => Err("the plug-in process ended before it was ready".into()),
        Err(e) => Err(format!("wait for the plug-in: {e}")),
    };
    output.get_mut().set_read_timeout(None).map_err(|e| e.to_string())?;
    output.get_mut().set_nonblocking(true).map_err(|e| e.to_string())?;
    if let Err(why) = ready {
        let _ = child.kill();
        let _ = child.wait();
        return Err(why);
    }

    let warnings = caps.warnings.clone();
    let root = file_root(&caps, dir);
    ACTIVE.with(|cell| {
        *cell.borrow_mut() = Some(Active {
            child,
            input,
            output,
            caps,
            file_root: root,
            locale: locale.to_string(),
            files: HashMap::new(),
            next_handle: 1,
            dirs: HashMap::new(),
            next_dir_handle: 1,
            decoder: ipc::Decoder::default(),
            pending: VecDeque::new(),
            last_reply: Instant::now(),
            frame: 1,
            frame_in_flight: false,
            surface: None,
            surface_size: (0, 0),
            dead: false,
        })
    });
    ERROR.with(|e| *e.borrow_mut() = None);
    WARNINGS.with(|w| {
        for text in warnings {
            w.borrow_mut().push_back(text);
        }
    });
    Ok(())
}

/// Stop the child and forget everything it said.
pub fn unload() {
    plugin_net::clear();
    let taken = ACTIVE.with(|a| a.borrow_mut().take());
    if let Some(mut a) = taken {
        let _ = send(&mut a, ToChild::Shutdown);
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline && a.child.try_wait().ok().flatten().is_none() {
            thread::sleep(Duration::from_millis(5));
        }
        if matches!(a.child.try_wait(), Ok(None)) {
            let _ = a.child.kill();
        }
        let _ = a.child.wait();
    }
    WARNINGS.with(|w| w.borrow_mut().clear());
}

pub fn is_active() -> bool {
    ACTIVE.with(|a| a.borrow().as_ref().is_some_and(|x| !x.dead))
}

/// The child socket the UI loop can wait on while a frame is in progress.
pub fn poll_fd() -> Option<RawFd> {
    ACTIVE.with(|a| a.borrow().as_ref().map(|x| x.output.get_ref().as_raw_fd()))
}

/// Whether the child is still drawing the frame last asked for.
pub fn frame_pending() -> bool {
    ACTIVE.with(|a| a.borrow().as_ref().is_some_and(|x| x.frame_in_flight))
}

/// Why the last load failed, or why the child had to be stopped.
pub fn error() -> Option<String> {
    ERROR.with(|e| e.borrow().clone())
}

/// Take the last failure, so the host can show it once as a toast.
pub fn take_error() -> Option<String> {
    ERROR.with(|e| e.borrow_mut().take())
}

/// A permission name this build ignored, for the UI to show once.
pub fn take_warning() -> Option<String> {
    WARNINGS.with(|w| w.borrow_mut().pop_front())
}

/// Replay whatever the child drew this frame into our rectangle.
pub fn draw(canvas: &mut Canvas, fonts: &Fonts, ox: f32, oy: f32, w: u32, h: u32) -> bool {
    if !is_active() {
        unload();
        return false;
    }
    let outcome = ACTIVE.with(|cell| -> Result<bool, ()> {
        let mut held = cell.borrow_mut();
        let Some(a) = held.as_mut() else { return Ok(false) };
        if a.last_reply.elapsed() > FRAME_TIMEOUT {
            a.dead = true;
            set_error("the plug-in stopped answering");
            return Err(());
        }
        if a.surface_size != (w, h) {
            a.surface = Some(Canvas::new(w, h));
            a.surface_size = (w, h);
            a.frame_in_flight = false;
        }
        let mut surface = a.surface.take().expect("a sized plug-in canvas");
        if !a.frame_in_flight {
            // The child repaints its whole surface for every Frame. Clear the
            // retained copy so a page with transparency does not leave pixels
            // from the previous generation underneath the new one.
            surface.clear(Rgba { r: 0, g: 0, b: 0, a: 0 });
            let id = a.frame;
            a.frame = a.frame.wrapping_add(1);
            if send(a, ToChild::Frame { id, w, h }).is_err() {
                a.dead = true;
                set_error("cannot ask the plug-in to draw");
                return Err(());
            }
            a.frame_in_flight = true;
        }
        pump(a);
        if a.dead {
            return Err(());
        }
        let mut pending = std::mem::take(&mut a.pending);
        for msg in pending.drain(..) {
            match msg {
                FromChild::FillRect { x, y, w, h, color } => {
                    surface.fill_rect(x, y, w, h, rgba(color))
                }
                FromChild::FillRoundRect { x, y, w, h, r, color } => {
                    surface.fill_round_rect(x, y, w, h, r, rgba(color))
                }
                FromChild::Text { x, baseline, px, color, text } => {
                    surface.text(&fonts.body, &text, x, baseline, px, rgba(color), None);
                }
                FromChild::TextWidthReq { req, px, text } => {
                    let width = surface.text_width(&fonts.body, &text, px);
                    if send(a, ToChild::TextWidth { req, width }).is_ok() {
                        // A width request is a synchronous child wait. Answering
                        // it is progress even though FrameDone has not arrived.
                        a.last_reply = Instant::now();
                    }
                }
                FromChild::BitmapDraw { x, y, w, h, src_w, src_h, pixels, .. } => {
                    draw_bitmap(&mut surface, 0.0, 0.0, Bitmap { x, y, w, h, src_w, src_h, pixels });
                }
                FromChild::FrameDone { .. } => {
                    a.last_reply = Instant::now();
                    a.frame_in_flight = false;
                }
                other => a.pending.push_back(other),
            }
        }
        a.pending = pending;
        // The page may be drawing only a damaged band. Blend into exactly
        // the pixels this target currently holds instead of requiring a
        // whole destination canvas.
        canvas.blend_layer_at(&surface, ox as i32, oy as i32);
        a.surface = Some(surface);
        Ok(true)
    });
    match outcome {
        Ok(drawn) => drawn,
        Err(()) => {
            unload();
            false
        }
    }
}

/// Give one finger to the plug-in. Callers with a whole report should use
/// [`touch_frame`] so every finger arrives at the same instant.
pub fn touch(event: TouchEvent) -> bool {
    touch_frame(std::slice::from_ref(&event))
}

/// Give every finger change from one report of the panel to the plug-in,
/// waiting for one answer. Returns true when it used any of them.
pub fn touch_frame(events: &[TouchEvent]) -> bool {
    if events.is_empty() {
        return true;
    }
    if !is_active() {
        return false;
    }
    let points: Vec<TouchPoint> = events
        .iter()
        .map(|e| TouchPoint { kind: e.kind, finger: e.finger, count: e.count, x: e.x, y: e.y })
        .collect();
    let outcome = ACTIVE.with(|cell| -> Result<bool, ()> {
        let mut held = cell.borrow_mut();
        let Some(a) = held.as_mut() else { return Ok(false) };
        if send(a, ToChild::TouchFrame { points }).is_err() {
            a.dead = true;
            return Err(());
        }
        match wait_for(a, |m| matches!(m, FromChild::TouchRes { .. }), REPLY_TIMEOUT) {
            Some(FromChild::TouchRes { consumed }) => Ok(consumed),
            _ if a.dead => Err(()),
            _ => Ok(false),
        }
    });
    match outcome {
        Ok(used) => used,
        Err(()) => {
            unload();
            false
        }
    }
}

/// Give a key to the plug-in. Returns true when it used the key.
pub fn key(code: u32) -> bool {
    if !is_active() {
        return false;
    }
    let outcome = ACTIVE.with(|cell| -> Result<bool, ()> {
        let mut held = cell.borrow_mut();
        let Some(a) = held.as_mut() else { return Ok(false) };
        if send(a, ToChild::Key { code }).is_err() {
            a.dead = true;
            return Err(());
        }
        match wait_for(a, |m| matches!(m, FromChild::KeyRes { .. }), REPLY_TIMEOUT) {
            Some(FromChild::KeyRes { consumed }) => Ok(consumed),
            _ if a.dead => Err(()),
            _ => Ok(false),
        }
    });
    match outcome {
        Ok(used) => used,
        Err(()) => {
            unload();
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_bit_picks_the_file_root() {
        let scoped = Path::new("/sdcard/skyward/plugins/mirror");
        assert_eq!(file_root(&Capabilities::default(), scoped), scoped);
        let wide = skyward_plugin::capabilities(&["storage".into()]);
        assert_eq!(file_root(&wide, scoped), PathBuf::from("/"));
    }

    #[test]
    fn file_paths_stay_inside_the_root() {
        let base = std::env::temp_dir().join("skyward-plugin-runtime-path-test");
        let _ = fs::remove_dir_all(&base);
        let plugin = base.join("plugin");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("a.txt"), b"hello").unwrap();
        fs::write(base.join("outside.txt"), b"secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("outside.txt"), plugin.join("link")).unwrap();

        let inside = resolve_path(&plugin, b"a.txt").unwrap();
        assert_eq!(inside, fs::canonicalize(plugin.join("a.txt")).unwrap());

        let new_file = resolve_path(&plugin, b"new.txt").unwrap();
        assert_eq!(new_file, fs::canonicalize(&plugin).unwrap().join("new.txt"));

        assert_eq!(resolve_path(&plugin, b"/etc/passwd"), Err(abi::FILE_DENIED));
        assert_eq!(resolve_path(&plugin, b"../outside.txt"), Err(abi::FILE_DENIED));
        assert_eq!(resolve_path(&plugin, b"link"), Err(abi::FILE_DENIED));

        let whole = Path::new("/");
        assert_eq!(resolve_path(whole, b"/etc/passwd").unwrap(), fs::canonicalize("/etc/passwd").unwrap());
        assert_eq!(resolve_path(whole, b"../etc/passwd"), Err(abi::FILE_DENIED));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bitmap_is_scaled_and_blitted_into_the_plugin_rectangle() {
        let mut canvas = Canvas::filled(4, 4, Rgba { r: 0, g: 0, b: 0, a: 0 });
        let red = vec![255, 0, 0, 255];
        draw_bitmap(
            &mut canvas,
            0.0,
            0.0,
            Bitmap { x: 1.0, y: 2.0, w: 2, h: 2, src_w: 1, src_h: 1, pixels: red },
        );
        let data = canvas.pixels();
        for y in 0..4 {
            for x in 0..4 {
                let at = (y * 4 + x) * 4;
                if (1..3).contains(&x) && (2..4).contains(&y) {
                    assert_eq!(&data[at..at + 4], &[255, 0, 0, 255], "pixel at {x},{y}");
                } else {
                    assert_eq!(data[at + 3], 0, "outside the bitmap at {x},{y}");
                }
            }
        }
    }
}
