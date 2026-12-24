# Skyward Plugin Architecture

> Scope: the current implementation on the `feat-plugin` branch (phase one, plus the HostApi file, directory, stat, bitmap, and locale interfaces).

> Core design: **plugins run in a separate child process**; the main process never `dlopen`s a plugin. A plugin's drawing, input, network, file, and directory access all go through `HostApi` + IPC requests to the main process.

---

## 1. Design goals and current state

1. **Crash isolation**: a plugin segfault, panic, infinite loop, or abrupt exit only affects its own child process. The main process notices the IPC channel breaking, terminates the child, and returns to the plugin list.

2. **Permissions are decided by the main process**: the `plugin.json` inside the installed plugin directory is the source of permissions. The main process decides whether network requests are allowed and what root directory the file interface is confined to.

3. **Minimal system resources**: no separate helper ELF is added. The child process is started directly from the same `skyward` executable via the hidden `plugin-host` subcommand.

In one sentence:

> The main process owns the display, input, sockets, and file system; a plugin only gets an IPC channel, and every capability must be requested from the main process through `HostApi` callbacks.

---

## 2. Source map

| File | Role |
| --- | --- |
| `crates/skyward-plugin/src/abi.rs` | C ABI v1: `HostApi` (including file, directory, stat, and bitmap callbacks), `PluginExports`, `TouchEvent`, permission constants |
| `crates/skyward-plugin/src/ipc.rs` | JSON line protocol and bitmap binary frames between parent and child: `ToChild` / `FromChild` |
| `crates/skyward-plugin/src/lib.rs` | Directory discovery, `plugin.json` parsing, `Capabilities` permission bits, `copy_tree`, `runtime_dir` |
| `crates/skyward-ui/src/plugin_runtime.rs` | **Parent side**: starts/monitors the child process, replays drawing, forwards input, proxies network and files, timeouts and cleanup |
| `crates/skyward-ui/src/plugin_net.rs` | HTTP bridge held by the parent: DNS, TLS, request table, wakeup pipe |
| `crates/skyward/src/plugin_host.rs` | **Child side**: `dlopen`s the plugin and turns `HostApi` callbacks into IPC requests |
| `crates/skyward/src/main.rs` | Registers the hidden `plugin-host` subcommand (Android builds only) |
| `crates/skyward/src/ui.rs` | Main-loop integration for warnings/errors; network wakeup fd; plugin page redraw |
| `crates/skyward/src/plugin_install.rs` | Package download, SHA-256/size verification, zip extraction, atomic install |
| `crates/skyward/src/catalog.rs` / `plugin_manifest.rs` | Store catalog and manifest download; store data is only used for display and install decisions |
| `crates/skyward-ui/src/pages.rs` | Plugin list, detail, and lock pages, plus the `plugin_runtime` running page |
| `crates/skyward-ui/src/app/act.rs` | Tapping an installed plugin → `plugin_runtime::load()` |
| `crates/skyward-ui/src/app/input.rs` | Coordinate conversion and forwarding of touch/keys on the running page |
| `crates/skyward-ui/src/app/nav.rs` | Leaving the plugin running page → `plugin_runtime::unload()` |
| `crates/skyward-ui/src/app/mod.rs` | Interfaces usable from the main loop, such as `notify()` / `go_back()` |

---

## 3. Process boundary

```mermaid
flowchart TB
    subgraph Parent["recovery main process"]
        Input["/dev/input/*"] --> UI["UI main loop"]
        UI --> Runtime["plugin_runtime"]
        Runtime --> Canvas["Canvas / Fonts"]
        Runtime --> FS["File system"]
        Runtime --> Net["plugin_net<br/>DNS / TLS / socket"]
    end

    subgraph Child["plugin child process: skyward plugin-host"]
        Bridge["HostApi forwarding stubs"]
        Payload["payload.so<br/>dlopen'ed in the child address space"]
        Payload --> Bridge
        Bridge --> Payload
    end

    Runtime -->|to_child, parent writes, child reads| Bridge
    Bridge -->|from_child, child writes, parent reads| Runtime
```

Key points:

- The child process does **not** open the display or input devices and holds no sockets; it only has the stdin/stdout IPC channels.

- `payload.so` is mapped only in the child process; the parent keeps no raw plugin pointers.

- The parent's UI main loop polls the plugin channel like an ordinary page: it calls `pump()` on every `draw()` and while waiting for touch/key replies; `plugin_net`'s wakeup fd is included in the main loop's `wait()`, so an arriving answer triggers a redraw.

- If plugin native code calls `open()`/`socket()` directly, there is currently **no** kernel-level interception; permissions are currently an API-level policy. See section 7.

---

## 4. Lifecycle

### 4.1 Startup and loading

Call chain: `app/act.rs` → `plugin_runtime::load()` → `skyward plugin-host` → `plugin_host::run()`.

```mermaid
sequenceDiagram
    autonumber
    participant Act as app/act.rs
    participant Runtime as plugin_runtime (parent)
    participant Child as plugin-host (child)
    participant Host as plugin_host::run
    participant Lib as plugin shared library

    Act->>Runtime: load(payload path)
    Runtime->>Runtime: unload the old plugin first
    Runtime->>Runtime: capabilities_from_dir(dir)
    Runtime->>Child: spawn plugin-host --plugin <payload path>
    Runtime->>Runtime: create to_child and from_child UnixStream pairs
    Child->>Host: run plugin_host::run
    Host->>Lib: dlopen the original path
    alt dlopen succeeds
        Lib-->>Host: shared library loaded
    else dlopen fails
        Host->>Host: copy_tree copies the whole plugin directory to /data/local/tmp/skyward/plugin/id
        Host->>Lib: dlopen the payload of the same name in the copy
    end
    Host->>Host: dlsym to get skyward_plugin_entry
    Host->>Host: check exports.version == ABI_VERSION
    Host->>Lib: exports.create to get the instance
    Lib-->>Host: return instance
    Host-->>Runtime: FromChild::Ready
    Runtime-->>Act: success, open Screen::PlugInRuntime
    Note over Runtime,Act: any step failing or a 3-second timeout<br/>kills and waits for the child<br/>the failure reason is returned to act.rs for display
```

1. `Action::PlugInView(index)` gets `Entry::runtime_path()` on the "installed" tab, usually
   `/sdcard/skyward/plugins/<id>/<payload>`.

2. `plugin_runtime::load(path)`:

   - first `unload()`s the old plugin;
   - `dir = path.parent()`;
   - `capabilities_from_dir(dir)` reads `dir/plugin.json` to obtain `Capabilities`;
   - starts the child via `std::env::current_exe()`:

     ```text
     <current recovery executable> plugin-host --plugin <payload path>
     ```

3. The parent creates two `UnixStream::pair()`s:

   - `to_child` → child stdin (parent writes, child reads);
   - `from_child` → child stdout (child writes, parent reads).

4. The parent sets a 3-second read timeout on the output stream and waits for the first message:

   - `FromChild::Ready`: success;
   - `FromChild::Failed { why }`: failure;
   - EOF / any other message / timeout: failure.

   On success, the output stream is switched back to blocking mode and then to non-blocking.

5. The child process, `plugin_host::run()`:

   - directly `dlopen`s the original path;
   - on failure, copies the whole plugin folder to `/data/local/tmp/skyward/plugin/<id>` and `dlopen`s the copy (see section 9);
   - `dlsym("skyward_plugin_entry")` to get `PluginExports`;
   - verifies `exports.version == ABI_VERSION`;
   - calls `exports.create(&HOST)`;
   - sends `FromChild::Ready`.

6. Load failure: the child sends `FromChild::Failed { why }` and exits; the parent `kill`s + `wait`s and cleans up the child, and `load()` returns an error. `act.rs` shows the reason with `say()` and does not enter the running page.

7. Unknown permission strings: `capabilities_from_dir()` already produces a warning in the parent; after a successful load it is written to the warning queue and picked up by the main loop's `plugin_runtime_told()` to be shown as a notice. **Unknown permissions do not block loading.**

### 4.2 Rendering a frame

`pages.rs::plugin_runtime()` calls this every frame:

```rust
plugin_runtime::draw(&mut canvas, fonts, ox, oy, w, h) -> bool
```

where:

- `ox = theme.m.margin`
- `oy = plugin_runtime::content_top(theme)` (below the back-button row, plus another 12dp)
- `w = screen_w - ox * 2`
- `h = screen_h - oy - bottom_margin`

```mermaid
sequenceDiagram
    autonumber
    participant Pages as pages.rs
    participant Runtime as plugin_runtime (parent)
    participant Child as plugin-host (child)
    participant Plugin as payload.so

    Pages->>Runtime: draw(canvas, fonts, ox, oy, w, h)
    Runtime->>Runtime: check plugin liveness and the 2-second FRAME_TIMEOUT
    Runtime->>Child: ToChild::Frame with id and size
    Runtime->>Runtime: pump reads child messages that have arrived so far
    Child->>Plugin: exports.render(instance, null, w, h)
    Plugin-->>Child: call HostApi drawing callbacks
    Child-->>Runtime: FillRect / FillRoundRect / Text / TextWidthReq
    Plugin-->>Child: render returns
    Child-->>Runtime: FromChild::FrameDone with id
    Runtime->>Runtime: replay pending drawing commands and update last_reply
    Runtime-->>Pages: return whether still alive
    Note over Runtime,Child: drawing commands are replayed asynchronously<br/>messages not arriving this frame wait for later frames
```

Flow:

1. If there is currently no live plugin, `draw()` calls `unload()` and returns `false`.

2. Check whether `last_reply.elapsed()` exceeds `FRAME_TIMEOUT` (2 seconds); if so, mark it dead, set the error, and return `false`.

3. Increment the `frame` counter and send `ToChild::Frame { id, w, h }`.

4. Call `pump(a)` to read child messages that have arrived so far.

5. On receiving `Frame`, the child calls:

   ```rust
   exports.render(instance, std::ptr::null_mut(), w, h)
   ```

   The `data` parameter of `render` is fixed to a null pointer on the child side; the plugin must not dereference it, only pass it back unchanged to `HostApi` callbacks.

6. Drawing callbacks the plugin calls inside `render` become `FromChild::FillRect` / `FillRoundRect` / `Text`; when rendering finishes it sends `FromChild::FrameDone { id }`.

7. The parent replays the `pending` queue in the current `draw()`:

   - `FillRect` → `Canvas::fill_rect`
   - `FillRoundRect` → `Canvas::fill_round_rect`
   - `Text` → drawn with `fonts.body`, coordinates offset by `(ox, oy)`
   - `TextWidthReq` → answered with `canvas.text_width()` as `ToChild::TextWidth { req, width }`
   - `FrameDone` → updates `last_reply`
   - other messages (such as late input/network messages) stay in `pending`

8. Colors are `0xAARRGGBB`; an alpha of 0 is treated as opaque (255), following Android convention.

### 4.3 Input

#### Touch

```mermaid
sequenceDiagram
    autonumber
    participant Panel as input.rs / slots.rs
    participant App as app/input.rs
    participant Runtime as plugin_runtime (parent)
    participant Child as plugin-host (child)
    participant Plugin as payload.so

    Panel->>App: Event::TouchFrame (all fingers in one SYN_REPORT)
    App->>App: keep fingers landing inside the plugin rectangle<br/>subtract ox and oy, fill in finger and count
    App->>Runtime: touch_frame(&[TouchEvent])
    Runtime->>Child: ToChild::TouchFrame { points }
    loop each finger
        Child->>Plugin: exports.touch(instance, event)
    end
    Plugin-->>Child: whether any finger consumed it, 0 or 1
    Child-->>Runtime: FromChild::TouchRes
    alt reply within 50 ms
        Runtime-->>App: consume or not according to consumed
    else reply timeout
        Runtime-->>App: treated as not consumed, plugin not killed
    end
    Note over App,Runtime: taps on the top back row (y < oy) are not sent to the plugin<br/>the UI can still go back normally
```

- **Touch** (`skyward/src/input.rs` → `skyward-ui/src/app/input.rs`, only on `Screen::PlugInRuntime`):

  - The lower layer already supports multi-touch: changes within one `SYN_REPORT` are returned all at once by `Slots::report()` and are now wrapped as `Event::TouchFrame(Vec<Touch>, at)` instead of being split into per-finger events.

  - Origin `(ox, oy) = (margin, content_top(theme))`.

  - `App::touch()` is still the single-finger entry point and internally forwards to `App::touches()`; after handling a whole frame, `touches()` calls `plugin_runtime::touch_frame()` only once.

  - `plugin_touches: BTreeSet<u32>` records all fingers currently held by the plugin (changed from the original `plugin_touch: Option<u32>`):

    - `Touch::Down` landing at `y >= oy` → added to the set, `kind: 0`.
    - `Touch::Move` with the finger in the set → `kind: 1`, coordinates minus `(ox, oy)`.
    - `Touch::Up` with the finger in the set → removed, `kind: 2`, coordinates `(0, 0)`.
    - Fingers landing on the top back row still go to the UI, so `<` back works normally.

  - `TouchEvent` gained `finger` (touch panel slot index) and `count` (number of fingers the plugin currently holds; for `up`, the count after removal). Both fields fit in the original 3 bytes of padding, so the struct is still 12 bytes and the `kind/x/y` offsets are unchanged; old plugins read it correctly without recompiling.

  - The parent sends `ToChild::TouchFrame`; the child calls the same `exports.touch` in order and replies once with `TouchRes` based on "any finger consumed it". One gesture is a single IPC round trip.

  - The 50 ms reply window and the unload-on-death logic are unchanged; if the plugin does slow synchronous work inside the touch callback, it can still time out.

#### Keys

```mermaid
sequenceDiagram
    autonumber
    participant Input as app/input.rs
    participant Runtime as plugin_runtime (parent)
    participant Child as plugin-host (child)
    participant Plugin as payload.so

    Input->>Runtime: key code Back or VolumeUp or VolumeDown or Power
    Runtime->>Runtime: map to KEY_BACK 1 / 2 / 3 / 4
    Runtime->>Child: ToChild::Key
    Child->>Plugin: exports.key(instance, code)
    Plugin-->>Child: consumed 0 or 1
    Child-->>Runtime: FromChild::KeyRes
    alt consumed == 1
        Runtime-->>Input: UI does not handle it
    else Back and consumed == 0
        Runtime-->>Input: run Action::Back, nav.rs leaves the page
    end
```

- **Keys** (`app/input.rs`):

  - `Back → KEY_BACK(1)`, `VolumeUp → 2`, `VolumeDown → 3`, `Power → 4`.
  - Sent to the plugin first as `ToChild::Key`; if `consumed == 1`, the UI does not handle it.
  - If `Back` is not consumed, `Action::Back` runs, `nav.rs` leaves the page and calls `unload()`.

### 4.4 Network requests

A plugin can only use the network indirectly through `HostApi::http_get` / `http_poll` (by convention, it does not open sockets itself):

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host (child)
    participant Runtime as plugin_runtime (parent)
    participant Net as plugin_net

    Plugin->>Child: HostApi::http_get(url)
    Child->>Runtime: FromChild::HttpGetReq
    alt caps.network is set
        Runtime->>Net: plugin_net::get(url)
        Net-->>Runtime: id
    else no network permission
        Runtime->>Runtime: do not call plugin_net::get, return id 0
    end
    Runtime-->>Child: ToChild::HttpGet with req and id
    Child-->>Plugin: return id
    Plugin->>Child: HostApi::http_poll(id, buf, cap)
    Child->>Runtime: FromChild::HttpPollReq
    Runtime->>Net: plugin_net::poll
    Net-->>Runtime: -1 or -2 or -3 or byte count
    Runtime-->>Child: ToChild::HttpPoll with req, code, buf
    Child-->>Plugin: return code
    Note over Runtime,Plugin: without network permission id is 0<br/>a later http_poll gets -3
```

`plugin_net` constraints:

- only `http://` and `https://` are accepted;
- URL length at most 2048 bytes;
- response body at most 64 KB (`LIMIT = 64 << 10`);
- each GET starts a background thread and notifies the UI through the `teller/told` wakeup pipe;
- DNS and TLS are held entirely by the parent; the plugin does not need its own TLS.

`http_poll(id, buf, cap)` return codes:

| Return value | Meaning |
| --- | --- |
| `-1` | answer still in flight |
| `-2` | request failed; `buf` holds a UTF-8 error reason |
| `-3` | unknown id, or the answer has already been taken |
| `>= 0` | number of bytes written to `buf` |

The only network gate is the `FromChild::HttpGetReq` branch in the parent's `pump()`:

```rust
let id = if a.caps.network() { plugin_net::get(&url) } else { 0 };
let _ = send(a, ToChild::HttpGet { req, id });
```

Without the `network` permission, `plugin_net::get()` is not called and `id = 0` is returned directly; a later `http_poll(0, ...)` from the plugin gets `-3`.

### 4.5 File requests

`HostApi` gained 6 handle-based file callbacks. The child turns them into synchronous IPC requests, all handled by `answer_file()` inside the parent's `pump()`:

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host (child)
    participant Runtime as plugin_runtime (parent)

    Plugin->>Child: HostApi::file_open(path, flags)
    Child->>Runtime: FromChild::FileOpenReq
    Runtime->>Runtime: resolve_path and open_file
    alt success
        Runtime-->>Child: ToChild::FileOpen with handle
        Child-->>Plugin: return handle
    else path denied or open failed
        Runtime-->>Child: ToChild::FileOpen with a negative error code
        Child-->>Plugin: return FILE_DENIED or FILE_IO
    end
    Plugin->>Child: file_read or file_write or file_seek
    Child->>Runtime: corresponding File request
    Runtime->>Runtime: operate on the File in the HashMap
    Runtime-->>Child: corresponding reply
    Child-->>Plugin: return result
    Plugin->>Child: file_close or file_remove
    Child->>Runtime: corresponding request
    Runtime-->>Child: reply code
    Child-->>Plugin: return result
    Note over Runtime: a.files maps FileHandle to File<br/>next_handle increments from 1
```

- The parent keeps open files in a `HashMap<FileHandle, File>`; `next_handle` increments from 1 and never uses 0.

- The plugin only receives an opaque integer handle and never sees the real path.

- The file root is decided by `file_root(&caps, dir)`:

  - **with `storage`**: root = `/`;
  - **without `storage`**: root = the installed plugin directory (usually `/sdcard/skyward/plugins/<id>`).

- Path resolution rules for `resolve_path()` are in section 7.3.

- The parent answers file requests directly in `pump()` and updates `last_reply` after answering.

- For `file_read`, the parent allocates `vec![0u8; cap]` and reads into it; the child then copies `min(code, cap, actual returned length)` bytes into the plugin's buffer.

- The file interface provides open, read, write, seek, close, and delete; directory enumeration and metadata come from the callbacks in the next section. There is still **no** interface for writing directories, such as creating directories or renaming.

### 4.6 Directory enumeration and stat

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host (child)
    participant Runtime as plugin_runtime (parent)

    Plugin->>Child: HostApi dir_open(path)
    Child->>Runtime: FromChild DirOpenReq
    Runtime->>Runtime: resolve_path and read_dir
    Runtime-->>Child: ToChild DirOpen with handle
    Child-->>Plugin: return handle or a negative error
    Plugin->>Child: HostApi dir_next(handle, buf, cap)
    Child->>Runtime: FromChild DirNextReq
    Runtime->>Runtime: take one entry from ReadDir and check name length
    alt name fits
        Runtime-->>Child: DirNext status 1 with name bytes
    else buffer too small
        Runtime-->>Child: DirNext FILE_NAME_TOO_LONG with name_len
    else end reached
        Runtime-->>Child: DirNext status 0
    end
    Child-->>Plugin: fill DirEntry and name
    Plugin->>Child: HostApi stat(path, info)
    Child->>Runtime: FromChild StatReq
    Runtime->>Runtime: resolve_path and fs metadata
    Runtime-->>Child: ToChild Stat with kind, size, modified
    Child-->>Plugin: fill FileStat
    Plugin->>Child: HostApi dir_close(handle)
    Child->>Runtime: FromChild DirCloseReq
    Runtime-->>Child: ToChild DirClose
```

`dir_open` and `stat` use the same `resolve_path()` and `file_root()` as the file callbacks; symlinks are reported as `KIND_OTHER` during enumeration and are not followed.

### 4.7 Bitmap drawing (option B)

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host (child)
    participant Runtime as plugin_runtime (parent)
    participant Canvas as Canvas

    Plugin->>Plugin: read the file and decode it to RGBA8 itself
    Plugin->>Child: HostApi bitmap_draw with pixel pointer and length
    Child->>Child: check len == src_w * src_h * 4
    Child->>Runtime: binary frame: 0x00, header length, data length, JSON header, RGBA
    Runtime->>Runtime: Decoder keeps a partial frame until complete
    Runtime->>Runtime: nearest-neighbor scale to the destination size
    Runtime->>Canvas: blit into the plugin rectangle
    Note over Runtime,Canvas: 64 MiB limit per image<br/>the bitmap overwrites the destination rectangle, preserving alpha
```

### 4.8 Exit and failure handling

```mermaid
stateDiagram-v2
    state "Not loaded" as Idle
    state "Loading" as Loading
    state "Running" as Running
    state "Unloading" as Unloading

    [*] --> Idle
    Idle --> Loading: load
    Loading --> Running: Ready received
    Loading --> Idle: Failed or 3-second timeout
    Running --> Running: touch/key reply timeout, treated as not consumed
    Running --> Unloading: unload, frame timeout, or channel closed
    Unloading --> Idle: kill and wait complete
```

| Scenario | Parent behavior |
| --- | --- |
| Leaving the plugin page normally (`nav.rs`) | Calls `plugin_runtime::unload()`: first `plugin_net::clear()`, sends `Shutdown`, waits at most 100 ms, then `kill`s and `wait`s if still alive |
| Waiting for `Ready` times out (3 seconds) | `kill` + `wait`; `load()` returns an error |
| Touch/key reply timeout (50 ms) | Treated as not consumed by the plugin; the plugin is not killed |
| Frame timeout (`last_reply` not updated for 2 seconds) | Marked dead, `unload()`, `draw()` returns `false` |
| Child exits on its own | Detected by `try_wait()` in `pump()` or by reading EOF; error set and cleaned up |
| Child channel closed | Read returns `None`; error set and cleaned up |
| Child reports `Failed` | Error set, cleaned up, back to the list |

`ui.rs::plugin_runtime_told(now)` runs every main-loop iteration:

1. Drains `take_warning()` one by one → `app.notify()`;
2. Takes `take_error()` → `app.notify()`, and if currently on the plugin running page, `app.go_back(now)`.

**Current implementation detail**: `unload()` always clears `ERROR` and `WARNINGS` at the end, and `draw()`/`touch()`/`key()` call `unload()` immediately when they find the child dead. So if the error was set inside one of those three functions, it may already have been cleared by `unload()` before `take_error()` runs; in that case the page goes back and `pages.rs` shows the `RUNTIME_EMPTY` placeholder text. Load-stage failures go through `act.rs`'s `say(&why)` and are not affected.

---

## 5. ABI v1: the C boundary

Entry symbol: `skyward_plugin_entry`, of type:

```rust
unsafe extern "C" fn() -> *const PluginExports
```

Both sides must verify `version == ABI_VERSION`; currently `ABI_VERSION = 1`.

### 5.1 `HostApi` (provided by the host to the plugin)

| Field | Prototype / role | Child-side implementation |
| --- | --- | --- |
| `version` | `u32`, fixed at 1 | constant |
| `fill_rect` | fill a rectangle | sends `FromChild::FillRect` |
| `fill_round_rect` | fill a rounded rectangle | sends `FromChild::FillRoundRect` |
| `text` | draw UTF-8 text (baseline coordinates) | sends `FromChild::Text` |
| `text_width` | measure text width | sends `TextWidthReq`, waits synchronously for `ToChild::TextWidth` |
| `http_get` | start a background GET, returns id or 0 | sends `HttpGetReq`, waits synchronously for `ToChild::HttpGet` |
| `http_poll` | collect a GET result | sends `HttpPollReq`, waits synchronously for `ToChild::HttpPoll` |
| `file_open` | open a file, returns a handle or a negative error code | sends `FileOpenReq`, waits synchronously |
| `file_read` | read a file | sends `FileReadReq`, waits synchronously |
| `file_write` | write a file | sends `FileWriteReq`, waits synchronously |
| `file_seek` | move the read/write position | sends `FileSeekReq`, waits synchronously |
| `file_close` | close a handle | sends `FileCloseReq`, waits synchronously |
| `file_remove` | delete a file | sends `FileRemoveReq`, waits synchronously |
| `dir_open` | open a directory, returns a `DirHandle` | sends `DirOpenReq`, waits synchronously |
| `dir_next` | get the next entry, fills `DirEntry` and the name | sends `DirNextReq`, waits synchronously |
| `dir_close` | close a directory handle | sends `DirCloseReq`, waits synchronously |
| `stat` | fill `FileStat` | sends `StatReq`, waits synchronously |
| `bitmap_draw` | draw an RGBA8 bitmap decoded by the plugin itself | writes a binary frame, asynchronous |
| `locale` | read the user's chosen locale as UTF-8 (`zh_CN`, `zh_TW`, `en`, ...); `cap == 0` returns the needed length | sends `LocaleReq`, waits synchronously for `ToChild::Locale` |

All child-side C callbacks are wrapped in `catch_unwind` so a Rust panic cannot cross the FFI boundary.

#### Locale constants and lifetime

| Constant | Value | Meaning |
| --- | --- | --- |
| `LOCALE_ERROR` | `-1` | the request failed, or `buf` was null with `cap > 0` |
| `LOCALE_TOO_LONG` | `-6` | `cap` was too small; call again with `cap == 0` to learn the needed byte count |

The parent takes a snapshot of `skyward_plugin::locale_for(state.lang.tag())` when `plugin_runtime::load()` starts the child and answers `LocaleReq` from that snapshot (no permission required). The locale is a `plugin.json` `localizations` key such as `zh_CN`, `zh_TW`, `en`, `de_DE`, or `pt_BR`, matching the language used for the plugin's name and summary in the recovery UI. Because choosing a language happens on the Settings → Language page, which always leaves `Screen::PlugInRuntime` and unloads the child first, a running plugin never outlives the locale it was started with.

> Note: the earlier `now` callback has been removed from `HostApi`; plugins should get the time themselves via `std::time` (`Instant` is recommended for animation).

#### File constants

| Constant | Value | Meaning |
| --- | --- | --- |
| `FILE_READ` | `1 << 0` | read |
| `FILE_WRITE` | `1 << 1` | write |
| `FILE_APPEND` | `1 << 2` | append |
| `FILE_CREATE` | `1 << 3` | create if missing |
| `FILE_TRUNCATE` | `1 << 4` | truncate on open |
| `FILE_SEEK_SET` | `0` | from the start of the file |
| `FILE_SEEK_CUR` | `1` | from the current position |
| `FILE_SEEK_END` | `2` | from the end of the file |
| `FILE_DENIED` | `-1` | path denied by policy |
| `FILE_IO` | `-2` | I/O error or failure |
| `FILE_BAD_HANDLE` | `-3` | invalid handle |
| `FILE_NAME_TOO_LONG` | `-4` | name buffer too small; `DirEntry::name_len` is the required size |
| `FILE_BAD_ARG` | `-5` | invalid argument or pointer |

`FileHandle` and `DirHandle` are both `i64`. `file_open` must carry at least one of `FILE_READ` or `FILE_WRITE`; otherwise the parent returns `FILE_DENIED`.

#### Directory and bitmap constants

| Constant | Value | Meaning |
| --- | --- | --- |
| `KIND_FILE` | `1` | regular file |
| `KIND_DIR` | `2` | directory |
| `KIND_OTHER` | `3` | other entries, including symlinks |
| `IMAGE_OK` | `0` | bitmap written to IPC |
| `IMAGE_BAD` | `-1` | invalid argument or size |
| `IMAGE_IO` | `-2` | writing to the channel failed |
| `IMAGE_TOO_LARGE` | `-3` | exceeds the 64 MiB limit |

`DirEntry` and `FileStat` are both `#[repr(C)]` 24-byte structs; `name` uses a plugin-provided buffer and does not need to be UTF-8 or NUL-terminated.

### 5.2 `PluginExports` (provided by the plugin to the host)

| Field | Role |
| --- | --- |
| `version` | must be 1 |
| `create(host) -> *mut c_void` | create the instance and store the `HostApi` pointer |
| `destroy(instance)` | destroy the instance; called from `Loaded::drop` |
| `render(instance, data, w, h)` | draw one frame; the child passes `data = null` |
| `touch(instance, event) -> u8` | return 1 if consumed |
| `key(instance, code) -> u8` | return 1 if consumed; if `Back` is not consumed, recovery leaves the plugin page |

`TouchEvent`:

```rust
#[repr(C)]
struct TouchEvent {
    kind: u8,   // 0 = down, 1 = move, 2 = up
    finger: u8, // touch panel slot index; may be reused by another finger after up
    count: u8,  // fingers the plugin currently holds; for up, the count after removal
    _pad: [u8; 1],
    x: f32,
    y: f32,
}
```

`finger` and `count` occupy the old version's 3 bytes of padding, so `TouchEvent` is still 12 bytes and the `kind/x/y` offsets are unchanged. Plugins can construct it with `TouchEvent::new()` without knowing about `_pad`. To implement a pinch gesture yourself, record each finger's position keyed by `finger`; do not assume slot 0/1 permanently represent the same finger. Coordinates are local to the plugin rectangle; colors are `0xAARRGGBB`.

### 5.3 Layout and compatibility

- On a 64-bit target (the test values from the three example plugins):

  - `offset_of!(HostApi, fill_rect) == 8`
  - `offset_of!(HostApi, file_open) == 56`
  - `offset_of!(HostApi, dir_open) == 104`
  - `offset_of!(HostApi, bitmap_draw) == 136`
  - `offset_of!(HostApi, locale) == 144`
  - `size_of::<HostApi>() == 152`
  - `size_of::<TouchEvent>() == 12`, `offset_of!(TouchEvent, finger) == 1`, `count == 2`, `x == 4`, `y == 8`
  - `ABI_VERSION == 1`

- The file callbacks are appended at the end of `HostApi`, but `now` was removed from the middle, so **the offsets of every field after it (`http_get`, `http_poll`, `file_*`) all moved forward by 8 bytes**.

- So although the version number is still 1 and new callbacks are still appended at the end, old plugins can read their original fields on a new host, but **a new plugin calling appended callbacks on an old host reads out of bounds**. Plugins using the new callbacks must be rebuilt/deployed together with the current host; the three example plugins under `skyward_plugin_example` have been synced to the new `abi.rs`.

---

## 6. IPC protocol

### 6.1 Transport

```mermaid
flowchart LR
    Runtime["plugin_runtime (parent)"] -->|write + flush| ToChild["to_child pipe<br/>parent writes, child reads"]
    ToChild --> Bridge["plugin_host (child)"]
    Bridge -->|write + flush| FromChild["from_child pipe<br/>child writes, parent reads"]
    FromChild --> Runtime
    Note["ordinary messages are UTF-8 JSON lines<br/>bitmaps are length-prefixed binary frames"]
```

- Ordinary messages are one JSON object per line, UTF-8, terminated by `\n`.

- Bitmaps use a second frame type: `0x00` + 4-byte JSON header length + 8-byte RGBA length + JSON header + raw RGBA. Limit: 64 MiB per image.

- Uses `serde_json`, with `#[serde(tag = "t", rename_all = "snake_case")]` to distinguish message types.

- The parent writes `to_child` and reads `from_child`; the child does the opposite.

- `ipc::write()` and `ipc::write_bitmap()` `flush()` after writing; `ipc::read()` returns `Ok(None)` at EOF.

- The parent's `ipc::Decoder` keeps an incomplete JSON line or binary frame so it can assemble messages across non-blocking reads; the child uses byte-at-a-time `ipc::read()`, so later messages are never left in a discarded buffer.

- Each side maintains its own incrementing request id (the child's `NEXT_REQ` starts at 1 and wraps back to 1 after `u32::MAX`; the parent uses `plugin_net`'s own id space and the file/directory handle space).

- While the child's `ask()` waits for a specific reply, any other messages it reads first are stashed in the `WAITING` queue and picked up later by the main loop or the next `ask()`; messages are not dropped.

> Serialization note: HTTP bodies and file read/write buffers are still serialized directly with `serde_json` as JSON number arrays; only the new bitmap data uses binary frames.

### 6.2 Parent → child: `ToChild`

| Message | Fields | Meaning |
| --- | --- | --- |
| `frame` | `id, w, h` | request rendering one frame; `id` is echoed in `frame_done` |
| `touch` | `kind, finger, count, x, y` | forward a single finger event (kept for the old single-event call) |
| `touch_frame` | `points: Vec<TouchPoint>` | forward all fingers from one `SYN_REPORT` at once; `TouchPoint` fields are `kind, finger, count, x, y` |
| `key` | `code` | forward a key code |
| `text_width` | `req, width` | reply to `text_width_req` |
| `http_get` | `req, id` | reply to `http_get_req`; `id = 0` means denied or could not start |
| `http_poll` | `req, code, buf` | reply to `http_poll_req` |
| `file_open` | `req, handle` | reply to `file_open_req`; `handle` is negative on error |
| `file_read` | `req, code, buf` | reply to `file_read_req`; `code` is bytes read, 0 (EOF), or a negative error |
| `file_write` | `req, n` | reply to `file_write_req` |
| `file_seek` | `req, pos` | reply to `file_seek_req` |
| `file_close` | `req, code` | reply to `file_close_req` |
| `file_remove` | `req, code` | reply to `file_remove_req` |
| `dir_open` | `req, handle` | reply to `dir_open_req`; `handle` is negative on error |
| `dir_next` | `req, status, kind, name_len, name, size, modified` | reply to `dir_next_req`; `status` is 1/0/negative error |
| `dir_close` | `req, code` | reply to `dir_close_req` |
| `stat` | `req, status, kind, size, modified` | reply to `stat_req` |
| `locale` | `req, text` | reply to `locale_req`; `text` is the `localizations` key chosen at load time |
| `shutdown` | — | ask the plugin to exit and unload the shared library |

### 6.3 Child → parent: `FromChild`

| Message | Fields | Meaning |
| --- | --- | --- |
| `ready` | — | shared library loaded, instance created |
| `failed` | `why` | load failure reason; the child exits after sending |
| `frame_done` | `id` | one frame finished drawing |
| `fill_rect` | `x, y, w, h, color` | drawing command |
| `fill_round_rect` | `x, y, w, h, r, color` | drawing command |
| `text` | `x, baseline, px, color, text` | drawing command |
| `text_width_req` | `req, px, text` | request to measure text width |
| `http_get_req` | `req, url` | request to start a GET |
| `http_poll_req` | `req, id, cap` | request to collect a GET result |
| `file_open_req` | `req, path, flags` | request to open a file |
| `file_read_req` | `req, handle, cap` | request to read a file |
| `file_write_req` | `req, handle, buf` | request to write a file |
| `file_seek_req` | `req, handle, offset, whence` | request to move the position |
| `file_close_req` | `req, handle` | request to close a handle |
| `file_remove_req` | `req, path` | request to delete a file |
| `dir_open_req` | `req, path` | request to open a directory |
| `dir_next_req` | `req, handle, name_cap` | request for the next entry, with the name buffer size |
| `dir_close_req` | `req, handle` | request to close a directory handle |
| `stat_req` | `req, path` | request for file metadata |
| `locale_req` | `req, cap` | request for the locale chosen when the plugin started |
| `bitmap_draw` | `req, x, y, w, h, src_w, src_h` + binary RGBA | draw a bitmap decoded by the plugin itself |
| `touch_res` | `consumed` | whether touch was consumed; for `touch_frame`, whether any finger in the frame consumed it |
| `key_res` | `consumed` | whether the key was consumed |
| `warning` | `text` | child warning; the child currently never sends this itself, unknown-permission warnings are produced directly by the parent |

### 6.4 Timing constraints for synchronous callbacks

`text_width`, `http_get`, `http_poll`, all `file_*`, `dir_*` / `stat`, and `locale` **block waiting for a reply** on the child side (`ask()`), so where they are called matters:

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Bridge as HostApi forwarding stubs
    participant Runtime as plugin_runtime (parent)

    Plugin->>Bridge: call text_width, http_get, http_poll, or a file callback
    Bridge->>Bridge: ask blocks waiting for the specific reply
    Bridge->>Runtime: write the corresponding FromChild request
    Runtime->>Runtime: pump handles the request and replies with ToChild
    Runtime-->>Bridge: ToChild reply
    Bridge-->>Plugin: return result
    Note over Bridge,Runtime: http_get and file requests are handled immediately in pump<br/>text_width_req is only answered during draw's pending replay
```

- `http_get_req`, `http_poll_req`, `locale_req`, and file/directory requests are handled immediately in the parent's `pump()`:

  - calling them inside `render()` completes normally;
  - calling them inside a `touch()` / `key()` callback also works, because the parent's `wait_for()` loop also calls `pump()`, as long as it finishes within the 50 ms reply window; slower file operations may cause this input to be treated as not consumed.

- `text_width_req` is only answered during the `pending` replay stage of `draw()`, so it **should be called inside `render()`**; calling it inside `touch()` / `key()` cannot get an answer within the 50 ms window.

- Calling any synchronous callback during `create()` makes the child block waiting for the parent's reply while the parent is blocked waiting for `Ready`, eventually triggering the 3-second load timeout. So **do not call these callbacks in `create()`**.

---

## 7. Permission model

### 7.1 Where permissions come from

Permissions are read only from `plugin.json` in the **installed plugin's own directory**:

```text
/sdcard/skyward/plugins/<id>/plugin.json
```

`capabilities_from_dir(dir)` reads that file and calls `capabilities(&manifest.permissions)` to convert it into capability bits. The store catalog and remote manifests are only used for detail-page text and install decisions; they **take no part in authorization**.

```mermaid
flowchart TD
    Manifest["plugin.json in the install directory"] --> Parse["capabilities_from_dir parses permissions"]
    Parse --> Net{"contains network?"}
    Parse --> Storage{"contains storage?"}
    Parse --> Preset{"contains display or touch-input?"}
    Parse --> Unknown{"contains an unknown string?"}
    Net -->|yes| NetAllow["CAP_NETWORK<br/>HostApi may start HTTP(S) GETs"]
    Net -->|no| NetDeny["no CAP_NETWORK<br/>parent denies http_get"]
    Storage -->|yes| RootAll["CAP_STORAGE<br/>file root is /"]
    Storage -->|no| RootSelf["no CAP_STORAGE<br/>file root is the plugin install directory"]
    Preset -->|yes| Known["kept as a known permission<br/>not used as an extra gate"]
    Unknown -->|yes| Warn["ignored with a warning<br/>ignoring unknown plug-in permission<br/>plugin loads normally"]
```

| Permission string | Result |
| --- | --- |
| `network` | sets `CAP_NETWORK`, allowing HTTP(S) GETs through `HostApi` |
| `storage` | sets `CAP_STORAGE`; the file-callback root is `/` |
| `display` | known name, but this is a page capability every plugin has; not used as a gate |
| `touch-input` | same as above |
| any other string | ignored, with the warning `ignoring unknown plug-in permission: <name>`; the plugin loads normally |

### 7.2 The `network` gate

The only network gate is the `HttpGetReq` branch in the parent's `pump()` (see section 4.4):

- with `CAP_NETWORK`: call `plugin_net::get(url)` (still subject to URL length, scheme, and background-thread limits);
- without `CAP_NETWORK`: no request is sent; `id = 0` is returned directly.

`http_poll_req` does not check permissions again, because a denied request never gets a valid id.

### 7.3 `storage` and file path rules

`file_root`:

- `CAP_STORAGE` set → root `/`;
- not set → root is the plugin install directory `dir` (the same level as `plugin.json` and the payload).

`file_open`, `file_remove`, `dir_open`, and `stat` all call `resolve_path(root, raw)` first, so directory enumeration and metadata are bound by the same root. The checks in `resolve_path(root, raw)`, in order:

```mermaid
flowchart TD
    Start["resolve_path(root, raw)"] --> Utf8{"valid UTF-8 with no NUL?"}
    Utf8 -->|no| Denied["FILE_DENIED"]
    Utf8 -->|yes| DotDot{"does any path component contain .. ?"}
    DotDot -->|yes| Denied
    DotDot -->|no| Abs{"absolute path while root is not / ?"}
    Abs -->|yes| Denied
    Abs -->|no| Join["join under root and normalize by component"]
    Join --> Exists{"does the target exist?"}
    Exists -->|yes| Canon["canonicalize the target"]
    Canon --> InRoot{"under canonicalize(root)?"}
    InRoot -->|no| Denied
    InRoot -->|yes| Ok["return the normalized path"]
    Exists -->|no| Parent["canonicalize the parent directory"]
    Parent --> ParentErr{"I/O error?"}
    ParentErr -->|yes| IoErr["FILE_IO"]
    ParentErr -->|no| Last{"parent under root<br/>and last component not a symlink?"}
    Last -->|no| Denied
    Last -->|yes| Ok
```

Actually opening the file, `open_file`:

- must carry `FILE_READ` or `FILE_WRITE`, otherwise `FILE_DENIED`;
- flags are mapped to `OpenOptions` (read / write / append / create / truncate);
- an open failure returns `FILE_IO` (the specific errno is not returned).

### 7.4 Security boundary (important)

This is currently an **API-level policy, not a kernel-level sandbox**:

- The child and parent run under the **same UID (root)** with no privilege drop; there is no seccomp, Landlock, chroot, or mount namespace.

- Plugin native code calling `socket()` / `connect()` directly can bypass the `network` gate; calling `open()` / `write()` directly can bypass the `storage` path restrictions (equivalent to having the recovery process's file permissions directly).

- File callbacks execute in the parent (root), so a plugin with `storage` can use `HostApi` to access any file on the device that recovery can read and write.

- `resolve_path` only constrains paths accessed through `HostApi`; it does not restrict the plugin's direct syscalls.

- No UID drop or kernel-level blocking is provided yet; that is a direction for later hardening (for example seccomp blocking sockets, per-plugin UIDs, Landlock / `openat2(RESOLVE_BENEATH)`).

---

## 8. Timeouts and failure parameters

| Constant | Value | Purpose |
| --- | --- | --- |
| `READY_TIMEOUT` | 3 seconds | waiting for the child to send `Ready` |
| `REPLY_TIMEOUT` | 50 ms | waiting for `TouchRes` / `KeyRes` |
| `FRAME_TIMEOUT` | 2 seconds | `last_reply` not updated for longer than this means the plugin is judged stuck |
| Shutdown grace | 100 ms | after `unload()` sends `Shutdown`, wait for the child to exit on its own; on timeout, `kill` |

`last_reply` is updated when:

- the child sends `FrameDone`;
- the parent answers a `TextWidth` / HTTP / file request;
- the parent receives a `Warning`.

Failure cleanup uniformly goes through `unload()`: `plugin_net::clear()` → send `Shutdown` → wait/`kill` → `wait` → clear `ERROR` and `WARNINGS`.

---

## 9. When `/sdcard` is noexec

`plugin_host::load()` first tries `dlopen(original path)` directly. If that fails (whatever the reason; commonly `/sdcard` is mounted `noexec`), the child:

```mermaid
flowchart TD
    Start["plugin_host::load"] --> Direct["dlopen the original path"]
    Direct --> DirectOk{"dlopen succeeds?"}
    DirectOk -->|yes| Sym["dlsym to get skyward_plugin_entry"]
    DirectOk -->|no| RuntimeDir["runtime_dir computes the copy directory<br/>/data/local/tmp/skyward/plugin/id"]
    RuntimeDir --> Clean["delete any leftover directory of the same name first"]
    Clean --> Copy["copy_tree recursively copies the whole plugin directory"]
    Copy --> Rules["regular files get mode 0700 after copying<br/>symlinks and special files are skipped"]
    Rules --> CopyLoad["dlopen the payload of the same name in the copy"]
    CopyLoad --> CopyOk{"copy loads successfully?"}
    CopyOk -->|no| CopyFail["delete the whole copy and return an error"]
    CopyOk -->|yes| Sym
    Sym --> Version["check version and call exports.create"]
    Version --> Ready["send FromChild::Ready"]
    Ready --> Run["run the plugin, using HostApi"]
    Run --> Unload["destroy and dlclose"]
    Unload --> Cleanup["delete the copy directory, if one was created"]
    Cleanup --> Done["child exits"]
    CopyFail --> Failed["delete the copy and report failure"]
```

1. The copy directory is computed with `runtime_dir(plugin_dir)`:
   `/data/local/tmp/skyward/plugin/<id>`
   where `<id>` comes from the plugin folder name and must pass `safe_id()` (non-empty, not `.`/`..`, only alphanumerics and `- _ .`).

2. Any leftover directory of the same name from a previous run is deleted first.

3. `copy_tree(plugin_dir, dest)` copies recursively:

   - subdirectories are created with `create_dir_all`;
   - regular files are copied with `fs::copy` and set to mode `0700` afterwards;
   - **symlinks and special files are skipped** (links are not followed out of the plugin directory).

4. The payload of the same name in the copy directory is `dlopen`ed again; if the copy has no payload or loading still fails, the whole copy is deleted and an error is returned.

5. Shared library lifetime:

   - `Library`'s `Drop`: after `dlclose`, deletes the whole copy directory;
   - `Loaded`'s `Drop`: calls the plugin's `destroy(instance)` first; fields are released in order, and only then does `Library` `dlclose` and clean up the copy.

   So if loading fails at `dlsym`, version check, or `create`, an already-created copy is cleaned up as well.

Notes:

- What is copied now is the **whole plugin folder**, not a single `.so`; helper `.so` files, resources, and config files placed in the same directory all appear in the copy.

- The copy preserves the original folder structure; if the payload looks for helper shared libraries in the same directory via `$ORIGIN` (RUNPATH/RPATH), they resolve normally inside the copy.

- **The `HostApi` file root still points at the original install directory**, not the `/data/local/tmp` copy:

  - a plugin without `storage` reads and writes `/sdcard/skyward/plugins/<id>` through HostApi;
  - if the plugin writes into the copy directory with native APIs directly, that data disappears when the copy is deleted on exit;
  - the copy exists only so the loader/dynamic linker can execute and read same-directory files.

- If copying fails partway, an error is returned; the leftover directory is deleted before the next load.

---

## 10. UI wiring

```mermaid
flowchart LR
    Act["app/act.rs"] -->|load or say| Runtime["plugin_runtime"]
    Panel["input.rs / slots.rs"] -->|Event::TouchFrame| App["app/input.rs"]
    App -->|touch_frame and key| Runtime
    Nav["app/nav.rs"] -->|unload| Runtime
    Pages["pages.rs::plugin_runtime"] -->|draw| Runtime
    Runtime -->|opens on success| Screen["Screen::PlugInRuntime"]
    Runtime -->|draw returns false| ErrorText["show error or RUNTIME_EMPTY"]
    Runtime --> Net["plugin_net"]
    UI["skyward ui.rs main loop"] -->|wait includes the plugin_net fd| Net
    UI -->|plugin_net_told triggers redraw| Runtime
    UI -->|plugin_runtime_told| Runtime
    Runtime -->|returns drawing commands| Canvas["Canvas redraw"]
```

- `app/act.rs`: `Action::PlugInView(index)` gets `runtime_path()` on the installed tab and calls `plugin_runtime::load()`; on success it `open`s `Screen::PlugInRuntime`, on failure it `say(&why)`s.

- `skyward/src/input.rs`: all fingers from each `SYN_REPORT` are wrapped as `Event::TouchFrame`, no longer split per finger.

- `app/input.rs`: touch on the running page first subtracts `(margin, content_top)` and fills in `finger/count`, then sends all fingers of the same frame to the plugin at once; keys are mapped to ABI key codes and given to the plugin first.

- `app/nav.rs`: leaving `Screen::PlugInRuntime` calls `plugin_runtime::unload()` and clears held-touch state.

- `pages.rs::plugin_runtime()`: calls `plugin_runtime::draw()` every frame; if it returns `false`, shows `plugin_runtime::error()` or the `RUNTIME_EMPTY` text centered.

- `skyward/src/ui.rs`:

  - `begin()` calls `plugin_net::start(self.servers.clone())`;
  - the main loop's `wait()` fd list includes `plugin_net::fd()`;
  - `plugin_net_told()` receiving a network wakeup calls `redraw()`;
  - `plugin_runtime_told()` drains warnings and error notices, leaving the running page when needed.
