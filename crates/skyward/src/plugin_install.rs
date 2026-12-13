//! Installing a plug-in the store offers: fetch its package off the net,
//! check the size and digest the store gave, then unpack it beside the
//! other plug-ins in the phone's shared storage. All of it runs on its own
//! thread so the pages keep drawing while the package comes in.

use anyhow::{Context, Result, ensure};
use skyward_net::download::{self, Sum};
use skyward_net::http::{self, Servers};
use skyward_plugin::safe_id;
use skyward_sys::worker::{Teller, Worker as Thread};
use std::fs::{self, File};
use std::io;
use std::os::fd::RawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// How often the page is told how far the download has come.
const PROGRESS_EVERY: Duration = Duration::from_millis(150);

/// What the installing thread tells the pages.
pub enum Event {
    /// Bytes downloaded so far, with the length the store said to expect.
    Progress { id: String, done: u64, total: u64 },
    /// The package is installed, or why it could not be.
    Done { id: String, result: Result<(), String> },
}

/// One install in progress.
pub struct Worker {
    thread: Thread<Event>,
    id: String,
}

impl Worker {
    /// Fetch `url` and unpack it into `root/<id>`, telling the pages as it
    /// goes. `size` and `sha256` come from the same catalog entry as `url`.
    pub fn start(servers: Servers, id: String, url: String, size: u64, sha256: String, root: PathBuf) -> Result<Self> {
        let asked = id.clone();
        let thread = Thread::start("plug-in install", move |teller| {
            let answer = install(&teller, servers, &id, &url, size, &sha256, &root);
            if let Err(why) = &answer {
                let _ = skyward_sys::kmsg(&format!("installing plug-in {id}: {why:#}"));
            }
            teller.tell(Event::Done { id, result: answer.map_err(|e| format!("{e:#}")) });
        })
        .context("start the plug-in install's thread")?;
        Ok(Self { thread, id: asked })
    }

    /// The plug-in this thread installs.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Readable while events wait.
    pub fn fd(&self) -> RawFd {
        self.thread.fd()
    }

    /// The events since the last call.
    pub fn events(&self) -> Vec<Event> {
        self.thread.events()
    }
}

/// Do the work, keeping the thread's teller for progress reports.
fn install(teller: &Teller<Event>, servers: Servers, id: &str, url: &str, size: u64, sha256: &str, root: &Path) -> Result<()> {
    ensure!(safe_id(id), "the store gave an id that is not one folder name: {id}");
    ensure!(size > 0, "the store did not say how large the package is");
    ensure!(
        sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "the store did not give a SHA-256 for the package"
    );

    let cache = root.join(".downloads");
    fs::create_dir_all(&cache).with_context(|| format!("make {}", cache.display()))?;
    let package = cache.join(format!("{id}.zip"));
    let agent = http::agent(servers);
    let stop = AtomicBool::new(false);
    let who = id.to_string();
    let progress_teller = teller.clone();
    let mut told_at = Instant::now() - PROGRESS_EVERY;
    let mut progress = |state: download::Progress| {
        let (done, total) = match state {
            download::Progress::Checking { done, total } | download::Progress::Downloading { done, total } => (done, total),
        };
        if told_at.elapsed() >= PROGRESS_EVERY || done == total {
            told_at = Instant::now();
            progress_teller.tell(Event::Progress { id: who.clone(), done, total });
        }
    };

    // `fetch` carries on from a part left by an earlier try, and checks the
    // digest before it gives the package its own name.
    let result = download::fetch(&agent, url, &package, &Sum::Sha256(sha256.to_string()), Some(size), &stop, &mut progress);
    if let Err(why) = result {
        let _ = fs::remove_file(&package);
        return Err(why.context("download the plug-in package"));
    }

    let actual = fs::metadata(&package).with_context(|| format!("read {}", package.display()))?.len();
    ensure!(actual == size, "the package is {actual} bytes and the store says {size}");

    let target = root.join(id);
    if let Err(why) = unpack(&package, &target, id) {
        let _ = fs::remove_file(&package);
        return Err(why);
    }
    let _ = fs::remove_file(&package);
    Ok(())
}

/// Unpack into a neighbouring folder first, so a failed package never
/// leaves half of itself where a plug-in is expected to be.
fn unpack(package: &Path, target: &Path, id: &str) -> Result<()> {
    let root = target.parent().context("a plug-in lives in a folder")?;
    let temp = root.join(format!(".{id}.unpack"));
    if temp.exists() {
        fs::remove_dir_all(&temp).with_context(|| format!("clear {}", temp.display()))?;
    }
    fs::create_dir_all(&temp).with_context(|| format!("make {}", temp.display()))?;

    let done = (|| -> Result<()> {
        let file = File::open(package).with_context(|| format!("open {}", package.display()))?;
        let mut archive = zip::ZipArchive::new(file).context("read the plug-in package as a zip")?;
        for index in 0..archive.len() {
            let mut item = archive.by_index(index).context("read an entry of the plug-in package")?;
            let name = item.name().to_string();
            if item.is_dir() {
                continue;
            }
            let relative = Path::new(&name);
            // Nothing in a store package may write outside the plug-in's
            // own folder, whatever name the zip gives it.
            ensure!(
                !relative.is_absolute() && relative.components().all(|c| matches!(c, Component::Normal(_))),
                "the package names an unsafe path: {name}"
            );
            let out = temp.join(relative);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent).with_context(|| format!("make {}", parent.display()))?;
            }
            let mut written = File::create(&out).with_context(|| format!("write {}", out.display()))?;
            io::copy(&mut item, &mut written).with_context(|| format!("unpack {name}"))?;
        }
        ensure!(temp.join("plugin.json").is_file(), "the package has no plugin.json");
        if target.exists() {
            fs::remove_dir_all(target).with_context(|| format!("remove the old {}", target.display()))?;
        }
        fs::rename(&temp, target).with_context(|| format!("name {} {}", temp.display(), target.display()))?;
        Ok(())
    })();

    if done.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    done
}

/// Take an installed plug-in away, and the package left for it.
pub fn uninstall(root: &Path, id: &str) -> Result<()> {
    ensure!(safe_id(id), "the plug-in gave an id that is not one folder name: {id}");
    let dir = root.join(id);
    if dir.is_dir() {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    let package = root.join(".downloads").join(format!("{id}.zip"));
    if package.is_file() {
        let _ = fs::remove_file(&package);
    }
    Ok(())
}
