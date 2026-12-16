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
use skyward_plugin::abi::{self, FileHandle, TouchEvent};
use skyward_plugin::ipc::{self, FromChild, ToChild};
use skyward_plugin::{Capabilities, CAP_STORAGE};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
    /// Files opened for the plug-in, keyed by the opaque handles we gave it.
    files: HashMap<FileHandle, File>,
    next_handle: FileHandle,
    /// Messages that need the canvas or a caller's answer, kept until then.
    pending: VecDeque<FromChild>,
    last_reply: Instant,
    frame: u32,
    dead: bool,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    static ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    static WARNINGS: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

fn set_error(why: impl Into<String>) {
    let why = why.into();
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
        match ipc::read::<_, FromChild>(&mut a.output) {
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
                    let _ = send(a, ToChild::HttpPoll { req, code, buf });
                    a.last_reply = Instant::now();
                }
                FromChild::FileOpenReq { .. }
                | FromChild::FileReadReq { .. }
                | FromChild::FileWriteReq { .. }
                | FromChild::FileSeekReq { .. }
                | FromChild::FileCloseReq { .. }
                | FromChild::FileRemoveReq { .. } => answer_file(a, msg),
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
pub fn load(path: &Path) -> Result<(), String> {
    unload();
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
            files: HashMap::new(),
            next_handle: 1,
            pending: VecDeque::new(),
            last_reply: Instant::now(),
            frame: 1,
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
    ERROR.with(|e| *e.borrow_mut() = None);
    WARNINGS.with(|w| w.borrow_mut().clear());
}

pub fn is_active() -> bool {
    ACTIVE.with(|a| a.borrow().as_ref().is_some_and(|x| !x.dead))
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
        let id = a.frame;
        a.frame = a.frame.wrapping_add(1);
        if send(a, ToChild::Frame { id, w, h }).is_err() {
            a.dead = true;
            set_error("cannot ask the plug-in to draw");
            return Err(());
        }
        pump(a);
        if a.dead {
            return Err(());
        }
        let mut pending = std::mem::take(&mut a.pending);
        for msg in pending.drain(..) {
            match msg {
                FromChild::FillRect { x, y, w, h, color } => canvas.fill_rect(x + ox, y + oy, w, h, rgba(color)),
                FromChild::FillRoundRect { x, y, w, h, r, color } => {
                    canvas.fill_round_rect(x + ox, y + oy, w, h, r, rgba(color))
                }
                FromChild::Text { x, baseline, px, color, text } => {
                    canvas.text(&fonts.body, &text, x + ox, baseline + oy, px, rgba(color), None);
                }
                FromChild::TextWidthReq { req, px, text } => {
                    let width = canvas.text_width(&fonts.body, &text, px);
                    let _ = send(a, ToChild::TextWidth { req, width });
                }
                FromChild::FrameDone { .. } => a.last_reply = Instant::now(),
                other => a.pending.push_back(other),
            }
        }
        a.pending = pending;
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

/// Give a finger to the plug-in. Returns true when it used the event.
pub fn touch(event: TouchEvent) -> bool {
    if !is_active() {
        return false;
    }
    let outcome = ACTIVE.with(|cell| -> Result<bool, ()> {
        let mut held = cell.borrow_mut();
        let Some(a) = held.as_mut() else { return Ok(false) };
        if send(a, ToChild::Touch { kind: event.kind, x: event.x, y: event.y }).is_err() {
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
}
