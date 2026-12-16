//! The C boundary between Skyward and a plug-in's `payload` library.
//!
//! The recovery owns the display and the input devices. A plug-in is given
//! a small set of callbacks to draw into a rectangle of Skyward's canvas,
//! and receives touch and key events from Skyward. Everything crossing the
//! boundary has a fixed C layout so a plug-in can be built in any language.

use std::os::raw::c_void;

/// The version of this boundary. Both sides refuse a mismatch.
///
/// Kept at 1 while the file callbacks are still being tested: they were
/// appended to the end of `HostApi`, so a plug-in built against the older
/// layout still reads the same leading fields and keeps working.
pub const ABI_VERSION: u32 = 1;

/// The symbol a plug-in's library exports to hand over its table.
pub const ENTRY_SYMBOL: &str = "skyward_plugin_entry";

/// `0xAARRGGBB`, with alpha above red, as Android formats a colour.
pub type Color = u32;

/// An opaque file handle. Only the host's file callbacks can use it.
pub type FileHandle = i64;

/// Flags for [`HostApi::file_open`]. Bits may be combined.
pub const FILE_READ: u32 = 1 << 0;
pub const FILE_WRITE: u32 = 1 << 1;
pub const FILE_APPEND: u32 = 1 << 2;
pub const FILE_CREATE: u32 = 1 << 3;
pub const FILE_TRUNCATE: u32 = 1 << 4;

/// `whence` values for [`HostApi::file_seek`].
pub const FILE_SEEK_SET: u8 = 0;
pub const FILE_SEEK_CUR: u8 = 1;
pub const FILE_SEEK_END: u8 = 2;

/// Error values returned by the file callbacks.
pub const FILE_DENIED: i64 = -1;
pub const FILE_IO: i64 = -2;
pub const FILE_BAD_HANDLE: i64 = -3;

/// A finger in the plug-in's own rectangle, not the phone's screen.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TouchEvent {
    /// 0: finger down, 1: finger moved, 2: finger lifted.
    pub kind: u8,
    pub x: f32,
    pub y: f32,
}

/// Key codes passed to a plug-in.
pub const KEY_BACK: u32 = 1;
pub const KEY_VOLUME_UP: u32 = 2;
pub const KEY_VOLUME_DOWN: u32 = 3;
pub const KEY_POWER: u32 = 4;

/// What the host gives the plug-in. `data` is a host-private pointer the
/// plug-in must hand back to the callbacks unchanged.
#[repr(C)]
pub struct HostApi {
    pub version: u32,
    /// Fill an opaque rectangle.
    pub fill_rect: unsafe extern "C" fn(data: *mut c_void, x: f32, y: f32, w: f32, h: f32, color: Color),
    /// Fill a rectangle with rounded corners.
    pub fill_round_rect: unsafe extern "C" fn(
        data: *mut c_void,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        color: Color,
    ),
    /// Draw UTF-8 text with its baseline at `(x, baseline)`; `px` is its em
    /// size. `len` is a byte count, not a character count.
    pub text: unsafe extern "C" fn(
        data: *mut c_void,
        x: f32,
        baseline: f32,
        px: f32,
        color: Color,
        text: *const u8,
        len: usize,
    ),
    /// How wide UTF-8 text is at `px`.
    pub text_width: unsafe extern "C" fn(data: *mut c_void, px: f32, text: *const u8, len: usize) -> f32,
    /// Milliseconds since the epoch, for a plug-in that animates.
    pub now: unsafe extern "C" fn() -> u64,
    /// Ask the host for one GET in the background. `url` is UTF-8 bytes,
    /// not NUL-terminated. Returns the request's id, or 0 when it could
    /// not be started. The host owns the network: a plug-in never opens a
    /// socket of its own.
    pub http_get: unsafe extern "C" fn(url: *const u8, url_len: usize) -> i32,
    /// Take a GET's answer once it is there. Returns -1 while the answer is
    /// on its way, -2 when the request failed (then `buf` holds the reason
    /// as UTF-8), otherwise the number of body bytes copied into `buf`, at
    /// most `cap`. An answer is taken once; later calls give -3.
    pub http_poll: unsafe extern "C" fn(id: i32, buf: *mut u8, cap: usize) -> i32,
    /// Open a file. `path` is UTF-8 bytes and is resolved by the host against
    /// the plug-in's capability root: its own folder, or `/` with `storage`.
    /// Returns an opaque handle, or a negative [`FILE_*`] error.
    pub file_open: unsafe extern "C" fn(
        data: *mut c_void,
        path: *const u8,
        len: usize,
        flags: u32,
    ) -> FileHandle,
    /// Read up to `cap` bytes into `buf`. Returns bytes read, 0 at EOF, or a
    /// negative error. The handle stays open.
    pub file_read: unsafe extern "C" fn(
        data: *mut c_void,
        handle: FileHandle,
        buf: *mut u8,
        cap: usize,
    ) -> i64,
    /// Write `len` bytes from `buf`. Returns bytes written or a negative error.
    pub file_write: unsafe extern "C" fn(
        data: *mut c_void,
        handle: FileHandle,
        buf: *const u8,
        len: usize,
    ) -> i64,
    /// Move the handle's position. Returns the new position or a negative error.
    pub file_seek: unsafe extern "C" fn(
        data: *mut c_void,
        handle: FileHandle,
        offset: i64,
        whence: u8,
    ) -> i64,
    /// Close a handle. Returns 0, or a negative error.
    pub file_close: unsafe extern "C" fn(data: *mut c_void, handle: FileHandle) -> i32,
    /// Remove a file. `path` is resolved like [`HostApi::file_open`]. Returns
    /// 0, or a negative error.
    pub file_remove: unsafe extern "C" fn(data: *mut c_void, path: *const u8, len: usize) -> i32,
}

/// What a plug-in gives the host. Each function is optional to use but the
/// table itself is fixed: a version mismatch rejects the library before any
/// of it is called.
#[repr(C)]
pub struct PluginExports {
    pub version: u32,
    /// Make one instance of the plug-in, keeping `host` for later calls.
    pub create: unsafe extern "C" fn(host: *const HostApi) -> *mut c_void,
    /// Destroy an instance made by `create`.
    pub destroy: unsafe extern "C" fn(instance: *mut c_void),
    /// Draw the plug-in's rectangle, `w` by `h` pixels.
    pub render: unsafe extern "C" fn(instance: *mut c_void, data: *mut c_void, w: u32, h: u32),
    /// Pass on a finger event; return 1 when the plug-in used it.
    pub touch: unsafe extern "C" fn(instance: *mut c_void, event: TouchEvent) -> u8,
    /// Pass on a key; return 1 when the plug-in used it, 0 to let the
    /// recovery handle Back and leave the plug-in.
    pub key: unsafe extern "C" fn(instance: *mut c_void, key: u32) -> u8,
}

/// The type of `skyward_plugin_entry`.
pub type EntryFn = unsafe extern "C" fn() -> *const PluginExports;
