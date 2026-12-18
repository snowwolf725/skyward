# Skyward 插件架構說明（Mermaid 版）

> 本檔與 `PLUGIN_ARCHITECTURE.md` 內容對應，將原本的文字示意圖改為 Mermaid 圖表。
> 適用範圍：`feat-plugin` 分支目前實作（一期 + HostApi 檔案、目錄、stat 與點陣圖介面）。
> 核心設計：**外掛在獨立子行程中執行**，主行程不 `dlopen` 外掛；外掛的繪圖、輸入、網路、檔案與目錄存取都經由 `HostApi` + IPC 向主行程申請。
> 目前仍維持 `ABI_VERSION = 1`；尚未導入 seccomp、Landlock、降 UID、掛載命名空間等核心層沙箱。

---

## 1. 設計目標與現況

1. **崩潰隔離**：外掛段錯誤、panic、死循環或直接退出，只會影響自己的子行程；主行程透過 IPC 通道中斷感知，終止子行程並回到外掛列表。
2. **權限由主行程決定**：以已安裝外掛目錄內的 `plugin.json` 為權限來源，主行程決定是否允許網路請求，以及檔案介面的根目錄範圍。
3. **ABI 相容**：`ABI_VERSION` 維持 1，`PluginExports` 不變；`HostApi` 只在尾端依次追加檔案、目錄/stat 與點陣圖回調。
4. **佔用最小系統資源**：不新增獨立 helper ELF，直接以同一個 `skyward` 執行檔的隱藏子命令 `plugin-host` 啟動子行程。

一句話概括：

> 主行程持有顯示、輸入、socket 與檔案系統；外掛只拿一條 IPC 通道，所有能力都必須透過 `HostApi` 回調向主行程申請。

---

## 2. 原始碼地圖

| 檔案                                                     | 作用                                                                 |
| ------------------------------------------------------ | ------------------------------------------------------------------ |
| `crates/skyward-plugin/src/abi.rs`                     | C ABI v1：`HostApi`（含檔案、目錄、stat 與點陣圖回調）、`PluginExports`、`TouchEvent`、權限常數 |
| `crates/skyward-plugin/src/ipc.rs`                     | 父子行程之間的 JSON 行協議與點陣圖二進位幀：`ToChild` / `FromChild`                   |
| `crates/skyward-plugin/src/lib.rs`                     | 目錄發現、`plugin.json` 解析、`Capabilities` 權限位、`copy_tree`、`runtime_dir` |
| `crates/skyward-ui/src/plugin_runtime.rs`              | **父行程側**：啟動/監控子行程、回放繪圖、轉發輸入、代理網路與檔案、逾時與清理                          |
| `crates/skyward-ui/src/plugin_net.rs`                  | 父行程持有的 HTTP 橋：DNS、TLS、請求表與喚醒管道                                     |
| `crates/skyward/src/plugin_host.rs`                    | **子行程側**：`dlopen` 外掛、把 `HostApi` 回調轉成 IPC 請求                       |
| `crates/skyward/src/main.rs`                           | 註冊隱藏子命令 `plugin-host`（僅 Android 建置）                                |
| `crates/skyward/src/ui.rs`                             | 主循環接入警告/錯誤提示；網路喚醒 fd；重繪外掛頁                                         |
| `crates/skyward/src/plugin_install.rs`                 | 套件下載、SHA-256/大小校驗、zip 解壓與原子安裝                                      |
| `crates/skyward/src/catalog.rs` / `plugin_manifest.rs` | 商店目錄與 manifest 下載；商店資料只用於顯示與安裝決策                                   |
| `crates/skyward-ui/src/pages.rs`                       | 外掛列表、詳情、鎖定頁與 `plugin_runtime` 運行頁                                  |
| `crates/skyward-ui/src/app/act.rs`                     | 點擊已安裝外掛 → `plugin_runtime::load()`                                 |
| `crates/skyward-ui/src/app/input.rs`                   | 執行頁觸控/按鍵座標轉換與轉發                                                    |
| `crates/skyward-ui/src/app/nav.rs`                     | 離開外掛執行頁 → `plugin_runtime::unload()`                               |
| `crates/skyward-ui/src/app/mod.rs`                     | `notify()` / `go_back()` 等主循環可用介面                                  |

---

## 3. 行程邊界

```mermaid
flowchart TB
    subgraph Parent["recovery 主行程"]
        Input["/dev/input/*"] --> UI["UI 主循環"]
        UI --> Runtime["plugin_runtime"]
        Runtime --> Canvas["Canvas / Fonts"]
        Runtime --> FS["檔案系統"]
        Runtime --> Net["plugin_net<br/>DNS / TLS / socket"]
    end

    subgraph Child["外掛子行程 skyward plugin-host"]
        Bridge["HostApi 轉發樁"]
        Payload["payload.so<br/>dlopen 於子行程位址空間"]
        Payload --> Bridge
        Bridge --> Payload
    end

    Runtime -->|to_child 父寫子讀| Bridge
    Bridge -->|from_child 子寫父讀| Runtime
```

關鍵點：

- 子行程**不開啟**顯示裝置與輸入裝置，也不持有 socket；它只有 stdin/stdout 兩條 IPC 通道。
- `payload.so` 只映射在子行程；父行程不保留任何外掛裸指標。
- 父行程的 UI 主循環把外掛通道當作一般頁面輪詢：每次 `draw()` 以及等待觸控/按鍵應答時呼叫 `pump()`；`plugin_net` 的喚醒 fd 納入主循環 `wait()`，答案到達會觸發重繪。
- 外掛原生程式碼若直接呼叫 `open()`/`socket()`，目前**沒有**核心層攔截；目前權限是 API 層策略，詳見第 7 節。

---

## 4. 生命週期

### 4.1 啟動與載入

呼叫鏈：`app/act.rs` → `plugin_runtime::load()` → `skyward plugin-host` → `plugin_host::run()`。

```mermaid
sequenceDiagram
    autonumber
    participant Act as app/act.rs
    participant Runtime as plugin_runtime 父行程
    participant Child as plugin-host 子行程
    participant Host as plugin_host::run
    participant Lib as 外掛動態庫

    Act->>Runtime: load(payload 路徑)
    Runtime->>Runtime: 先 unload 舊外掛
    Runtime->>Runtime: capabilities_from_dir(dir)
    Runtime->>Child: spawn plugin-host --plugin payload 路徑
    Runtime->>Runtime: 建立 to_child 與 from_child 兩對 UnixStream
    Child->>Host: 執行 plugin_host::run
    Host->>Lib: dlopen 原始路徑
    alt dlopen 成功
        Lib-->>Host: 動態庫已載入
    else dlopen 失敗
        Host->>Host: copy_tree 複製整個外掛目錄到 /data/local/tmp/skyward/plugin/id
        Host->>Lib: dlopen 副本中的同名 payload
    end
    Host->>Host: dlsym 取得 skyward_plugin_entry
    Host->>Host: 檢查 exports.version 等於 ABI_VERSION
    Host->>Lib: exports.create 取得 instance
    Lib-->>Host: 回傳 instance
    Host-->>Runtime: FromChild::Ready
    Runtime-->>Act: 成功，開啟 Screen::PlugInRuntime
    Note over Runtime,Act: 任一步失敗或 3 秒逾時<br/>kill 並 wait 子行程<br/>失敗原因回傳 act.rs 顯示
```

1. `Action::PlugInView(index)` 在「已安裝」分頁取得 `Entry::runtime_path()`，通常是  
   `/sdcard/skyward/plugins/<id>/<payload>`。
2. `plugin_runtime::load(path)`：
   - 先 `unload()` 舊外掛；
   - `dir = path.parent()`；
   - `capabilities_from_dir(dir)` 讀取 `dir/plugin.json`，得到 `Capabilities`；
   - 用 `std::env::current_exe()` 啟動：
     ```text
     <目前 recovery 執行檔> plugin-host --plugin <payload 路徑>
     ```
3. 父行程建立兩對 `UnixStream::pair()`：
   - `to_child` → 子行程 stdin（父寫子讀）；
   - `from_child` → 子行程 stdout（子寫父讀）。
4. 父行程對輸出流設 3 秒讀取逾時，等待第一則訊息：
   - `FromChild::Ready`：成功；
   - `FromChild::Failed { why }`：失敗；
   - EOF / 其他訊息 / 逾時：失敗。  
     成功後把輸出流改回阻塞模式再切換為非阻塞。
5. 子行程 `plugin_host::run()`：
   - 直接 `dlopen` 原始路徑；
   - 失敗時把整個外掛資料夾複製到 `/data/local/tmp/skyward/plugin/<id>`，再 `dlopen` 副本（見第 9 節）；
   - `dlsym("skyward_plugin_entry")` 取得 `PluginExports`；
   - 校驗 `exports.version == ABI_VERSION`；
   - 呼叫 `exports.create(&HOST)`；
   - 發送 `FromChild::Ready`。
6. 載入失敗：子行程送 `FromChild::Failed { why }` 後結束；父行程 `kill` + `wait` 並清掉子行程，`load()` 回傳錯誤。`act.rs` 以 `say()` 顯示原因，不進入執行頁。
7. 權限未知字串：`capabilities_from_dir()` 已在父行程產生警告，載入成功後寫入警告佇列；由主循環 `plugin_runtime_told()` 取出顯示為提示。**未知權限不會阻止載入**。

### 4.2 渲染一幀

`pages.rs::plugin_runtime()` 每幀呼叫：

```rust
plugin_runtime::draw(&mut canvas, fonts, ox, oy, w, h) -> bool
```

其中：

- `ox = theme.m.margin`
- `oy = plugin_runtime::content_top(theme)`（返回按鈕列下方再加 12dp）
- `w = screen_w - ox * 2`
- `h = screen_h - oy - bottom_margin`

```mermaid
sequenceDiagram
    autonumber
    participant Pages as pages.rs
    participant Runtime as plugin_runtime 父行程
    participant Child as plugin-host 子行程
    participant Plugin as payload.so

    Pages->>Runtime: draw(canvas, fonts, ox, oy, w, h)
    Runtime->>Runtime: 檢查外掛存活與 FRAME_TIMEOUT 2 秒
    Runtime->>Child: ToChild::Frame 含 id 與寬高
    Runtime->>Runtime: pump 讀取目前已到達的子行程訊息
    Child->>Plugin: exports.render(instance, null, w, h)
    Plugin-->>Child: 呼叫 HostApi 繪圖回調
    Child-->>Runtime: FillRect / FillRoundRect / Text / TextWidthReq
    Plugin-->>Child: render 返回
    Child-->>Runtime: FromChild::FrameDone 含 id
    Runtime->>Runtime: 回放 pending 繪圖命令並更新 last_reply
    Runtime-->>Pages: 回傳是否繼續存活
    Note over Runtime,Child: 繪圖命令為非同步回放<br/>本幀未到達的訊息留待後續幀
```

流程：

1. 若目前沒有存活外掛，`draw()` 呼叫 `unload()` 並返回 `false`。
2. 檢查 `last_reply.elapsed()` 是否超過 `FRAME_TIMEOUT`（2 秒）；是則標記死亡、設定錯誤並返回 `false`。
3. 遞增 `frame` 計數器，發送 `ToChild::Frame { id, w, h }`。
4. 呼叫 `pump(a)` 讀取目前已到達的子行程訊息。
5. 子行程收到 `Frame` 後呼叫：
   ```rust
   exports.render(instance, std::ptr::null_mut(), w, h)
   ```
   `render` 的 `data` 參數在子行程側固定為空指標；外掛不應解引用它，只需原樣傳回 `HostApi` 回調。
6. 外掛在 `render` 中呼叫的繪圖回調會變成 `FromChild::FillRect` / `FillRoundRect` / `Text`；渲染完成後送 `FromChild::FrameDone { id }`。
7. 父行程在目前 `draw()` 中回放 `pending` 佇列：
   - `FillRect` → `Canvas::fill_rect`
   - `FillRoundRect` → `Canvas::fill_round_rect`
   - `Text` → 使用 `fonts.body` 繪製，座標加上 `(ox, oy)`
   - `TextWidthReq` → 以 `canvas.text_width()` 回答 `ToChild::TextWidth { req, width }`
   - `FrameDone` → 更新 `last_reply`
   - 其他訊息（如較晚到達的輸入/網路訊息）留回 `pending`
8. 顏色格式 `0xAARRGGBB`，若 alpha 為 0 依 Android 習慣視為不透明（255）。

### 4.3 輸入

#### 觸控

```mermaid
sequenceDiagram
    autonumber
    participant Panel as input.rs / slots.rs
    participant App as app/input.rs
    participant Runtime as plugin_runtime 父行程
    participant Child as plugin-host 子行程
    participant Plugin as payload.so

    Panel->>App: Event::TouchFrame(一個 SYN_REPORT 的全部手指)
    App->>App: 留下落在外掛矩形內的手指<br/>扣除 ox 與 oy 並填入 finger 與 count
    App->>Runtime: touch_frame(&[TouchEvent])
    Runtime->>Child: ToChild::TouchFrame { points }
    loop 每一根手指
        Child->>Plugin: exports.touch(instance, event)
    end
    Plugin-->>Child: 任一手指 consumed 0 或 1
    Child-->>Runtime: FromChild::TouchRes
    alt 50 ms 內收到應答
        Runtime-->>App: 依 consumed 決定是否消費
    else 應答逾時
        Runtime-->>App: 視為未消費，不殺外掛
    end
    Note over App,Runtime: 點擊上方返回列 y 小於 oy 時不送給外掛<br/>UI 仍可正常返回
```

- **觸控**（`skyward/src/input.rs` → `skyward-ui/src/app/input.rs`，僅 `Screen::PlugInRuntime`）：
  - 底層本來就支援多指：一個 `SYN_REPORT` 內的變化由 `Slots::report()` 一次回傳，現在包成 `Event::TouchFrame(Vec<Touch>, at)`，不再逐指拆成獨立事件。
  - 原點 `(ox, oy) = (margin, content_top(theme))`。
  - `App::touch()` 仍是單指入口，內部轉呼叫 `App::touches()`；`touches()` 處理完一整幀後只呼叫一次 `plugin_runtime::touch_frame()`。
  - `plugin_touches: BTreeSet<u32>` 記錄目前由外掛持有的所有手指（改自原本的 `plugin_touch: Option<u32>`）：
    - `Touch::Down` 落在 `y >= oy` → 加入集合，`kind: 0`。
    - `Touch::Move` 且手指在集合中 → `kind: 1`，座標扣掉 `(ox, oy)`。
    - `Touch::Up` 且手指在集合中 → 移除，`kind: 2`，座標為 `(0, 0)`。
    - 落在上方返回列的手指仍交給 UI，可正常按 `<` 返回。
  - `TouchEvent` 新增 `finger`（觸控面板 slot 索引）與 `count`（此刻外掛持有的手指數；`up` 為移除後的數量）。兩欄放在原本 3 bytes padding 內，結構仍是 12 bytes，`kind/x/y` 偏移不變，舊外掛無須重編也能正確讀取。
  - 父行程送 `ToChild::TouchFrame`，子行程依序呼叫同一個 `exports.touch`，以「任一手指消費」回一次 `TouchRes`；一次手勢只有一次 IPC 往返。
  - 50 ms 應答窗口與死亡後卸載邏輯不變；若外掛在觸控回調內做耗時同步操作，仍可能逾時。

#### 按鍵

```mermaid
sequenceDiagram
    autonumber
    participant Input as app/input.rs
    participant Runtime as plugin_runtime 父行程
    participant Child as plugin-host 子行程
    participant Plugin as payload.so

    Input->>Runtime: 按鍵碼 Back 或 VolumeUp 或 VolumeDown 或 Power
    Runtime->>Runtime: 映射為 KEY_BACK 1 / 2 / 3 / 4
    Runtime->>Child: ToChild::Key
    Child->>Plugin: exports.key(instance, code)
    Plugin-->>Child: consumed 0 或 1
    Child-->>Runtime: FromChild::KeyRes
    alt consumed 等於 1
        Runtime-->>Input: UI 不處理
    else Back 且 consumed 等於 0
        Runtime-->>Input: 執行 Action::Back 並由 nav.rs 離開頁面
    end
```

- **按鍵**（`app/input.rs`）：
  - `Back → KEY_BACK(1)`、`VolumeUp → 2`、`VolumeDown → 3`、`Power → 4`。
  - 先送 `ToChild::Key` 給外掛；`consumed == 1` 則 UI 不處理。
  - 若 `Back` 未被消費，執行 `Action::Back`，由 `nav.rs` 離開頁面並 `unload()`。

### 4.4 網路請求

外掛只能透過 `HostApi::http_get` / `http_poll` 間接使用網路（依約定，不自行開 socket）：

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host 子行程
    participant Runtime as plugin_runtime 父行程
    participant Net as plugin_net

    Plugin->>Child: HostApi::http_get(url)
    Child->>Runtime: FromChild::HttpGetReq
    alt caps.network 已置位
        Runtime->>Net: plugin_net::get(url)
        Net-->>Runtime: id
    else 無 network 權限
        Runtime->>Runtime: 不呼叫 plugin_net::get，回 id 等於 0
    end
    Runtime-->>Child: ToChild::HttpGet 含 req 與 id
    Child-->>Plugin: 回傳 id
    Plugin->>Child: HostApi::http_poll(id, buf, cap)
    Child->>Runtime: FromChild::HttpPollReq
    Runtime->>Net: plugin_net::poll
    Net-->>Runtime: -1 或 -2 或 -3 或位元組數
    Runtime-->>Child: ToChild::HttpPoll 含 req code buf
    Child-->>Plugin: 回傳 code
    Note over Runtime,Plugin: 無 network 權限時 id 為 0<br/>後續 http_poll 得到 -3
```

`plugin_net` 約束：

- 僅接受 `http://` 與 `https://`；
- URL 最長 2048 bytes；
- 回應體最多 64 KB（`LIMIT = 64 << 10`）；
- 每次 GET 啟動一個背景執行緒，透過 `teller/told` 喚醒管道通知 UI；
- DNS 與 TLS 全由父行程持有，外掛不需自帶 TLS。

`http_poll(id, buf, cap)` 回傳碼：

| 回傳值    | 含義                       |
| ------ | ------------------------ |
| `-1`   | 答案仍在途中                   |
| `-2`   | 請求失敗；`buf` 寫入 UTF-8 錯誤原因 |
| `-3`   | 未知 id，或答案已被取走            |
| `>= 0` | 寫入 `buf` 的位元組數           |

網路門控點只有父行程 `pump()` 中的 `FromChild::HttpGetReq`：

```rust
let id = if a.caps.network() { plugin_net::get(&url) } else { 0 };
let _ = send(a, ToChild::HttpGet { req, id });
```

沒有 `network` 權限時不呼叫 `plugin_net::get()`，直接回 `id = 0`；外掛後續 `http_poll(0, ...)` 會得到 `-3`。

### 4.5 檔案請求

`HostApi` 新增 6 個句柄式檔案回調，子行程把它們轉成同步 IPC 請求，由父行程的 `pump()` 內的 `answer_file()` 統一處理：

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host 子行程
    participant Runtime as plugin_runtime 父行程

    Plugin->>Child: HostApi::file_open(path, flags)
    Child->>Runtime: FromChild::FileOpenReq
    Runtime->>Runtime: resolve_path 與 open_file
    alt 成功
        Runtime-->>Child: ToChild::FileOpen 含 handle
        Child-->>Plugin: 回傳 handle
    else 路徑被拒絕或開檔失敗
        Runtime-->>Child: ToChild::FileOpen 含負錯誤碼
        Child-->>Plugin: 回傳 FILE_DENIED 或 FILE_IO
    end
    Plugin->>Child: file_read 或 file_write 或 file_seek
    Child->>Runtime: 對應的 File 請求
    Runtime->>Runtime: 操作 HashMap 中的 File
    Runtime-->>Child: 對應應答
    Child-->>Plugin: 回傳結果
    Plugin->>Child: file_close 或 file_remove
    Child->>Runtime: 對應請求
    Runtime-->>Child: 應答 code
    Child-->>Plugin: 回傳結果
    Note over Runtime: a.files 保存 FileHandle 到 File 的映射<br/>next_handle 從 1 開始自增
```

- 父行程以 `HashMap<FileHandle, File>` 保存已開啟檔案，`next_handle` 從 1 開始自增，不使用 0。
- 外掛只拿到不透明整數句柄，看不到真實路徑。
- 檔案根目錄由 `file_root(&caps, dir)` 決定：
  - **有 `storage`**：根 = `/`；
  - **無 `storage`**：根 = 已安裝外掛目錄（通常是 `/sdcard/skyward/plugins/<id>`）。
- 路徑解析 `resolve_path()` 規則見第 7.3 節。
- 父行程在 `pump()` 中直接回應檔案請求，回應後更新 `last_reply`。
- `file_read` 由父行程配置 `vec![0u8; cap]` 後讀取；子行程端再複製 `min(code, cap, 實際回傳長度)` 位元組到外掛緩衝區。
- 檔案介面提供開啟、讀、寫、seek、關閉與刪除；目錄列舉與中繼資料由下一節的回調提供，仍**沒有**建立目錄、更名等寫入目錄的介面。

### 4.6 目錄枚舉與 stat

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host 子行程
    participant Runtime as plugin_runtime 父行程

    Plugin->>Child: HostApi dir_open(path)
    Child->>Runtime: FromChild DirOpenReq
    Runtime->>Runtime: resolve_path 與 read_dir
    Runtime-->>Child: ToChild DirOpen 含 handle
    Child-->>Plugin: 回傳 handle 或負錯誤

    Plugin->>Child: HostApi dir_next(handle, buf, cap)
    Child->>Runtime: FromChild DirNextReq
    Runtime->>Runtime: ReadDir 取出一項並檢查名稱長度
    alt 名稱放得下
        Runtime-->>Child: DirNext status 1 與名稱位元組
    else 緩衝區不足
        Runtime-->>Child: DirNext FILE_NAME_TOO_LONG 與 name_len
    else 已到末尾
        Runtime-->>Child: DirNext status 0
    end
    Child-->>Plugin: 填入 DirEntry 與名稱

    Plugin->>Child: HostApi stat(path, info)
    Child->>Runtime: FromChild StatReq
    Runtime->>Runtime: resolve_path 與 fs metadata
    Runtime-->>Child: ToChild Stat 含 kind size modified
    Child-->>Plugin: 填入 FileStat

    Plugin->>Child: HostApi dir_close(handle)
    Child->>Runtime: FromChild DirCloseReq
    Runtime-->>Child: ToChild DirClose
```

`dir_open` 與 `stat` 使用和檔案回調相同的 `resolve_path()` 與 `file_root()`；符號連結在列舉時回報為 `KIND_OTHER`，不跟隨。

### 4.7 點陣圖繪製（方案 B）

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Child as plugin-host 子行程
    participant Runtime as plugin_runtime 父行程
    participant Canvas as Canvas

    Plugin->>Plugin: 讀檔並自行解碼為 RGBA8
    Plugin->>Child: HostApi bitmap_draw 含像素指標與長度
    Child->>Child: 檢查 len 等於 src_w 乘 src_h 乘 4
    Child->>Runtime: 二進位幀 0x00 標頭長度 資料長度 JSON 標頭 RGBA
    Runtime->>Runtime: Decoder 保留半幀直到收齊
    Runtime->>Runtime: 最近鄰居縮放至目的尺寸
    Runtime->>Canvas: blit 到外掛矩形
    Note over Runtime,Canvas: 單張上限 64 MiB<br/>點陣圖直接覆蓋目的矩形並保留 alpha
```

### 4.8 退出與異常

```mermaid
stateDiagram-v2
    state "未載入" as Idle
    state "載入中" as Loading
    state "執行中" as Running
    state "卸載中" as Unloading

    [*] --> Idle
    Idle --> Loading: load
    Loading --> Running: 收到 Ready
    Loading --> Idle: Failed 或 3 秒逾時
    Running --> Running: 觸控或按鍵應答逾時，視為未消費
    Running --> Unloading: unload 或幀逾時或通道關閉
    Unloading --> Idle: kill 與 wait 完成
```

| 情境 | 父行程行為 |
|---|---|
| 正常離開外掛頁（`nav.rs`） | 呼叫 `plugin_runtime::unload()`：先 `plugin_net::clear()`，送 `Shutdown`，最多等 100 ms，仍存活則 `kill` 再 `wait` |
| 等待 `Ready` 逾時（3 秒） | `kill` + `wait`，`load()` 回傳錯誤 |
| 觸控/按鍵應答逾時（50 ms） | 當作外掛未消費，不殺外掛 |
| 幀逾時（2 秒未更新 `last_reply`） | 標記死亡、`unload()`，`draw()` 回傳 `false` |
| 子行程自行退出 | `pump()` 的 `try_wait()` 或讀到 EOF 偵測，設定錯誤並清理 |
| 子行程通道關閉 | 讀取回傳 `None`，設定錯誤並清理 |
| 子行程回報 `Failed` | 設定錯誤，清理並退回列表 |

`ui.rs::plugin_runtime_told(now)` 每輪主循環呼叫：

1. 逐條取出 `take_warning()` → `app.notify()`；
2. 取出 `take_error()` → `app.notify()`，若目前在外掛執行頁則 `app.go_back(now)`。

**目前實作細節**：`unload()` 結尾一律清空 `ERROR` 與 `WARNINGS`；而 `draw()`/`touch()`/`key()` 在發現子行程死亡時會立即呼叫 `unload()`。因此若錯誤是在這三個函式內部設定，可能在 `take_error()` 之前已被 `unload()` 清掉；此時頁面會退回並由 `pages.rs` 顯示 `RUNTIME_EMPTY` 佔位文字。載入階段失敗走 `act.rs` 的 `say(&why)`，不受此影響。

---

## 5. ABI v1：C 邊界

入口符號：`skyward_plugin_entry`，型別：

```rust
unsafe extern "C" fn() -> *const PluginExports
```

雙方都必須檢驗 `version == ABI_VERSION`；目前 `ABI_VERSION = 1`。

### 5.1 `HostApi`（宿主提供給外掛）

| 欄位 | 原型／作用 | 子行程實作 |
|---|---|---|
| `version` | `u32`，固定 1 | 固定值 |
| `fill_rect` | 填充矩形 | 發 `FromChild::FillRect` |
| `fill_round_rect` | 填充圓角矩形 | 發 `FromChild::FillRoundRect` |
| `text` | 繪製 UTF-8 文字（基線座標） | 發 `FromChild::Text` |
| `text_width` | 量測文字寬度 | 發 `TextWidthReq`，同步等待 `ToChild::TextWidth` |
| `http_get` | 發起背景 GET，回傳 id 或 0 | 發 `HttpGetReq`，同步等待 `ToChild::HttpGet` |
| `http_poll` | 取 GET 結果 | 發 `HttpPollReq`，同步等待 `ToChild::HttpPoll` |
| `file_open` | 開檔，回傳句柄或負錯誤碼 | 發 `FileOpenReq`，同步等待 |
| `file_read` | 讀檔 | 發 `FileReadReq`，同步等待 |
| `file_write` | 寫檔 | 發 `FileWriteReq`，同步等待 |
| `file_seek` | 移動讀寫位置 | 發 `FileSeekReq`，同步等待 |
| `file_close` | 關閉句柄 | 發 `FileCloseReq`，同步等待 |
| `file_remove` | 刪除檔案 | 發 `FileRemoveReq`，同步等待 |
| `dir_open` | 開啟目錄，回傳 `DirHandle` | 發 `DirOpenReq`，同步等待 |
| `dir_next` | 取下一項，填 `DirEntry` 與名稱 | 發 `DirNextReq`，同步等待 |
| `dir_close` | 關閉目錄句柄 | 發 `DirCloseReq`，同步等待 |
| `stat` | 填 `FileStat` | 發 `StatReq`，同步等待 |
| `bitmap_draw` | 繪製外掛自行解碼的 RGBA8 點陣圖 | 寫二進位幀，非同步 |

所有子行程側的 C 回調都以 `catch_unwind` 包裹，避免 Rust panic 越過 FFI 邊界。
> 注：先前的 `now` 回調已從 `HostApi` 移除；外掛應自行用 `std::time`（動畫建議 `Instant`）取得時間。

#### 檔案常數

| 常數 | 值 | 說明 |
|---|---|---|
| `FILE_READ` | `1 << 0` | 讀取 |
| `FILE_WRITE` | `1 << 1` | 寫入 |
| `FILE_APPEND` | `1 << 2` | 追加 |
| `FILE_CREATE` | `1 << 3` | 不存在時建立 |
| `FILE_TRUNCATE` | `1 << 4` | 開啟時截斷 |
| `FILE_SEEK_SET` | `0` | 自檔案開頭 |
| `FILE_SEEK_CUR` | `1` | 自目前位置 |
| `FILE_SEEK_END` | `2` | 自檔案結尾 |
| `FILE_DENIED` | `-1` | 路徑被政策拒絕 |
| `FILE_IO` | `-2` | I/O 錯誤或失敗 |
| `FILE_BAD_HANDLE` | `-3` | 無效句柄 |
| `FILE_NAME_TOO_LONG` | `-4` | 名稱緩衝區不足，`DirEntry::name_len` 為所需大小 |
| `FILE_BAD_ARG` | `-5` | 參數或指標無效 |

`FileHandle` 與 `DirHandle` 型別皆為 `i64`。`file_open` 必須至少帶 `FILE_READ` 或 `FILE_WRITE` 之一，否則父行程回 `FILE_DENIED`。

#### 目錄與點陣圖常數

| 常數 | 值 | 說明 |
|---|---|---|
| `KIND_FILE` | `1` | 普通檔案 |
| `KIND_DIR` | `2` | 目錄 |
| `KIND_OTHER` | `3` | 其他項目，包含符號連結 |
| `IMAGE_OK` | `0` | 點陣圖已寫入 IPC |
| `IMAGE_BAD` | `-1` | 參數或尺寸無效 |
| `IMAGE_IO` | `-2` | 寫入通道失敗 |
| `IMAGE_TOO_LARGE` | `-3` | 超過 64 MiB 上限 |

`DirEntry` 與 `FileStat` 都是 `#[repr(C)]` 的 24 bytes 結構；`name` 由外掛提供緩衝區，不要求 UTF-8 或 NUL 結尾。

### 5.2 `PluginExports`（外掛提供給宿主）

| 欄位 | 作用 |
|---|---|
| `version` | 必須為 1 |
| `create(host) -> *mut c_void` | 建立實例並保存 `HostApi` 指標 |
| `destroy(instance)` | 銷毀實例；在 `Loaded::drop` 中呼叫 |
| `render(instance, data, w, h)` | 繪製一幀；子行程傳入 `data = null` |
| `touch(instance, event) -> u8` | 回傳 1 表示已消費 |
| `key(instance, code) -> u8` | 回傳 1 表示已消費；`Back` 未消費時由 recovery 離開外掛頁 |

`TouchEvent`：

```rust
#[repr(C)]
struct TouchEvent {
    kind: u8,   // 0 = 按下, 1 = 移動, 2 = 抬起
    finger: u8, // 觸控面板 slot 索引；抬起後可能被別的手指重用
    count: u8,  // 此刻外掛持有的手指數；up 為移除後的數量
    _pad: [u8; 1],
    x: f32,
    y: f32,
}
```

`finger` 與 `count` 佔用舊版 3 bytes padding，`TouchEvent` 仍為 12 bytes，`kind/x/y` 偏移不變。外掛可用 `TouchEvent::new()` 建構，不需知道 `_pad`。若要自己做縮放手勢，請以 `finger` 為 key 記錄各指位置，不要假設 slot 0/1 永久代表同一根手指。座標是外掛矩形內的局部座標；顏色為 `0xAARRGGBB`。

### 5.3 佈局與相容性

- 以 64 位元目標為例（兩個範例外掛的測試值）：
  - `offset_of!(HostApi, fill_rect) == 8`
  - `offset_of!(HostApi, file_open) == 56`
  - `offset_of!(HostApi, dir_open) == 104`
  - `offset_of!(HostApi, bitmap_draw) == 136`
  - `size_of::<HostApi>() == 144`
  - `size_of::<TouchEvent>() == 12`，`offset_of!(TouchEvent, finger) == 1`、`count == 2`、`x == 4`、`y == 8`
  - `ABI_VERSION == 1`
- 檔案回調是追加在 `HostApi` 尾端；但 `now` 是從中間移除，**其後欄位（`http_get`、`http_poll`、`file_*`）的偏移全部前移 8 bytes**。
- 因此雖然版本號仍是 1，新回調仍追加在尾端；舊外掛在新宿主上可讀原本欄位，但**新外掛在舊宿主上呼叫追加回調會越界**。使用新回調的外掛必須與目前宿主一起重編／部署；`skyward_plugin_example` 下兩個範例外掛已同步為新版 `abi.rs`。

---

## 6. IPC 協議

### 6.1 傳輸

```mermaid
flowchart LR
    Runtime["plugin_runtime 父行程"] -->|write flush| ToChild["to_child 管道<br/>父寫子讀"]
    ToChild --> Bridge["plugin_host 子行程"]
    Bridge -->|write flush| FromChild["from_child 管道<br/>子寫父讀"]
    FromChild --> Runtime
    Note["一般訊息是 UTF-8 JSON 行<br/>點陣圖是長度前綴二進位幀"]
```

- 一般訊息是每行一個 JSON 物件，UTF-8，以 `\n` 結尾。
- 點陣圖使用第二種幀：`0x00` + 4 bytes JSON 標頭長度 + 8 bytes RGBA 長度 + JSON 標頭 + 原始 RGBA。單張上限 64 MiB。
- 使用 `serde_json`，以 `#[serde(tag = "t", rename_all = "snake_case")]` 區分訊息型別。
- 父行程寫 `to_child`、讀 `from_child`；子行程反之。
- `ipc::write()` 與 `ipc::write_bitmap()` 寫完即 `flush()`；`ipc::read()` 讀到 EOF 回傳 `Ok(None)`。
- 父行程的 `ipc::Decoder` 保留未收完的 JSON 行或二進位幀，可配合非阻塞讀取逐次組裝；子行程用逐位元組的 `ipc::read()`，不會把後續訊息留在已丟棄的暫存器。
- 兩端各自維護遞增 request id（子行程 `NEXT_REQ` 從 1 開始，`u32::MAX` 後回繞到 1；父行程使用 `plugin_net` 自己的 id 空間與檔案／目錄句柄空間）。
- 子行程 `ask()` 等待指定應答期間，若先讀到其他訊息，會暫存在 `WAITING` 佇列，之後由主循環或下一次 `ask()` 取出，不丟棄訊息。

> 序列化注意：HTTP body 與檔案讀寫緩衝仍直接用 `serde_json` 序列化為 JSON 數字陣列；只有新增的點陣圖資料走二進位幀。

### 6.2 父 → 子：`ToChild`

| 訊息 | 欄位 | 含義 |
|---|---|---|
| `frame` | `id, w, h` | 要求渲染一幀，`id` 會回傳於 `frame_done` |
| `touch` | `kind, finger, count, x, y` | 轉發單一手指事件（保留給舊的單事件呼叫） |
| `touch_frame` | `points: Vec<TouchPoint>` | 一次轉發同一個 `SYN_REPORT` 的全部手指；`TouchPoint` 欄位為 `kind, finger, count, x, y` |
| `key` | `code` | 轉發按鍵碼 |
| `text_width` | `req, width` | `text_width_req` 的應答 |
| `http_get` | `req, id` | `http_get_req` 的應答；`id = 0` 表示被拒絕或無法啟動 |
| `http_poll` | `req, code, buf` | `http_poll_req` 的應答 |
| `file_open` | `req, handle` | `file_open_req` 的應答；錯誤時 `handle` 為負值 |
| `file_read` | `req, code, buf` | `file_read_req` 的應答；`code` 為讀到 byte 數、0（EOF）或負錯誤 |
| `file_write` | `req, n` | `file_write_req` 的應答 |
| `file_seek` | `req, pos` | `file_seek_req` 的應答 |
| `file_close` | `req, code` | `file_close_req` 的應答 |
| `file_remove` | `req, code` | `file_remove_req` 的應答 |
| `dir_open` | `req, handle` | `dir_open_req` 的應答；錯誤時 `handle` 為負值 |
| `dir_next` | `req, status, kind, name_len, name, size, modified` | `dir_next_req` 的應答；`status` 為 1/0/負錯誤 |
| `dir_close` | `req, code` | `dir_close_req` 的應答 |
| `stat` | `req, status, kind, size, modified` | `stat_req` 的應答 |
| `shutdown` | — | 要求外掛退出並卸載動態庫 |

### 6.3 子 → 父：`FromChild`

| 訊息 | 欄位 | 含義 |
|---|---|---|
| `ready` | — | 動態庫已載入、實例已建立 |
| `failed` | `why` | 載入失敗原因，送出後子行程結束 |
| `frame_done` | `id` | 一幀繪製完成 |
| `fill_rect` | `x, y, w, h, color` | 繪圖命令 |
| `fill_round_rect` | `x, y, w, h, r, color` | 繪圖命令 |
| `text` | `x, baseline, px, color, text` | 繪圖命令 |
| `text_width_req` | `req, px, text` | 請求量測文字寬度 |
| `http_get_req` | `req, url` | 請求發起 GET |
| `http_poll_req` | `req, id, cap` | 請求取 GET 結果 |
| `file_open_req` | `req, path, flags` | 請求開檔 |
| `file_read_req` | `req, handle, cap` | 請求讀檔 |
| `file_write_req` | `req, handle, buf` | 請求寫檔 |
| `file_seek_req` | `req, handle, offset, whence` | 請求移動位置 |
| `file_close_req` | `req, handle` | 請求關閉句柄 |
| `file_remove_req` | `req, path` | 請求刪除檔案 |
| `dir_open_req` | `req, path` | 請求開啟目錄 |
| `dir_next_req` | `req, handle, name_cap` | 請求下一項，附名稱緩衝區大小 |
| `dir_close_req` | `req, handle` | 請求關閉目錄句柄 |
| `stat_req` | `req, path` | 請求檔案中繼資料 |
| `bitmap_draw` | `req, x, y, w, h, src_w, src_h` + 二進位 RGBA | 繪製外掛自行解碼的點陣圖 |
| `touch_res` | `consumed` | 是否消費觸控；`touch_frame` 為整幀中任一手指消費 |
| `key_res` | `consumed` | 是否消費按鍵 |
| `warning` | `text` | 子行程警告；目前子行程未主動送出，未知權限警告由父行程直接產生 |

### 6.4 同步回調的時序約束

`text_width`、`http_get`、`http_poll`、全部 `file_*` 與 `dir_*` / `stat` 在子行程都是**阻塞等待應答**的（`ask()`），因此呼叫位置很重要：

```mermaid
sequenceDiagram
    autonumber
    participant Plugin as payload.so
    participant Bridge as HostApi 轉發樁
    participant Runtime as plugin_runtime 父行程

    Plugin->>Bridge: 呼叫 text_width 或 http_get 或 http_poll 或 file 回調
    Bridge->>Bridge: ask 阻塞等待指定應答
    Bridge->>Runtime: 寫出對應的 FromChild 請求
    Runtime->>Runtime: pump 處理請求並回覆 ToChild 應答
    Runtime-->>Bridge: ToChild 應答
    Bridge-->>Plugin: 回傳結果
    Note over Bridge,Runtime: http_get 與檔案請求在 pump 中立即處理<br/>text_width_req 只在 draw 的 pending 回放階段應答
```

- `http_get_req`、`http_poll_req`、檔案與目錄請求在父行程 `pump()` 中立即處理：
  - 在 `render()` 內呼叫可正常完成；
  - 在 `touch()` / `key()` 回調內呼叫時，父行程的 `wait_for()` 迴圈也會 `pump()`，只要在 50 ms 應答窗口內完成即可；較慢的檔案操作可能導致本次輸入被當成未消費。
- `text_width_req` 只在 `draw()` 的 `pending` 回放階段應答，**應在 `render()` 內呼叫**；在 `touch()` / `key()` 內呼叫無法於 50 ms 窗口內得到回答。
- 在 `create()` 期間呼叫任何同步回調，子行程會阻塞等待父行程回覆，而父行程此時正在阻塞等待 `Ready`，最終觸發 3 秒載入逾時。因此**不要在 `create()` 中呼叫這些回調**。

---

## 7. 權限模型

### 7.1 權限來源

權限只讀取**已安裝外掛自身目錄**中的 `plugin.json`：

```text
/sdcard/skyward/plugins/<id>/plugin.json
```

`capabilities_from_dir(dir)` 讀取該檔並呼叫 `capabilities(&manifest.permissions)` 轉成能力位。商店目錄與遠端 manifest 只用於詳情頁文字與安裝決策，**不參與授權**。

```mermaid
flowchart TD
    Manifest["安裝目錄 plugin.json"] --> Parse["capabilities_from_dir 解析 permissions"]
    Parse --> Net{"包含 network?"}
    Parse --> Storage{"包含 storage?"}
    Parse --> Preset{"包含 display 或 touch-input?"}
    Parse --> Unknown{"包含未知字串?"}

    Net -->|是| NetAllow["CAP_NETWORK<br/>允許 HostApi 發起 HTTP(S) GET"]
    Net -->|否| NetDeny["無 CAP_NETWORK<br/>父行程拒絕 http_get"]
    Storage -->|是| RootAll["CAP_STORAGE<br/>檔案根目錄為 /"]
    Storage -->|否| RootSelf["無 CAP_STORAGE<br/>檔案根目錄為外掛安裝目錄"]
    Preset -->|是| Known["保留為已知權限<br/>不作為額外門控"]
    Unknown -->|是| Warn["忽略並警告<br/>ignoring unknown plug-in permission<br/>外掛照常載入"]
```

| 權限字串 | 結果 |
|---|---|
| `network` | 置位 `CAP_NETWORK`，允許透過 `HostApi` 發起 HTTP(S) GET |
| `storage` | 置位 `CAP_STORAGE`，檔案回調根目錄為 `/` |
| `display` | 已知名稱，但這是所有外掛都有的頁面能力，不作為門控 |
| `touch-input` | 同上 |
| 其他字串 | 忽略並產生警告 `ignoring unknown plug-in permission: <name>`，外掛照常載入 |

### 7.2 `network` 門控

唯一的網路門控在父行程 `pump()` 的 `HttpGetReq` 分支（見第 4.4 節）：

- 有 `CAP_NETWORK`：呼叫 `plugin_net::get(url)`（仍受 URL 長度、scheme 與背景執行緒限制）；
- 無 `CAP_NETWORK`：不發出請求，直接回 `id = 0`。

`http_poll_req` 不再另行檢查權限，因為被拒絕的請求根本沒有有效 id。

### 7.3 `storage` 與檔案路徑規則

`file_root`：

- `CAP_STORAGE` 已置位 → 根目錄 `/`；
- 未置位 → 根目錄為外掛安裝目錄 `dir`（與 `plugin.json`、payload 同層）。

`file_open`、`file_remove`、`dir_open` 與 `stat` 都先呼叫 `resolve_path(root, raw)`，因此目錄列舉與中繼資料也受同一個根目錄限制。`resolve_path(root, raw)` 的檢查順序：

```mermaid
flowchart TD
    Start["resolve_path(root, raw)"] --> Utf8{"合法 UTF-8 且不含 NUL?"}
    Utf8 -->|否| Denied["FILE_DENIED"]
    Utf8 -->|是| DotDot{"任何路徑元件含 .. ?"}
    DotDot -->|是| Denied
    DotDot -->|否| Abs{"絕對路徑且 root 不是 / ?"}
    Abs -->|是| Denied
    Abs -->|否| Join["接至 root 下並以元件正規化"]
    Join --> Exists{"目標已存在?"}
    Exists -->|是| Canon["canonicalize 目標"]
    Canon --> InRoot{"位於 canonicalize(root) 之下?"}
    InRoot -->|否| Denied
    InRoot -->|是| Ok["回傳正規化路徑"]
    Exists -->|否| Parent["canonicalize 父目錄"]
    Parent --> ParentErr{"I/O 錯誤?"}
    ParentErr -->|是| IoErr["FILE_IO"]
    ParentErr -->|否| Last{"父目錄在根目錄下<br/>且最後元件不是符號連結?"}
    Last -->|否| Denied
    Last -->|是| Ok
```

實際開檔 `open_file`：

- 必須帶 `FILE_READ` 或 `FILE_WRITE`，否則 `FILE_DENIED`；
- 依 flags 映射到 `OpenOptions`（read / write / append / create / truncate）；
- 開檔失敗回 `FILE_IO`（不回傳具體 errno）。

### 7.4 安全邊界（重要）

目前是 **API 層策略，不是核心層沙箱**：

- 子行程與父行程使用**同一個 UID（root）**，沒有降權；沒有 seccomp、Landlock、chroot 或 mount namespace。
- 外掛原生程式碼若直接呼叫 `socket()` / `connect()`，可繞過 `network` 門控；若直接呼叫 `open()` / `write()`，可繞過 `storage` 路徑限制（等於直接擁有 recovery 行程的檔案權限）。
- 檔案回調在父行程（root）執行，因此擁有 `storage` 的外掛可透過 `HostApi` 存取整台機器檔案系統上 recovery 可讀寫的檔案。
- `resolve_path` 只約束「透過 HostApi 存取」的路徑；它不會限制外掛直接 syscall。
- 未提供降 UID 與核心層封鎖；這是後續二期可強化的方向（如 seccomp 禁止 socket、per-plugin UID、Landlock / `openat2(RESOLVE_BENEATH)`）。

---

## 8. 逾時與故障參數

| 常數 | 值 | 用途 |
|---|---|---|
| `READY_TIMEOUT` | 3 秒 | 等待子行程送出 `Ready` |
| `REPLY_TIMEOUT` | 50 ms | 等待 `TouchRes` / `KeyRes` |
| `FRAME_TIMEOUT` | 2 秒 | `last_reply` 超過此時間未更新即判定外掛卡死 |
| Shutdown 寬限 | 100 ms | `unload()` 送 `Shutdown` 後等待子行程自行退出，逾時則 `kill` |

`last_reply` 會在以下時機更新：

- 子行程送出 `FrameDone`；
- 父行程回答 `TextWidth` / HTTP 請求 / 檔案請求；
- 父行程收到 `Warning`。

失敗清理統一透過 `unload()`：`plugin_net::clear()` → 送 `Shutdown` → 等待／`kill` → `wait` → 清空 `ERROR` 與 `WARNINGS`。

---

## 9. `/sdcard` 為 noexec 時的處理

`plugin_host::load()` 先直接 `dlopen(原路徑)`。若失敗（不論原因，常見是 `/sdcard` 掛載為 `noexec`），子行程會：

```mermaid
flowchart TD
    Start["plugin_host::load"] --> Direct["dlopen 原始路徑"]
    Direct --> DirectOk{"dlopen 成功?"}
    DirectOk -->|是| Sym["dlsym 取得 skyward_plugin_entry"]
    DirectOk -->|否| RuntimeDir["runtime_dir 計算副本目錄<br/>/data/local/tmp/skyward/plugin/id"]
    RuntimeDir --> Clean["先刪除上次殘留的同名目錄"]
    Clean --> Copy["copy_tree 遞迴複製整個外掛目錄"]
    Copy --> Rules["一般檔案複製後權限設為 0700<br/>跳過符號連結與特殊檔案"]
    Rules --> CopyLoad["dlopen 副本中的同名 payload"]
    CopyLoad --> CopyOk{"副本載入成功?"}
    CopyOk -->|否| CopyFail["刪除整份副本並回傳錯誤"]
    CopyOk -->|是| Sym
    Sym --> Version["檢查版本並呼叫 exports.create"]
    Version --> Ready["送出 FromChild::Ready"]
    Ready --> Run["執行外掛，期間使用 HostApi"]
    Run --> Unload["destroy 與 dlclose"]
    Unload --> Cleanup["清除副本目錄 若有建立"]
    Cleanup --> Done["子行程結束"]
    CopyFail --> Failed["刪除副本並回報失敗"]
```

1. 以 `runtime_dir(plugin_dir)` 計算副本目錄：  
   `/data/local/tmp/skyward/plugin/<id>`  
   其中 `<id>` 取自插件資料夾名稱，必須通過 `safe_id()`（非空、非 `.`/`..`、僅英數與 `- _ .`）。
2. 先刪除上次可能殘留的同名目錄。
3. 用 `copy_tree(plugin_dir, dest)` 遞迴複製：
   - 子目錄以 `create_dir_all` 建立；
   - 一般檔案使用 `fs::copy`，複製後權限設為 `0700`；
   - **跳過符號連結與特殊檔案**（不跟隨連結逃出插件目錄）。
4. 以副本目錄中的同名 payload 再次 `dlopen`；若副本不存在 payload 或仍載入失敗，刪除整份副本並回傳錯誤。
5. 動態庫生命週期：
   - `Library` 的 `Drop`：`dlclose` 後刪除整份副本目錄；
   - `Loaded` 的 `Drop`：先呼叫外掛的 `destroy(instance)`；欄位依序釋放，之後 `Library` 才 `dlclose` 並清理副本。
   - 因此載入階段若在 `dlsym`、版本檢查或 `create` 失敗，已建立的副本同樣會被清掉。

注意事項：

- 現在複製的是**整個外掛資料夾**，不是單一 `.so`；外掛放在同目錄的輔助 `.so`、資源檔、設定檔都會出現在副本中。
- 副本保留原本資料夾結構；若 payload 以 `$ORIGIN`（RUNPATH/RPATH）尋找同目錄的輔助共用庫，可在副本中正常解析。
- **`HostApi` 檔案根目錄仍指向原始安裝目錄**，不是 `/data/local/tmp` 的副本：
  - 無 `storage` 外掛透過 HostApi 讀寫的是 `/sdcard/skyward/plugins/<id>`；
  - 外掛若直接用原生 API 寫入副本目錄，資料會隨副本在退出時刪除而消失；
  - 副本只用於讓載入器／動態連結器能執行與讀取同目錄檔案。
- 若複製中途失敗，回傳錯誤；殘留目錄會在下次載入前被刪除。

---

## 10. UI 接線與建置驗證

### 10.1 UI 接線

```mermaid
flowchart LR
    Act["app/act.rs"] -->|load 或 say| Runtime["plugin_runtime"]
    Panel["input.rs / slots.rs"] -->|Event::TouchFrame| App["app/input.rs"]
    App -->|touch_frame 與 key| Runtime
    Nav["app/nav.rs"] -->|unload| Runtime
    Pages["pages.rs::plugin_runtime"] -->|draw| Runtime
    Runtime -->|成功開啟| Screen["Screen::PlugInRuntime"]
    Runtime -->|draw 回傳 false| ErrorText["顯示 error 或 RUNTIME_EMPTY"]
    Runtime --> Net["plugin_net"]
    UI["skyward ui.rs 主循環"] -->|wait 納入 plugin_net fd| Net
    UI -->|plugin_net_told 觸發 redraw| Runtime
    UI -->|plugin_runtime_told| Runtime
    Runtime -->|回傳繪圖命令| Canvas["Canvas 重繪"]
```

- `app/act.rs`：`Action::PlugInView(index)` 在已安裝分頁取得 `runtime_path()` 並呼叫 `plugin_runtime::load()`；成功 `open(Screen::PlugInRuntime)`，失敗 `say(&why)`。
- `skyward/src/input.rs`：每個 `SYN_REPORT` 的所有手指包成 `Event::TouchFrame`，不再逐指拆開。
- `app/input.rs`：執行頁觸控先扣掉 `(margin, content_top)`、填入 `finger/count`，再將同一幀所有手指一次送到外掛；按鍵映射為 ABI key code 先交給外掛。
- `app/nav.rs`：離開 `Screen::PlugInRuntime` 時呼叫 `plugin_runtime::unload()` 並清除按住的觸控狀態。
- `pages.rs::plugin_runtime()`：每幀呼叫 `plugin_runtime::draw()`；若回傳 `false`，以 `plugin_runtime::error()` 或 `RUNTIME_EMPTY` 文案置中顯示。
- `skyward/src/ui.rs`：
  - `begin()` 呼叫 `plugin_net::start(self.servers.clone())`；
  - 主循環 `wait()` 的 fd 清單包含 `plugin_net::fd()`；
  - `plugin_net_told()` 收到網路喚醒時 `redraw()`；
  - `plugin_runtime_told()` 取出警告與錯誤提示，必要時退出執行頁。

### 10.2 建置與檢查（依 README）

```bash
# 需要的環境
export ANDROID_NDK_HOME="$HOME/android-ndk-r29"

# Android release 主程式
cargo ndk -t arm64-v8a --platform 30 build --release -p skyward

# 主機端打包器
cargo build --release -p skyward-pack

# 靜態 system-init
RUSTFLAGS="-C target-feature=+crt-static" \
  cargo ndk -t arm64-v8a --platform 30 build --release \
  -p skyward-system-init --target-dir target/system-init

# 測試與 lint
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo ndk -t arm64-v8a --platform 30 clippy --workspace --all-targets -- -D warnings
```

`tests` 涵蓋：`skyward-plugin` 的權限解析、目錄複製、IPC 序列化；`skyward-ui` 的 `plugin_runtime` 路徑限制與 `plugin_net` 測試等。

---

## 11. 已知限制與後續方向

1. **非核心沙箱**：子行程未降 UID、未加 seccomp/Landlock；原生外掛可直接 syscall 繞過 `network`/`storage` 限制。
2. **檔案介面有限**：已有 open/read/write/seek/close/remove 與 dir_open/dir_next/dir_close/stat；仍沒有 mkdir/rename；`file_read` 依外掛要求的 `cap` 配置記憶體，未設上限。
3. **序列化開銷**：一般 IPC 為每行 JSON；繪圖命令、HTTP 回應與檔案讀寫緩衝仍以 JSON 數字陣列傳送。點陣圖已改用二進位幀，但仍是複製到通道，後續可改共享記憶體降低大量資料的成本。
4. **同步回調位置限制**：`text_width` 僅在 `render()` 週期由父行程應答；`create()` 內不可呼叫同步回調；在 `touch`/`key` 內呼叫耗時檔案操作可能超過 50 ms 應答窗口。
5. **ABI 版本策略**：版本號維持 1，新回調都追加在尾端；舊外掛在新宿主上仍可讀原本欄位，但新外掛若在舊宿主上呼叫追加回調會越界。任何使用新回調的外掛都必須與目前宿主一起重編／部署；正式發佈前應考慮升版做能力協商。
6. **錯誤提示路徑**：`draw`/`touch`/`key` 觸發的錯誤會先 `unload()`，而 `unload()` 會清空 `ERROR`，因此執行期錯誤提示可能只看到佔位文字而非具體原因（見第 4.8 節註記）。
7. **noexec 副本**：整目錄複製能支援同目錄輔助檔案，但只讀取安裝目錄的快照；副本中的修改不會回寫原插件目錄，並在結束時刪除。
8. **多指手勢由外掛自行實現**：宿主已把同一 `SYN_REPORT` 的全部手指與 `finger/count` 送到外掛，但雙指縮放、旋轉等運算仍在外掛內完成。縮放時若每次重新呼叫 `bitmap_draw`，整張 RGBA 仍會重新走二進位 IPC；順暢度可取決於圖片大小，後續可考慮點陣圖快取句柄與來源/目的矩形繪製。

後續方向（二期可選）：

```mermaid
flowchart LR
    Now["一期現況<br/>同 UID + API 層門控 + JSON IPC"] --> P1["per-plugin UID 與目錄權限"]
    Now --> P2["seccomp 禁止建立 socket"]
    Now --> P3["Landlock 或 openat2 限制檔案"]
    Now --> P4["共享記憶體傳輸點陣圖與大量檔案資料"]
    Now --> P5["擴充目錄寫入介面<br/>mkdir rename 與 cap 上限"]
```
