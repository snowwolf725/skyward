//! The plug-in store's list, asked of its home on the net when the store
//! tab opens. The answer comes back to the screen as an event.

use anyhow::{Context, Result, ensure};
use skyward_net::http::{self, Servers};
use skyward_plugin::Entry;
use std::io::Read;
use std::os::fd::RawFd;

/// A screenshot is at most this large. A larger answer is a picture the
/// recovery cannot draw anyway, so the worker stops reading it.
const SHOT_LIMIT: u64 = 8 << 20;

/// What the asking thread tells the screen.
pub enum Event {
    /// The offers the store listed, or why they could not be read.
    Loaded(Result<Vec<Entry>, String>),
    /// One screenshot, named by the URL that was asked for so a late answer
    /// for another plug-in cannot be drawn on the wrong page.
    Shot { key: String, answer: Result<Vec<u8>, String> },
}

/// The thread asking the store, and the events it has told.
pub struct Worker {
    worker: skyward_sys::worker::Worker<Event>,
    /// The screenshot this worker asks for, when it is not the catalogue.
    shot: Option<String>,
}

impl Worker {
    /// Ask the store for its list, looking names up in the servers the
    /// network joined gave.
    pub fn start(servers: Servers, locale: String) -> Result<Self> {
        let worker = skyward_sys::worker::Worker::start("catalog", move |teller| {
            let agent = http::agent(servers);
            let answer = fetch(&agent, &locale).map_err(|e| format!("{e:#}"));
            teller.tell(Event::Loaded(answer));
        })
        .context("start the plug-in store's thread")?;
        Ok(Self { worker, shot: None })
    }

    /// Ask one plug-in's screenshot in the background. The page drawing it
    /// keeps running while the answer is on its way.
    pub fn start_shot(servers: Servers, url: String) -> Result<Self> {
        let asked = url.clone();
        let worker = skyward_sys::worker::Worker::start("screenshot", move |teller| {
            let agent = http::agent(servers);
            let answer = fetch_shot(&agent, &asked).map_err(|e| format!("{e:#}"));
            teller.tell(Event::Shot { key: asked, answer });
        })
        .context("start the plug-in screenshot's thread")?;
        Ok(Self { worker, shot: Some(url) })
    }

    /// The screenshot this worker is fetching, if it is one.
    pub fn shot(&self) -> Option<&str> {
        self.shot.as_deref()
    }

    /// Whether the fetch has ended and the worker can be let go.
    pub fn ended(&self) -> bool {
        self.worker.ended()
    }

    /// Readable while events wait.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// The events since the last call.
    pub fn events(&self) -> Vec<Event> {
        self.worker.events()
    }
}

/// Read one screenshot, in the worker rather than the UI's own loop.
fn fetch_shot(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .header("Accept", "image/png,image/*")
        .header("User-Agent", "Skyward")
        .call()
        .with_context(|| format!("ask {url}"))?;
    let status = response.status();
    ensure!(status.is_success(), "{url} answered {status}");
    let mut bytes = Vec::new();
    response.body_mut().with_config().limit(SHOT_LIMIT).reader().read_to_end(&mut bytes).with_context(|| format!("read {url}"))?;
    ensure!(!bytes.is_empty(), "{url} sent an empty picture");
    Ok(bytes)
}

/// Where the store's catalogue is asked of. The QEMU test environment
/// may point it at a catalogue the host serves instead, where the guest
/// has no way out to the real one; a phone never sets this.
fn catalog_url() -> String {
    std::env::var("SKYWARD_QEMU_CATALOG_URL").unwrap_or_else(|_| skyward_plugin::CATALOG_URL.to_string())
}

/// Download and parse the store's catalogue.
fn fetch(agent: &ureq::Agent, locale: &str) -> Result<Vec<Entry>> {
    let url = &catalog_url();
    let mut response = agent
        .get(url)
        .header("Accept", "application/json")
        .header("User-Agent", "Skyward")
        .call()
        .with_context(|| format!("ask {url}"))?;
    let status = response.status();
    let body = response
        .body_mut()
        .read_to_string()
        .with_context(|| format!("read the answer of {url}"))?;
    ensure!(status.is_success(), "{url} answered {status}");
    skyward_plugin::parse_catalog(body.as_bytes(), locale).map_err(anyhow::Error::msg)
}
