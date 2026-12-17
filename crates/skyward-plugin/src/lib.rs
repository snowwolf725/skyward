//! The plug-in store and the plug-ins installed on the phone.
//!
//! The recovery's UI crate owns the drawing; this crate owns the data, the
//! reading of `plugin.json` files and the filtering, so the plug-in manager
//! can be maintained on its own.

pub mod abi;
pub mod ipc;

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The outline used for a plug-in's icon tile. The UI crate maps this to
/// its own icon set, so this crate needs no drawing dependency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Globe,
    Layers,
    Folder,
    More,
    Wlan,
    Terminal,
    Info,
}

/// The colour of a plug-in's icon tile, named the way the stock Settings
/// names its palette. The UI crate maps this to its own colour type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Blue,
    Green,
    Purple,
    Slate,
    Orange,
    Red,
}

/// One plug-in in the store or installed on the phone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub icon: Icon,
    pub color: Color,
    pub installed: bool,
    /// The `payload` from this plug-in's manifest, when it names one.
    pub payload: Option<String>,
    /// The folder holding the manifest and the payload beside it.
    pub dir: Option<PathBuf>,
    /// The store's version of this plug-in, when it names one.
    pub version: String,
    /// The store's screenshot, as it named it: a path or a full URL.
    pub screenshot: String,
    /// Where the store keeps this plug-in's own `plugin.json`.
    pub plugin_info_url: String,
    /// Where the store keeps the package an Install button would fetch.
    pub install_url: String,
    /// The summary and description read from that manifest for the chosen
    /// language, once the detail page has asked for them.
    pub manifest_words: Option<ManifestWords>,
    /// The package's length, as the store says, checked before unpacking.
    pub package_size: u64,
    /// The package's SHA-256, as the store says, in hex.
    pub package_sha256: String,
}

impl Entry {
    /// The library the runtime should load for this plug-in, if it has one.
    pub fn runtime_path(&self) -> Option<PathBuf> {
        Some(self.dir.as_ref()?.join(self.payload.as_ref()?))
    }
}

/// The two lists the plug-in page switches between.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Store,
    Installed,
}

impl Tab {
    /// The tab at this place in the rounded strip; anything unknown is the
    /// store, the page's starting list.
    pub fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Installed,
            _ => Self::Store,
        }
    }

    /// This tab's place in the rounded strip.
    pub fn index(self) -> usize {
        match self {
            Self::Store => 0,
            Self::Installed => 1,
        }
    }
}

/// Where the store's list is fetched from when its tab opens.
pub const CATALOG_URL: &str =
    "https://raw.githubusercontent.com/snowwolf725/skyward_plugins/refs/heads/main/catalog.json";

/// The directory `catalog.json` was fetched from. Screenshots in the list
/// name files beside it, so they are looked up here.
pub const CATALOG_BASE: &str =
    "https://raw.githubusercontent.com/snowwolf725/skyward_plugins/refs/heads/main/";

/// Turn a `screenshot` name into a URL the downloader can ask for.
/// A full URL is left alone.
pub fn screenshot_url(named: &str) -> String {
    let named = named.trim();
    if named.is_empty() || named.starts_with("http://") || named.starts_with("https://") {
        return named.to_string();
    }
    format!("{CATALOG_BASE}{}", named.trim_start_matches('/'))
}

/// Whether an id can name one folder in the plug-in directory. Ids come
/// from the store, so they must not be able to name another place on the
/// phone when used as a folder name.
pub fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Copy a plug-in folder so its payload and the files beside it can all be
/// used from a writable, executable place when the installed folder is on a
/// `noexec` mount. Directories keep their shape; regular files are made
/// private to the owner. Symlinks and special files are skipped: packages
/// are unpacked as regular files only, and following a link could lead
/// outside the plug-in folder.
pub fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let kind = fs::symlink_metadata(&from).map_err(|e| e.to_string())?.file_type();
        if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else if kind.is_file() {
            fs::copy(&from, &to).map_err(|e| e.to_string())?;
            fs::set_permissions(&to, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// The private run folder for a plug-in whose installed folder cannot
/// execute code, for example `/data/local/tmp/skyward/plugin/mirror`.
/// The id comes from the installed folder and must be one safe name.
pub fn runtime_dir(plugin_dir: &Path) -> Result<PathBuf, String> {
    let id = plugin_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "a plug-in folder has no usable id".to_string())?;
    if !safe_id(id) {
        return Err(format!("{id} is not a safe plug-in folder name"));
    }
    Ok(Path::new("/data/local/tmp/skyward/plugin").join(id))
}

/// The store's `catalog.json`. Only the fields the plug-in manager needs
/// are modelled; every other field in the file is ignored.
#[derive(Clone, Debug, Deserialize)]
struct Catalog {
    schema: u32,
    plugins: Vec<Offer>,
}

/// One plug-in offered by the store.
#[derive(Clone, Debug, Deserialize)]
struct Offer {
    id: String,
    name: String,
    version: String,
    category: String,
    summary: String,
    screenshot: String,
    plugin_info_url: String,
    package_url: String,
    package_size: u64,
    package_sha256: String,
}

/// Turn the downloaded `catalog.json` into the offers the store draws.
/// A broken answer says why, leaving whatever the page held before.
pub fn parse_catalog(bytes: &[u8], locale: &str) -> Result<Vec<Entry>, String> {
    let catalog: Catalog = serde_json::from_slice(bytes).map_err(|e| format!("the plug-in list is not JSON: {e}"))?;
    if catalog.schema > 1 {
        return Err(format!("the plug-in list uses schema {} and this build knows 1", catalog.schema));
    }
    let mut found = Vec::new();
    for offer in catalog.plugins {
        if offer.id.is_empty() || offer.name.is_empty() || found.iter().any(|e: &Entry| e.id == offer.id) {
            continue;
        }
        let icon = category_icon(&offer.category).unwrap_or_else(|| icon_named(&offer.screenshot));
        found.push(Entry {
            id: offer.id,
            name: localized_name(&offer.name, locale),
            detail: offer.summary,
            icon,
            color: color_of(icon),
            installed: false,
            payload: None,
            dir: None,
            version: offer.version,
            screenshot: offer.screenshot,
            plugin_info_url: offer.plugin_info_url,
            install_url: offer.package_url,
            package_size: offer.package_size,
            package_sha256: offer.package_sha256,
            manifest_words: None,
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// The store's own categories name the tile better than `default.png`.
fn category_icon(category: &str) -> Option<Icon> {
    match category.to_ascii_lowercase().as_str() {
        "network" => Some(Icon::Globe),
        "backup" => Some(Icon::Folder),
        "multimedia" => Some(Icon::Layers),
        "games" => Some(Icon::More),
        "tools" => Some(Icon::Terminal),
        "system" => Some(Icon::Info),
        _ => None,
    }
}

/// The store's catalogue has one name per plug-in; the chosen locale is
/// kept for the day it carries localizations like `plugin.json` does.
fn localized_name(name: &str, _locale: &str) -> String {
    name.to_string()
}

/// The entries to draw for this tab and search query. `store` holds the
/// list downloaded from the plug-in store, and `installed` the plug-ins
/// read from the phone's shared storage.
pub fn visible(tab: Tab, query: &str, store: &[Entry], installed: &[Entry]) -> Vec<Entry> {
    let needle = query.trim().to_lowercase();
    let source = match tab {
        Tab::Store => store.to_vec(),
        Tab::Installed => installed.to_vec(),
    };
    source
        .into_iter()
        .filter(|entry| tab != Tab::Installed || entry.installed)
        .filter(|entry| {
            needle.is_empty() || entry.name.to_lowercase().contains(&needle) || entry.detail.to_lowercase().contains(&needle)
        })
        .collect()
}

/// The words a plug-in writes in one language in its `localizations` table.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Words {
    name: String,
    summary: String,
    description: String,
}

/// The summary and description the store's detail page draws, read from a
/// plug-in's own `plugin.json` rather than from the catalogue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestWords {
    pub summary: String,
    pub description: String,
    /// What the plug-in asked for in `plugin.json`.
    pub permissions: Vec<String>,
}

/// Read a plug-in's `plugin.json` for the language the user chose. The
/// exact locale is looked up first, then `en`; a manifest with neither
/// falls back to its own top-level description.
pub fn parse_manifest(bytes: &[u8], locale: &str) -> Result<ManifestWords, String> {
    let manifest: Manifest = serde_json::from_slice(bytes).map_err(|e| format!("the plug-in manifest is not JSON: {e}"))?;
    let fallback = ManifestWords {
        summary: manifest.description.clone(),
        description: manifest.description.clone(),
        permissions: manifest.permissions.clone(),
    };
    let Some(picked) = manifest.localizations.get(locale).or_else(|| manifest.localizations.get("en")) else {
        return Ok(fallback);
    };
    Ok(ManifestWords {
        summary: if picked.summary.is_empty() { fallback.summary } else { picked.summary.clone() },
        description: if picked.description.is_empty() { fallback.description } else { picked.description.clone() },
        permissions: fallback.permissions,
    })
}

/// A plug-in's `plugin.json`. Fields the manager does not draw are ignored,
/// which lets later protocol versions add fields without breaking it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Manifest {
    schema: u32,
    id: String,
    name: String,
    version: String,
    description: String,
    icon: String,
    payload: String,
    permissions: Vec<String>,
    localizations: BTreeMap<String, Words>,
}

/// The locale key a plug-in is likeliest to write for one of the recovery's
/// languages. The plug-ins use Android's `zh_TW`-style keys; the pages name
/// their languages with BCP 47 tags.
pub fn locale_for(tag: &str) -> &'static str {
    match tag {
        "zh-Hans" => "zh_CN",
        "zh-Hant" => "zh_TW",
        "en" => "en",
        "de" => "de_DE",
        "es" => "es_ES",
        "fr" => "fr_FR",
        "id" => "id_ID",
        "it" => "it_IT",
        "ja" => "ja_JP",
        "pl" => "pl_PL",
        "pt-BR" => "pt_BR",
        "ru" => "ru_RU",
        "tr" => "tr_TR",
        "uk" => "uk_UA",
        "vi" => "vi_VN",
        _ => "en",
    }
}

/// A plug-in's name and short summary in `locale`. A translation without a
/// summary falls back to the manifest's own description.
fn words(manifest: &Manifest, locale: &str) -> (String, String) {
    let picked = manifest.localizations.get(locale).or_else(|| manifest.localizations.get("en"));
    let name = picked.map(|w| w.name.as_str()).filter(|s| !s.is_empty()).unwrap_or(&manifest.name);
    let fallback = picked.map(|w| w.description.as_str()).filter(|s| !s.is_empty()).unwrap_or(&manifest.description);
    let summary = picked.map(|w| w.summary.as_str()).filter(|s| !s.is_empty()).unwrap_or(fallback);
    (name.to_string(), summary.to_string())
}

/// The named icon of a plug-in, with a plain folder for the names this
/// build does not know.
fn icon_named(name: &str) -> Icon {
    match name.to_ascii_lowercase().as_str() {
        "globe" | "browser" | "web" => Icon::Globe,
        "layers" | "apps" => Icon::Layers,
        "folder" | "files" => Icon::Folder,
        "more" | "dots" => Icon::More,
        "wlan" | "wifi" | "network" => Icon::Wlan,
        "terminal" | "shell" => Icon::Terminal,
        "info" | "sysinfo" | "system" => Icon::Info,
        _ => Icon::Folder,
    }
}

/// A stable tile colour for each kind of plug-in. `plugin.json` has no
/// colour of its own, so the icon decides it.
fn color_of(icon: Icon) -> Color {
    match icon {
        Icon::Globe => Color::Blue,
        Icon::Layers => Color::Purple,
        Icon::Folder => Color::Slate,
        Icon::More => Color::Red,
        Icon::Wlan => Color::Orange,
        Icon::Terminal => Color::Green,
        Icon::Info => Color::Blue,
    }
}

/// Read the plug-ins installed under `root`. Every sub-folder holding a
/// readable `plugin.json` is one installed plug-in; a missing root, an
/// unreadable or broken file, and a manifest without an identity are passed
/// over. The list is sorted by name so it stays in the same order.
pub fn discover(root: &Path, locale: &str) -> Vec<Entry> {
    let Ok(folders) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for folder in folders.flatten() {
        if !folder.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let at = folder.path().join("plugin.json");
        let Ok(bytes) = fs::read(&at) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
            continue;
        };
        if manifest.id.is_empty() || manifest.name.is_empty() || !seen.insert(manifest.id.clone()) {
            continue;
        }
        let (name, summary) = words(&manifest, locale);
        let icon = icon_named(&manifest.icon);
        found.push(Entry {
            id: manifest.id,
            name,
            detail: summary,
            icon,
            color: color_of(icon),
            installed: true,
            payload: (!manifest.payload.is_empty()).then(|| manifest.payload.clone()),
            dir: Some(folder.path()),
            version: manifest.version,
            screenshot: String::new(),
            plugin_info_url: String::new(),
            install_url: String::new(),
            package_size: 0,
            package_sha256: String::new(),
            manifest_words: None,
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Let a plug-in ask the recovery for a GET through `HostApi::http_get`.
pub const CAP_NETWORK: u32 = 1 << 0;
/// Reserved for the second phase: access beyond the plug-in's own folder.
pub const CAP_STORAGE: u32 = 1 << 1;

/// What a plug-in asked for, and what this build understood of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub bits: u32,
    /// Names this build does not know. They are ignored, not refused.
    pub warnings: Vec<String>,
}

impl Capabilities {
    pub fn has(&self, bit: u32) -> bool {
        self.bits & bit != 0
    }

    pub fn network(&self) -> bool {
        self.has(CAP_NETWORK)
    }
}

/// Turn a manifest's permission names into capability bits. Names the
/// recovery does not know are ignored with a warning so a newer plug-in
/// can still run; only a name it knows grants anything.
pub fn capabilities(permissions: &[String]) -> Capabilities {
    let mut caps = Capabilities::default();
    for name in permissions {
        let known = match name.trim() {
            "network" => {
                caps.bits |= CAP_NETWORK;
                true
            }
            "storage" => {
                caps.bits |= CAP_STORAGE;
                true
            }
            // These describe the page the runtime already gives every
            // plug-in; they are not gates.
            "display" | "touch-input" => true,
            _ => false,
        };
        if !known {
            caps.warnings.push(format!("ignoring unknown plug-in permission: {name}"));
        }
    }
    caps
}

/// Read the permissions of the installed plug-in in `dir`. The local
/// `plugin.json` is the source of truth: a store manifest is only words.
pub fn capabilities_from_dir(dir: &Path) -> Result<Capabilities, String> {
    let bytes = fs::read(dir.join("plugin.json"))
        .map_err(|e| format!("read {}: {e}", dir.join("plugin.json").display()))?;
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|e| format!("the plug-in manifest is not JSON: {e}"))?;
    Ok(capabilities(&manifest.permissions))
}

#[cfg(test)]
fn temporary_root(test: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let at = std::env::temp_dir().join(format!("skyward-plugin-{test}-{nanos}"));
    fs::create_dir_all(&at).unwrap();
    at
}

#[cfg(test)]
fn write_manifest(root: &Path, folder: &str, json: &str) {
    let at = root.join(folder);
    fs::create_dir_all(&at).unwrap();
    fs::write(at.join("plugin.json"), json).unwrap();
}

#[cfg(test)]
mod tests {
    use super::{
        copy_tree, discover, locale_for, parse_catalog, parse_manifest, runtime_dir, safe_id,
        temporary_root, visible, Entry, Icon, Tab,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    const CATALOG: &str = r#"{
        "schema": 1,
        "generated": "2026-10-31T20:05:16Z",
        "plugins": [
            {"id":"mirror","name":"Skyward Mirror","version":"0.3.1","screenshot":"default.png","plugin_info_url":"https://example.test/manifest.json","package_url":"https://example.test/mirror.aerap","package_size":1234,"package_sha256":"0000000000000000000000000000000000000000000000000000000000000000","category":"network","summary":"Remote control for Skyward Recovery."},
            {"id":"settings-backup","name":"Skyward Settings Backup","version":"1.0.0","screenshot":"backup.png","plugin_info_url":"https://example.test/manifest.json","package_url":"https://example.test/backup.aerap","package_size":1234,"package_sha256":"0000000000000000000000000000000000000000000000000000000000000000","category":"backup","summary":"Back up Skyward Recovery preferences."},
            {"id":"browser","name":"Skyward Browser","version":"2.0.0","screenshot":"browser.png","plugin_info_url":"https://example.test/manifest.json","package_url":"https://example.test/browser.aerap","package_size":1234,"package_sha256":"0000000000000000000000000000000000000000000000000000000000000000","category":"network","summary":"Browse the web directly in recovery."}
        ]
    }"#;

    #[test]
    fn the_store_shows_every_offer_from_the_downloaded_list() {
        let store = parse_catalog(CATALOG.as_bytes(), "en").unwrap();
        assert_eq!(store.len(), 3);
        assert_eq!(visible(Tab::Store, "", &store, &[]).len(), store.len());
        assert!(store.iter().all(|e| !e.installed && e.dir.is_none()));
        let backup = store.iter().find(|e| e.id == "settings-backup").unwrap();
        assert_eq!(backup.detail, "Back up Skyward Recovery preferences.");
        assert_eq!(backup.icon, Icon::Folder);
        let mirror = store.iter().find(|e| e.id == "mirror").unwrap();
        assert_eq!(mirror.version, "0.3.1");
        assert_eq!(mirror.plugin_info_url, "https://example.test/manifest.json");
        assert_eq!(mirror.screenshot, "default.png");
        assert_eq!(mirror.install_url, "https://example.test/mirror.aerap");
        assert_eq!(backup.screenshot, "backup.png");
        let browser = store.iter().find(|e| e.id == "browser").unwrap();
        assert_eq!(browser.screenshot, "browser.png");
    }

    #[test]
    fn the_current_catalog_shape_is_understood() {
        let current = r#"{
            "schema": 1,
            "generated": "2026-10-31T20:05:16Z",
            "plugins": [
                {
                    "id": "example",
                    "name": "Skyward Plugin Example",
                    "screenshot": "https://raw.githubusercontent.com/snowwolf725/skyward_plugin_example/refs/heads/main/resources/Screenshot.png",
                    "version": "0.1.0",
                    "category": "tools",
                    "summary": "Skyward Plugin Example.",
                    "plugin_info_url": "https://raw.githubusercontent.com/snowwolf725/skyward_plugin_example/refs/heads/main/resources/plugin.json",
                    "package_url": "https://github.com/snowwolf725/skyward_plugin_example/releases/download/v0.1.0/skyward-plugin-example-0.1.0.zip",
                    "package_size": 157842,
                    "package_sha256": "809810e7624d6bd00642a1f2a57dfeee4bc203be7e45b95b84da6aec08f1cde8"
                }
            ]
        }"#;
        let store = parse_catalog(current.as_bytes(), "en").unwrap();
        assert_eq!(store.len(), 1);
        let example = &store[0];
        assert_eq!(example.id, "example");
        assert_eq!(example.name, "Skyward Plugin Example");
        assert_eq!(example.detail, "Skyward Plugin Example.");
        assert_eq!(example.icon, Icon::Terminal);
        assert_eq!(example.screenshot, "https://raw.githubusercontent.com/snowwolf725/skyward_plugin_example/refs/heads/main/resources/Screenshot.png");
        assert_eq!(example.plugin_info_url, "https://raw.githubusercontent.com/snowwolf725/skyward_plugin_example/refs/heads/main/resources/plugin.json");
        assert_eq!(example.install_url, "https://github.com/snowwolf725/skyward_plugin_example/releases/download/v0.1.0/skyward-plugin-example-0.1.0.zip");
        assert_eq!(example.package_size, 157842);
        assert_eq!(example.package_sha256, "809810e7624d6bd00642a1f2a57dfeee4bc203be7e45b95b84da6aec08f1cde8");
    }

    #[test]
    fn screenshot_names_become_urls_beside_the_catalog() {
        assert_eq!(super::screenshot_url("default.png"), format!("{}default.png", super::CATALOG_BASE));
        assert_eq!(super::screenshot_url("/shots/a.png"), format!("{}shots/a.png", super::CATALOG_BASE));
        assert_eq!(super::screenshot_url("https://example.test/a.png"), "https://example.test/a.png");
        assert_eq!(super::screenshot_url(""), "");
    }

    #[test]
    fn a_query_matches_a_name_or_its_kind() {
        let store = parse_catalog(CATALOG.as_bytes(), "en").unwrap();
        assert_eq!(visible(Tab::Store, "remote", &store, &[]).len(), 1);
        assert_eq!(visible(Tab::Store, "backup", &store, &[]).len(), 1);
        assert_eq!(visible(Tab::Store, "  BACKUP  ", &store, &[]).len(), 1);
    }

    #[test]
    fn a_broken_or_newer_catalog_is_refused() {
        assert!(parse_catalog(b"{ not json", "en").is_err());
        assert!(parse_catalog(br#"{"schema":2,"plugins":[]}"#, "en").is_err());
        assert_eq!(
            parse_catalog(
                br#"{"schema":1,"plugins":[{"id":"","name":"None","version":"1","screenshot":"none.png","plugin_info_url":"https://example.test/manifest.json","package_url":"https://example.test/a.aerap","package_size":1234,"package_sha256":"0000000000000000000000000000000000000000000000000000000000000000","category":"tools","summary":"None"}]}"#,
                "en"
            )
            .unwrap()
            .len(),
            0
        );
    }

    #[test]
    fn a_query_is_limited_to_the_chosen_list() {
        let installed = vec![Entry {
            id: "sysinfo".into(),
            name: "Skyward SysInfo".into(),
            detail: "Social".into(),
            icon: Icon::Info,
            color: super::Color::Blue,
            installed: true,
            payload: None,
            dir: None,
            version: String::new(),
            screenshot: String::new(),
            plugin_info_url: String::new(),
            install_url: String::new(),
            package_size: 0,
            package_sha256: String::new(),
            manifest_words: None,
        }];
        assert_eq!(visible(Tab::Installed, "", &[], &installed).len(), 1);
        assert_eq!(visible(Tab::Installed, "social", &[], &installed).len(), 1);
        assert!(visible(Tab::Installed, "mail", &[], &installed).is_empty());
    }

    #[test]
    fn tabs_have_stable_places_in_the_strip() {
        assert_eq!(Tab::from_index(0), Tab::Store);
        assert_eq!(Tab::from_index(1), Tab::Installed);
        assert_eq!(Tab::from_index(9), Tab::Store);
        assert_eq!(Tab::Store.index(), 0);
        assert_eq!(Tab::Installed.index(), 1);
    }

    #[test]
    fn a_missing_folder_has_no_plug_ins() {
        assert!(discover(Path::new("/no/such/skyward/plugins"), "en").is_empty());
    }

    #[test]
    fn each_sub_folder_with_a_manifest_is_one_installed_plug_in() {
        let root = super::temporary_root("discover");
        super::write_manifest(
            &root,
            "sysinfo",
            r#"{
                "schema": 1,
                "id": "sysinfo",
                "name": "Skyward SysInfo",
                "version": "0.1.3",
                "description": "Inspect live hardware, power, storage, boot, security, and device history data.",
                "type": "ui-runtime",
                "entry": "main",
                "icon": "info",
                "payload": "runtime.so",
                "payload_size": 52656,
                "localizations": {
                    "zh_TW": { "name": "Skyward 系統資訊", "description": "檢視即時硬體資料。" },
                    "de_DE": { "name": "Skyward SysInfo", "description": "Live-Daten anzeigen." }
                }
            }"#,
        );
        super::write_manifest(&root, "browser", r#"{"schema":1,"id":"browser","name":"Browser","description":"Web","icon":"globe"}"#);
        super::write_manifest(&root, "broken", "{ not json");
        super::write_manifest(&root, "empty", r#"{"schema":1,"name":"No id"}"#);
        fs::write(root.join("plugin.json"), "{}").unwrap();

        let found = discover(&root, "zh_TW");
        assert_eq!(found.len(), 2);
        let sysinfo = found.iter().find(|e| e.id == "sysinfo").unwrap();
        assert_eq!(sysinfo.name, "Skyward 系統資訊");
        assert_eq!(sysinfo.detail, "檢視即時硬體資料。");
        assert_eq!(sysinfo.icon, Icon::Info);
        assert!(sysinfo.installed);
        assert!(sysinfo.runtime_path().unwrap().ends_with("sysinfo/runtime.so"));
        let english = discover(&root, "en");
        assert_eq!(english.iter().find(|e| e.id == "sysinfo").unwrap().name, "Skyward SysInfo");
        assert_eq!(found.iter().find(|e| e.id == "browser").unwrap().icon, Icon::Globe);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_manifest_finds_its_words_in_the_chosen_language_or_english() {
        let manifest = r#"{
            "schema": 1, "id": "sample", "name": "Example", "description": "Top level",
            "permissions": ["display", "touch-input", "network"],
            "localizations": {
                "en": { "summary": "English summary", "description": "English description" },
                "zh_TW": { "summary": "中文摘要", "description": "中文說明" }
            }
        }"#;
        assert_eq!(
            parse_manifest(manifest.as_bytes(), "zh_TW").unwrap(),
            super::ManifestWords {
                summary: "中文摘要".into(),
                description: "中文說明".into(),
                permissions: vec!["display".into(), "touch-input".into(), "network".into()],
            }
        );
        assert_eq!(
            parse_manifest(manifest.as_bytes(), "de_DE").unwrap(),
            super::ManifestWords {
                summary: "English summary".into(),
                description: "English description".into(),
                permissions: vec!["display".into(), "touch-input".into(), "network".into()],
            }
        );
        let bare = br#"{"schema":1,"id":"x","name":"X","description":"Only a description"}"#;
        assert_eq!(
            parse_manifest(bare, "ja_JP").unwrap(),
            super::ManifestWords {
                summary: "Only a description".into(),
                description: "Only a description".into(),
                permissions: Vec::new(),
            }
        );
        assert!(parse_manifest(b"{ not json", "en").is_err());
    }

    #[test]
    fn a_language_finds_the_locale_a_plug_in_writes() {
        assert_eq!(locale_for("zh-Hant"), "zh_TW");
        assert_eq!(locale_for("zh-Hans"), "zh_CN");
        assert_eq!(locale_for("pt-BR"), "pt_BR");
        assert_eq!(locale_for("de"), "de_DE");
        assert_eq!(locale_for("unknown"), "en");
    }

    #[test]
    fn an_id_must_be_one_safe_folder_name() {
        assert!(safe_id("sample"));
        assert!(safe_id("a-b_c.1"));
        assert!(!safe_id(""));
        assert!(!safe_id("."));
        assert!(!safe_id(".."));
        assert!(!safe_id("../other"));
        assert!(!safe_id("a/b"));
        assert!(!safe_id("a b"));
    }

    #[test]
    fn known_permissions_grant_and_unknown_ones_only_warn() {
        let perms = vec![
            "display".into(),
            "network".into(),
            "storage".into(),
            "teleportation".into(),
        ];
        let caps = super::capabilities(&perms);
        assert!(caps.network());
        assert!(caps.has(super::CAP_STORAGE));
        assert_eq!(caps.warnings, vec!["ignoring unknown plug-in permission: teleportation"]);

        let none = super::capabilities(&["display".into()]);
        assert!(!none.network());
        assert!(none.warnings.is_empty());
    }

    #[test]
    fn a_tree_copy_keeps_every_regular_file_and_skips_links() {
        let base = temporary_root("tree-copy");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(src.join("assets")).unwrap();
        fs::write(src.join("runtime.so"), b"payload").unwrap();
        fs::write(src.join("assets/data.bin"), b"data").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("escape")).unwrap();

        copy_tree(&src, &dst).unwrap();

        assert_eq!(fs::read(dst.join("runtime.so")).unwrap(), b"payload");
        assert_eq!(fs::read(dst.join("assets/data.bin")).unwrap(), b"data");
        assert!(!dst.join("escape").exists());
        let mode = fs::metadata(dst.join("runtime.so")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_runtime_folder_is_named_after_the_plug_in() {
        assert_eq!(
            runtime_dir(Path::new("/sdcard/skyward/plugins/mirror")).unwrap(),
            Path::new("/data/local/tmp/skyward/plugin/mirror")
        );
        assert!(runtime_dir(Path::new("/sdcard/skyward/plugins/a b")).is_err());
    }
}
