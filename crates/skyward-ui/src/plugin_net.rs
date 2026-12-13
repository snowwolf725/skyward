//! The smallest network path a plug-in can take: one GET at a time, asked
//! of the host on a thread of its own, its answer picked up by the next
//! frame the plug-in draws.
//!
//! The recovery owns the sockets and the DNS servers the joined network
//! gave. A plug-in only names a URL; `http_get` starts the work and
//! `http_poll` takes what came back. The wake pipe beside the channel lets
//! the UI loop redraw as an answer arrives, so the next `render` sees it.

use anyhow::{Context, Result, ensure};
use skyward_net::http::{self, Servers};
use skyward_sys::worker::{Teller, Told, telling};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::RawFd;

/// A small page is more than enough for the first proof.
const LIMIT: u64 = 64 << 10;
/// A URL this long is not one a plug-in of the store would ask for.
const URL_LIMIT: usize = 2048;

/// What the asking thread tells the loop.
struct Event {
    id: i32,
    answer: Result<Vec<u8>, String>,
}

/// The channel, the DNS servers and the answers not yet taken.
struct Net {
    teller: Teller<Event>,
    told: Told<Event>,
    servers: Servers,
    next: i32,
    /// `None` while the answer is on its way.
    answers: HashMap<i32, Option<Result<Vec<u8>, String>>>,
}

thread_local! {
    static NET: RefCell<Option<Net>> = const { RefCell::new(None) };
}

/// Give the loop the DNS servers the network joined gave. Called once as
/// the pages start; a later join only changes what the `Servers` hold.
pub fn start(servers: Servers) -> Result<()> {
    NET.with(|cell| {
        let mut held = cell.borrow_mut();
        if let Some(net) = held.as_mut() {
            net.servers = servers;
            return Ok(());
        }
        let (teller, told) = telling().context("make the plug-in network's wake pipe")?;
        *held = Some(Net { teller, told, servers, next: 1, answers: HashMap::new() });
        Ok(())
    })
}

/// Readable while an answer waits, for the UI loop to listen to.
pub fn fd() -> Option<RawFd> {
    NET.with(|cell| cell.borrow().as_ref().map(|net| net.told.fd()))
}

/// Whether a GET is still on its way; the phone stays awake for it.
pub fn busy() -> bool {
    NET.with(|cell| cell.borrow().as_ref().is_some_and(|net| net.answers.values().any(Option::is_none)))
}

/// Start one GET, off the UI loop. Returns its id, or 0 when it could not
/// be started.
pub fn get(url: &str) -> i32 {
    if url.len() > URL_LIMIT || (!url.starts_with("http://") && !url.starts_with("https://")) {
        return 0;
    }
    let asked = NET.with(|cell| {
        let mut held = cell.borrow_mut();
        let net = held.as_mut()?;
        let id = net.next;
        net.next = if net.next == i32::MAX { 1 } else { net.next + 1 };
        net.answers.insert(id, None);
        Some((id, net.teller.clone(), net.servers.clone()))
    });
    let Some((id, teller, servers)) = asked else { return 0 };
    let name = url.to_string();
    let spawned = std::thread::Builder::new().name(format!("plugin-net-{id}")).spawn(move || {
        let agent = http::agent(servers);
        let answer = fetch(&agent, &name).map_err(|e| format!("{e:#}"));
        teller.tell(Event { id, answer });
    });
    match spawned {
        Ok(handle) => {
            drop(handle);
            id
        }
        Err(_) => {
            NET.with(|cell| {
                if let Some(net) = cell.borrow_mut().as_mut() {
                    net.answers.remove(&id);
                }
            });
            0
        }
    }
}

/// Take the answers that arrived since the last turn. Gives whether the
/// page should be drawn again.
pub fn told() -> bool {
    let events = NET.with(|cell| cell.borrow().as_ref().map(|net| net.told.take()).unwrap_or_default());
    if events.is_empty() {
        return false;
    }
    NET.with(|cell| {
        let mut held = cell.borrow_mut();
        let Some(net) = held.as_mut() else { return };
        for event in events {
            if let Some(slot) = net.answers.get_mut(&event.id) {
                *slot = Some(event.answer);
            }
        }
    });
    true
}

/// -1 while the answer is on its way, -2 when the request failed (then
/// `buf` holds the reason as UTF-8), -3 for an unknown or already-taken
/// id, otherwise the number of body bytes copied into `buf`.
pub fn poll(id: i32, buf: &mut [u8]) -> i32 {
    NET.with(|cell| {
        let mut held = cell.borrow_mut();
        let Some(net) = held.as_mut() else { return -3 };
        let Some(slot) = net.answers.get_mut(&id) else { return -3 };
        let Some(answer) = slot.take() else { return -1 };
        net.answers.remove(&id);
        match answer {
            Ok(bytes) => i32::try_from(copy(&bytes, buf)).unwrap_or(i32::MAX),
            Err(why) => {
                copy(why.as_bytes(), buf);
                -2
            }
        }
    })
}

fn copy(from: &[u8], into: &mut [u8]) -> usize {
    let n = from.len().min(into.len());
    into[..n].copy_from_slice(&from[..n]);
    n
}

/// Forget answers a plug-in that left never came to take.
pub fn clear() {
    NET.with(|cell| {
        if let Some(net) = cell.borrow_mut().as_mut() {
            net.answers.clear();
        }
    });
}

/// Read one answer, on the asking thread rather than the UI's own loop.
fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .header("Accept", "*/*")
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// One answer over a local socket: the same path a plug-in's GET takes
    /// on the phone, without needing the phone's own network to be up.
    #[test]
    fn a_get_comes_back_to_the_next_poll() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = b"{\"plugin\":\"network\",\"ok\":true}";
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut asked = [0u8; 1024];
            std::io::Read::read(&mut stream, &mut asked).unwrap();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });

        start(Arc::new(Mutex::new(Vec::new()))).unwrap();
        let id = get(&format!("http://127.0.0.1:{port}/answer"));
        assert!(id > 0, "the host starts the GET");
        assert!(busy(), "the phone stays awake while it is on its way");
        assert!(fd().is_some(), "the UI loop has a pipe to listen to");

        let mut buf = [0u8; 256];
        let mut got = -1;
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            told();
            got = poll(id, &mut buf);
            if got != -1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        server.join().unwrap();
        assert_eq!(got, i32::try_from(body.len()).unwrap());
        assert_eq!(&buf[..got as usize], body);
        assert_eq!(poll(id, &mut buf), -3, "an answer is taken once");
        assert!(!busy());
    }

    #[test]
    fn a_failed_get_gives_its_reason() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        start(Arc::new(Mutex::new(Vec::new()))).unwrap();
        let id = get(&format!("http://127.0.0.1:{port}/gone"));
        assert!(id > 0);
        let mut buf = [0u8; 256];
        let mut got = -1;
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            told();
            got = poll(id, &mut buf);
            if got != -1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got, -2);
        assert!(!buf.is_empty() && buf[0] != 0, "the reason is written into the buffer");
    }
}
