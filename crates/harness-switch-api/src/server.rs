//! The socket layer: bind a loopback address, hand each request to [`Api`], write the answer.
//! This is the only code in the workspace that listens. It never connects anywhere.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tiny_http::{Header, Response as WireResponse, Server};

use crate::api::Api;
use crate::http::Request;

const WORKERS: usize = 4;
const POLL: Duration = Duration::from_millis(50);
/// A body longer than this is cut off, so a client cannot make us buffer without bound.
const MAX_BODY: u64 = 64 * 1024;

pub struct Running {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Running {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Blocks until the workers end, which only happens after [`Running::stop`].
    pub fn wait(self) {
        for worker in self.workers {
            let _ = worker.join();
        }
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wait();
    }
}

fn respond(api: &Api, mut wire: tiny_http::Request) {
    let headers = wire
        .headers()
        .iter()
        .map(|header| {
            (
                header.field.as_str().as_str().to_owned(),
                header.value.as_str().to_owned(),
            )
        })
        .collect();
    let mut request = Request::new(
        wire.method().as_str(),
        wire.url(),
        headers,
        wire.remote_addr().map(SocketAddr::ip),
    );
    if request.method == "POST" {
        let mut body = Vec::new();
        let _ = wire.as_reader().take(MAX_BODY).read_to_end(&mut body);
        request = request.with_body(body);
    }
    let response = api.handle(&request);
    let mut out = WireResponse::from_data(response.body).with_status_code(response.status);
    for (name, value) in &response.headers {
        if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            out.add_header(header);
        }
    }
    // A client that hung up mid-answer is not an error worth reporting.
    let _ = wire.respond(out);
}

pub fn start(api: Api, listen: SocketAddr) -> Result<Running, String> {
    let server =
        Server::http(listen).map_err(|error| format!("cannot listen on {listen}: {error}"))?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| "the server did not bind an IP address".to_owned())?;
    let (api, server, stop) = (
        Arc::new(api),
        Arc::new(server),
        Arc::new(AtomicBool::new(false)),
    );
    let workers = (0..WORKERS)
        .map(|_| {
            let (api, server, stop) = (api.clone(), server.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match server.recv_timeout(POLL) {
                        Ok(Some(wire)) => respond(&api, wire),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            })
        })
        .collect();
    Ok(Running {
        addr,
        stop,
        workers,
    })
}

fn random_uuid() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let word = |salt: u128| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write(&nanos.to_le_bytes());
        hasher.write(&salt.to_le_bytes());
        hasher.write(&std::process::id().to_le_bytes());
        hasher.finish()
    };
    let (high, low) = (word(1), word(2));
    let bytes = [high.to_be_bytes(), low.to_be_bytes()].concat();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    // Version 4, variant 1.
    format!(
        "{}-{}-4{}-{:x}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        8 | (bytes[8] & 0x3),
        &hex[17..20],
        &hex[20..32]
    )
}

/// The same UUID on every start, kept in our own state directory. If it cannot be saved the id lasts one run.
pub fn server_id(state_dir: &Path) -> String {
    let file = state_dir.join("api-server-id");
    if let Some(saved) = fs::read_to_string(&file)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| text.len() == 36)
    {
        return saved;
    }
    let id = random_uuid();
    let _ = fs::create_dir_all(state_dir).and_then(|()| fs::write(&file, &id));
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_id_is_a_uuid_that_persists() {
        let dir = std::env::temp_dir().join(format!("hs-api-id-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let id = server_id(&dir);
        let parts: Vec<_> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        assert_eq!(server_id(&dir), id);
        assert_ne!(random_uuid(), random_uuid());
    }
}
