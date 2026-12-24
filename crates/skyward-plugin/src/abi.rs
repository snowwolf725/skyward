//! The C boundary between Skyward and a plug-in's `payload` library.
//!
//! The recovery owns the display and the input devices. A plug-in is given
//! a small set of callbacks to draw into a rectangle of Skyward's canvas,
//! and receives touch and key events from Skyward. Everything crossing the
//! boundary has a fixed C layout so a plug-in can be built in any language.

use std::os::raw::c_void;

/// The version of this boundary. Both sides refuse a mismatch.
///
/// Kept at 1: every new callback is appended to the end of `HostApi`, so
/// older plug-ins keep reading the same leading fields. A newer plug-in
/// still needs a matching host before it calls the appended callbacks.
pub const ABI_VERSION: u32 = 1;

/// The symbol a plug-in's library exports to hand over its table.
pub const ENTRY_SYMBOL: &str = "skyward_plugin_entry";

/// `0xAARRGGBB`, with alpha above red, as Android formats a colour.
pub type Color = u32;

/// An opaque file handle. Only the host's file callbacks can use it.
pub type FileHandle = i64;

/// An opaque directory handle, like [`FileHandle`] but for [`HostApi::dir_next`].
pub type DirHandle = i64;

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

/// Error values returned by the file and directory callbacks.
pub const FILE_DENIED: i64 = -1;
pub const FILE_IO: i64 = -2;
pub const FILE_BAD_HANDLE: i64 = -3;
/// The caller's name buffer was too small. `DirEntry::name_len` still tells
/// the required byte count.
pub const FILE_NAME_TOO_LONG: i64 = -4;
/// A pointer, length or handle was malformed.
pub const FILE_BAD_ARG: i64 = -5;

/// `DirEntry::kind` and `FileStat::kind` values.
pub const KIND_FILE: u8 = 1;
pub const KIND_DIR: u8 = 2;
pub const KIND_OTHER: u8 = 3;

/// Results of [`HostApi::bitmap_draw`].
pub const IMAGE_OK: i32 = 0;
pub const IMAGE_BAD: i32 = -1;
pub const IMAGE_IO: i32 = -2;
pub const IMAGE_TOO_LARGE: i32 = -3;

/// Results of [`HostApi::locale`].
pub const LOCALE_ERROR: i32 = -1;
/// The caller's buffer was too small. Call again with `cap == 0` to learn
/// the needed byte count.
pub const LOCALE_TOO_LONG: i32 = -6;

/// A finger in the plug-in's own rectangle, not the phone's screen.
///
/// The two new bytes sit in the three bytes of padding the old three-field
/// layout already had, so `kind`, `x` and `y` keep their offsets and the
/// structure stays 12 bytes. Plug-ins built against the old layout keep
/// working; they simply do not see `finger` or `count`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TouchEvent {
    /// 0: finger down, 1: moved, 2: lifted.
    pub kind: u8,
    /// The touch panel's slot number for this finger. Slots are reused once
    /// a finger lifts, so it is an identity for one gesture, not forever.
    pub finger: u8,
    /// How many fingers the plug-in owns at this event. On an `up` this is
    /// the count after the finger lifted.
    pub count: u8,
    _pad: [u8; 1],
    pub x: f32,
    pub y: f32,
}

impl TouchEvent {
    /// Build one event. The `_pad` byte is private so both sides use this
    /// and the layout cannot drift apart by hand.
    pub fn new(kind: u8, finger: u8, count: u8, x: f32, y: f32) -> Self {
        Self { kind, finger, count, _pad: [0; 1], x, y }
    }
}

/// One directory item filled by [`HostApi::dir_next`]. `name_len` is a byte
/// count and the name itself is written into the caller's buffer, so names
/// need not be valid UTF-8 or NUL-terminated.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DirEntry {
    pub kind: u8,
    _pad: [u8; 3],
    pub name_len: u32,
    pub size: u64,
    /// Seconds since the Unix epoch, or -1 when unavailable.
    pub modified: i64,
}

/// Metadata filled by [`HostApi::stat`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileStat {
    pub kind: u8,
    _pad: [u8; 3],
    pub size: u64,
    /// Seconds since the Unix epoch, or -1 when unavailable.
    pub modified: i64,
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

    /// Open a directory for enumeration. `path` is resolved like
    /// [`HostApi::file_open`]. Returns an opaque handle or a negative [`FILE_*`]
    /// error. Entries arrive in filesystem order; the plug-in can sort them.
    pub dir_open: unsafe extern "C" fn(data: *mut c_void, path: *const u8, len: usize) -> DirHandle,
    /// Read the next entry. Fills `entry` and writes raw name bytes into
    /// `name` (up to `name_cap`). Returns 1 for one entry, 0 at the end, or a
    /// negative [`FILE_*`] error. When the buffer is too small,
    /// [`FILE_NAME_TOO_LONG`] is returned and `entry.name_len` holds the
    /// needed size. Symlinks are reported as [`KIND_OTHER`], never followed.
    pub dir_next: unsafe extern "C" fn(
        data: *mut c_void,
        handle: DirHandle,
        entry: *mut DirEntry,
        name: *mut u8,
        name_cap: usize,
    ) -> i64,
    /// Close a directory handle. Returns 0 or [`FILE_BAD_HANDLE`].
    pub dir_close: unsafe extern "C" fn(data: *mut c_void, handle: DirHandle) -> i32,
    /// Read metadata for `path`. Returns 0 and fills `info`, or a negative
    /// [`FILE_*`] error.
    pub stat: unsafe extern "C" fn(data: *mut c_void, path: *const u8, len: usize, info: *mut FileStat) -> i32,

    /// Draw a decoded RGBA8 bitmap. The plug-in decodes the image itself and
    /// passes `src_w * src_h * 4` bytes in `rgba`; the host copies them over a
    /// binary IPC frame, scales them to `(w, h)` and blits at `(x, y)` inside
    /// the plug-in rectangle. Returns [`IMAGE_OK`] or a negative image error.
    /// Large images are refused rather than copied through the channel.
    pub bitmap_draw: unsafe extern "C" fn(
        data: *mut c_void,
        x: f32,
        y: f32,
        w: u32,
        h: u32,
        src_w: u32,
        src_h: u32,
        rgba: *const u8,
        len: usize,
    ) -> i32,
    /// Write the language the user chose as UTF-8 bytes into `buf`, in the
    /// form plug-in `localizations` use (`zh_CN`, `zh_TW`, `en`, ...). The
    /// bytes are not NUL-terminated. Returns the number of bytes written;
    /// with `cap == 0` returns the needed length without writing; returns
    /// [`LOCALE_TOO_LONG`] when `cap` is too small, or [`LOCALE_ERROR`] on
    /// failure.
    pub locale: unsafe extern "C" fn(data: *mut c_void, buf: *mut u8, cap: usize) -> i32,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// The appended callbacks keep every old offset stable on 64-bit targets.
    #[test]
    fn host_api_stays_v1_with_appended_callbacks() {
        assert_eq!(ABI_VERSION, 1);
        assert_eq!(offset_of!(HostApi, fill_rect), 8);
        assert_eq!(offset_of!(HostApi, file_open), 56);
        assert_eq!(offset_of!(HostApi, dir_open), 104);
        assert_eq!(offset_of!(HostApi, bitmap_draw), 136);
        assert_eq!(offset_of!(HostApi, locale), 144);
        assert_eq!(size_of::<HostApi>(), 152);
        assert_eq!(size_of::<DirEntry>(), 24);
        assert_eq!(size_of::<FileStat>(), 24);
    }

    /// Finger identity uses bytes the old layout left as padding, so old
    /// plug-ins still read `kind`, `x` and `y` at the same offsets.
    #[test]
    fn touch_event_keeps_the_old_layout() {
        assert_eq!(size_of::<TouchEvent>(), 12);
        assert_eq!(offset_of!(TouchEvent, kind), 0);
        assert_eq!(offset_of!(TouchEvent, finger), 1);
        assert_eq!(offset_of!(TouchEvent, count), 2);
        assert_eq!(offset_of!(TouchEvent, x), 4);
        assert_eq!(offset_of!(TouchEvent, y), 8);
    }
}
