//! A plug-in's own `plugin.json`, asked of the URL the store's catalogue
//! gave and read for the language the user chose, off the UI loop.
//!
//! The detail page draws the summary and description from this answer, not
//! from the words the catalogue keeps for its own list.

use anyhow::{Context, Result, ensure};
use skyward_net::http::{self, Servers};
use skyward_plugin::ManifestWords;
use std::io::Read;
use std::os::fd::RawFd;

/// A manifest is a small text file; a larger answer is not one to draw.
const LIMIT: u64 = 1 << 20;

/// What the asking thread tells the screen.
pub enum Event {
    Loaded { id: String, answer: Result<ManifestWords, String> },
}

/// The thread asking one plug-in for its own words, and its id so a page
/// that left cannot be answered by a late one.
pub struct Worker {
    id: String,
    worker: skyward_sys::worker::Worker<Event>,
}

impl Worker {
    pub fn start(servers: Servers, id: String, url: String, locale: String) -> Result<Self> {
        let asked = id.clone();
        let worker = skyward_sys::worker::Worker::start("plugin-manifest", move |teller| {
            let agent = http::agent(servers);
            let answer = fetch(&agent, &url)
                .and_then(|bytes| skyward_plugin::parse_manifest(&bytes, &locale).map_err(anyhow::Error::msg))
                .map_err(|e| format!("{e:#}"));
            teller.tell(Event::Loaded { id: asked, answer });
        })
        .context("start the plug-in manifest's thread")?;
        Ok(Self { id, worker })
    }

    /// The plug-in this answer belongs to.
    pub fn id(&self) -> &str {
        &self.id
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

/// Read one manifest, on the asking thread rather than the UI's own loop.
fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .header("Accept", "application/json")
        .header("User-Agent", "Skyward")
        .call()
        .with_context(|| format!("ask {url}"))?;
    let status = response.status();
    ensure!(status.is_success(), "{url} answered {status}");
    let mut bytes = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(LIMIT)
        .reader()
        .read_to_end(&mut bytes)
        .with_context(|| format!("read the answer of {url}"))?;
    Ok(bytes)
}
