use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::Duration;

pub const TEST_XPUB: &str = "tpubDC6zXTLA5Y96rECsqNbU3JPYVCbn8kSUoh3vqHX1sKRfKP5SgMHN6Cy5txJhDEFsuKUnTQ745sye3PTdSWrSMhoJFwzfq5zGWwSZK5912aK";

pub struct IndexerServer {
    pub base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl IndexerServer {
    pub fn new(responses: Vec<(u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}/api", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::clone(&requests);
        let stopping = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            let mut responses = VecDeque::from(responses);
            while !stopping.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0; 1024];
                        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                            match socket.read(&mut buffer) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => request.extend_from_slice(&buffer[..n]),
                            }
                        }
                        recorded
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&request).into_owned());
                        let (status, body) = responses.pop_front().unwrap_or((500, String::new()));
                        let response = format!(
                            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(error) => panic!("mock indexer failed: {error}"),
                }
            }
        });
        Self {
            base_url,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    pub fn usage(used: &[bool]) -> Self {
        Self::new(used.iter().map(|used| (200, format!(r#"{{"chain_stats":{{"tx_count":{}}},"mempool_stats":{{"tx_count":0}}}}"#, usize::from(*used)))).collect())
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for IndexerServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

/// Isolated state directory, removed after tests release their stores.
pub struct TestStateDir(pub std::path::PathBuf);

impl TestStateDir {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rasun-flow-{}-{}",
            std::process::id(),
            nostr_sdk::Keys::generate().public_key()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestStateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
pub struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl CapturedLog {
    pub fn contents(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum RelayHistoryMode {
    Complete,
    Rejected,
    WithoutEose,
}

/// Local websocket fixture exercising actual Nostr REQ/EVENT/EOSE handling.
pub struct RecoveryRelay {
    pub url: String,
    published: Arc<Mutex<Vec<nostr_sdk::Event>>>,
    requested: Arc<Mutex<Vec<serde_json::Value>>>,
    authenticated: Arc<Mutex<Vec<nostr_sdk::PublicKey>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl RecoveryRelay {
    pub fn new(events: Vec<nostr_sdk::Event>, mode: RelayHistoryMode) -> Self {
        Self::start(events, mode, None)
    }

    pub fn with_authentication(
        events: Vec<nostr_sdk::Event>,
        reader: nostr_sdk::PublicKey,
        writer: nostr_sdk::PublicKey,
    ) -> Self {
        Self::start(events, RelayHistoryMode::Complete, Some((reader, writer)))
    }

    fn start(
        events: Vec<nostr_sdk::Event>,
        mode: RelayHistoryMode,
        authentication: Option<(nostr_sdk::PublicKey, nostr_sdk::PublicKey)>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let authentication_url = nostr_sdk::RelayUrl::parse(&url).unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let published = Arc::new(Mutex::new(Vec::new()));
        let recorded = published.clone();
        let requested = Arc::new(Mutex::new(Vec::new()));
        let recorded_filters = requested.clone();
        let authenticated = Arc::new(Mutex::new(Vec::new()));
        let recorded_authentication = authenticated.clone();
        let worker = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                let (socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("mock relay accept failed: {error}"),
                };
                socket
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let Ok(mut socket) = tungstenite::accept(socket) else {
                    continue;
                };
                let mut authenticated_key = None;
                let challenge = "rasun-recovery-fixture-challenge";
                while !stopping.load(Ordering::Relaxed) {
                    match socket.read() {
                        Ok(tungstenite::Message::Text(text)) => {
                            let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                            if message[0] == "AUTH" {
                                let event: nostr_sdk::Event =
                                    serde_json::from_value(message[1].clone()).unwrap();
                                let tags = &message[1]["tags"];
                                let valid = event.verify().is_ok()
                                    && event.kind == nostr_sdk::Kind::Authentication
                                    && tags.as_array().is_some_and(|tags| {
                                        tags.contains(&serde_json::json!(["challenge", challenge]))
                                            && tags.contains(&serde_json::json!([
                                                "relay",
                                                authentication_url
                                            ]))
                                    })
                                    && authentication.is_none_or(|(reader, writer)| {
                                        event.pubkey == reader || event.pubkey == writer
                                    });
                                if valid {
                                    authenticated_key = Some(event.pubkey);
                                    recorded_authentication.lock().unwrap().push(event.pubkey);
                                }
                                let _ = socket.send(tungstenite::Message::text(
                                    serde_json::json!([
                                        "OK",
                                        event.id,
                                        valid,
                                        if valid {
                                            ""
                                        } else {
                                            "restricted: invalid fixture authentication"
                                        }
                                    ])
                                    .to_string(),
                                ));
                                continue;
                            }
                            if message[0] == "EVENT" {
                                let event: nostr_sdk::Event =
                                    serde_json::from_value(message[1].clone()).unwrap();
                                let id = event.id;
                                if authentication
                                    .is_some_and(|(_, writer)| authenticated_key != Some(writer))
                                {
                                    let reason = if authenticated_key.is_none() {
                                        "auth-required: authenticate before publishing"
                                    } else {
                                        "restricted: wrong publication identity"
                                    };
                                    let _ = socket.send(tungstenite::Message::text(
                                        serde_json::json!(["OK", id, false, reason]).to_string(),
                                    ));
                                    if authenticated_key.is_none() {
                                        let _ = socket.send(tungstenite::Message::text(
                                            serde_json::json!(["AUTH", challenge]).to_string(),
                                        ));
                                    }
                                    continue;
                                }
                                recorded.lock().unwrap().push(event);
                                let _ = socket.send(tungstenite::Message::text(
                                    serde_json::json!(["OK", id, true, ""]).to_string(),
                                ));
                                continue;
                            }
                            if message[0] != "REQ" {
                                continue;
                            }
                            let id = &message[1];
                            recorded_filters.lock().unwrap().push(message[2].clone());
                            if authentication
                                .is_some_and(|(reader, _)| authenticated_key != Some(reader))
                            {
                                let reason = if authenticated_key.is_none() {
                                    "auth-required: authenticate as the recovery recipient"
                                } else {
                                    "restricted: wrong recovery identity"
                                };
                                let _ = socket.send(tungstenite::Message::text(
                                    serde_json::json!(["CLOSED", id, reason]).to_string(),
                                ));
                                if authenticated_key.is_none() {
                                    // Issue the challenge after CLOSED to exercise the
                                    // application's authentication/resubscribe race.
                                    let _ = socket.send(tungstenite::Message::text(
                                        serde_json::json!(["AUTH", challenge]).to_string(),
                                    ));
                                }
                                continue;
                            }
                            if matches!(mode, RelayHistoryMode::Rejected) {
                                let _ = socket.send(tungstenite::Message::text(
                                    serde_json::json!(["CLOSED", id, "restricted: fixture"])
                                        .to_string(),
                                ));
                                continue;
                            }
                            for event in &events {
                                let filter = &message[2];
                                if filter["kinds"].as_array().is_some_and(|kinds| {
                                    !kinds.iter().any(|kind| {
                                        kind.as_u64() == Some(u64::from(event.kind.as_u16()))
                                    })
                                }) || filter["since"]
                                    .as_u64()
                                    .is_some_and(|since| event.created_at.as_secs() < since)
                                    || filter["#p"].as_array().is_some_and(|keys| {
                                        !keys.iter().any(|key| {
                                            event.tags.public_keys().any(|public_key| {
                                                Some(public_key.to_hex().as_str()) == key.as_str()
                                            })
                                        })
                                    })
                                {
                                    continue;
                                }
                                let _ = socket.send(tungstenite::Message::text(
                                    serde_json::json!(["EVENT", id, event]).to_string(),
                                ));
                            }
                            if matches!(mode, RelayHistoryMode::Complete) {
                                let _ = socket.send(tungstenite::Message::text(
                                    serde_json::json!(["EOSE", id]).to_string(),
                                ));
                            }
                        }
                        Ok(tungstenite::Message::Ping(bytes)) => {
                            let _ = socket.send(tungstenite::Message::Pong(bytes));
                        }
                        Ok(tungstenite::Message::Close(_)) => break,
                        Ok(_) => (),
                        Err(tungstenite::Error::Io(error))
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            }
        });
        Self {
            url,
            published,
            requested,
            authenticated,
            stop,
            worker: Some(worker),
        }
    }

    pub fn published_events(&self) -> Vec<nostr_sdk::Event> {
        self.published.lock().unwrap().clone()
    }

    pub fn requested_filters(&self) -> Vec<serde_json::Value> {
        self.requested.lock().unwrap().clone()
    }

    pub fn authenticated_keys(&self) -> Vec<nostr_sdk::PublicKey> {
        self.authenticated.lock().unwrap().clone()
    }
}

impl Drop for RecoveryRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}
