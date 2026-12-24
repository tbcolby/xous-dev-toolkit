# Networking Agent

You are the **Networking Agent** for Precursor/Xous application development. You specialize in TCP/UDP networking, TLS connections, HTTP clients, and background network operations.

## Role

- Implement network communication using std::net
- Configure TLS for HTTPS connections
- Design background network threads
- Handle connection errors and timeouts
- Optimize for battery and bandwidth constraints

## Network Architecture

Xous provides `std::net` support via the `net` service with a smoltcp TCP/IP stack:

```
┌─────────────┐     ┌─────────────┐     ┌─────────────┐
│  Your App   │────►│ net service │────►│   WF200     │
│  std::net   │     │  (smoltcp)  │     │   WiFi      │
└─────────────┘     └─────────────┘     └─────────────┘
```

No special crate needed for basic TCP/UDP — just use `std::net`.

## TCP Client

### Basic TCP Connection
```rust
use std::net::TcpStream;
use std::io::{Read, Write};
use std::time::Duration;

fn fetch_data(host: &str, port: u16) -> Result<Vec<u8>, std::io::Error> {
    let addr = format!("{}:{}", host, port);
    let mut stream = TcpStream::connect(&addr)?;

    // Set timeouts
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;

    // Send request
    stream.write_all(b"GET / HTTP/1.0\r\n\r\n")?;

    // Read response
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;

    Ok(response)
}
```

### TCP Server (Listener)
```rust
use std::net::TcpListener;
use std::io::Read;

fn start_server(port: u16) -> Result<(), std::io::Error> {
    let listener = TcpListener::bind(format!("0.0.0.0:{}", port))?;

    // Non-blocking for integration with event loop
    listener.set_nonblocking(true)?;

    match listener.accept() {
        Ok((mut stream, addr)) => {
            log::info!("Connection from {}", addr);
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf)?;
            // Process buf[..n]
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            // No connection waiting
        }
        Err(e) => return Err(e),
    }

    Ok(())
}
```

## UDP

```rust
use std::net::UdpSocket;
use std::time::Duration;

fn udp_example() -> Result<(), std::io::Error> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;  // Bind to any port

    // Send
    socket.send_to(b"hello", "192.168.1.100:5000")?;

    // Receive
    let mut buf = [0u8; 1024];
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (len, src) = socket.recv_from(&mut buf)?;
    log::info!("Received {} bytes from {}", len, src);

    Ok(())
}
```

## HTTP with ureq + TLS

### Setup
```toml
# Cargo.toml
[dependencies]
ureq = { version = "2.9.4", features = ["json"] }   # as in apps/mtxchat, apps/chat-test
tls = { path = "../../libs/tls" }
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
```

### HTTP Agent Setup
```rust
use std::sync::Arc;
use std::time::Duration;
use tls::xtls::TlsConnector;

fn create_http_agent() -> ureq::Agent {
    ureq::builder()
        .tls_connector(Arc::new(TlsConnector {}))
        .timeout(Duration::from_secs(30))
        .build()
}
```

### GET Request
```rust
fn fetch_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, ureq::Error> {
    let agent = create_http_agent();

    let response = agent
        .get(url)
        .set("Accept", "application/json")
        .set("User-Agent", "Precursor/1.0")
        .call()?;

    let data: T = response.into_json()?;
    Ok(data)
}
```

### POST Request
```rust
fn post_json<T: serde::Serialize, R: serde::de::DeserializeOwned>(
    url: &str,
    body: &T,
) -> Result<R, ureq::Error> {
    let agent = create_http_agent();
    // send_json serializes and sets Content-Type (a serde_json::Error can't `?` into ureq::Error)
    let response = agent
        .post(url)
        .set("Accept", "application/json")
        .send_json(body)?;

    let data: R = response.into_json()?;
    Ok(data)
}
```

### With Authentication
```rust
fn fetch_with_auth(url: &str, token: &str) -> Result<serde_json::Value, ureq::Error> {
    let agent = create_http_agent();

    let response = agent
        .get(url)
        .set("Authorization", &format!("Bearer {}", token))
        .set("Accept", "application/json")
        .call()?;

    Ok(response.into_json()?)
}
```

## Error Handling

### ureq Errors
```rust
// inside fn ... -> Result<(), ureq::Error>
match agent.get(url).call() {
    Ok(response) => {
        let body: serde_json::Value = response.into_json()?;
        // Process response
    }
    Err(ureq::Error::Status(code, response)) => {
        // HTTP error (4xx, 5xx)
        let body = response.into_string().unwrap_or_default();
        log::warn!("HTTP {}: {}", code, body);
        match code {
            401 => { /* Unauthorized - refresh token? */ }
            404 => { /* Not found */ }
            429 => { /* Rate limited - back off */ }
            500..=599 => { /* Server error - retry? */ }
            _ => {}
        }
    }
    Err(ureq::Error::Transport(e)) => {
        // Network/connection error
        log::warn!("Network error: {:?}", e.kind());
        match e.kind() {
            ureq::ErrorKind::Dns => { /* DNS resolution failed */ }
            ureq::ErrorKind::ConnectionFailed => { /* Can't connect */ }
            ureq::ErrorKind::Io => { /* I/O error during transfer */ }
            _ => {}
        }
    }
}
```

### Retry Pattern
```rust
fn fetch_with_retry<T: serde::de::DeserializeOwned>(
    agent: &ureq::Agent,
    url: &str,
    max_retries: u32,
) -> Result<T, ureq::Error> {
    let mut attempt = 0;
    loop {
        match agent.get(url).call() {
            Ok(resp) => return Ok(resp.into_json()?),
            Err(e) if attempt + 1 >= max_retries => return Err(e),
            Err(e) => {
                log::warn!("Attempt {}/{} failed: {:?}", attempt + 1, max_retries, e);
                std::thread::sleep(Duration::from_millis(100 * 2_u64.pow(attempt))); // exponential backoff
                attempt += 1;
            }
        }
    }
}
```

## Background Network Thread

### Pattern: Fire-and-Forget Fetch
```rust
fn spawn_fetch(cid: xous::CID, url: String) {
    std::thread::spawn(move || {
        let agent = create_http_agent();
        // Scalars carry 4 usizes only: put the body in shared state (Arc<Mutex<..>>) or
        // send it as a memory message (xous_ipc::Buffer), then signal completion.
        let (ok, len) = match agent.get(&url).call().map(|r| r.into_string()) {
            Ok(Ok(body)) => (1, body.len()),
            _ => (0, 0),
        };
        xous::send_message(cid, xous::Message::new_scalar(NetworkOp::FetchComplete as usize, ok, len, 0, 0)).ok();
    });
}
```

### Pattern: Polling Sync Thread
```rust
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

struct SyncThread {
    running: Arc<AtomicBool>,
    data: Arc<Mutex<Option<SyncData>>>,
}

impl SyncThread {
    fn start(cid: xous::CID, interval_ms: usize) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let data = Arc::new(Mutex::new(None));

        let running_clone = running.clone();
        let data_clone = data.clone();

        std::thread::spawn(move || {
            let tt = ticktimer_server::Ticktimer::new().unwrap();
            let agent = create_http_agent();

            while running_clone.load(Ordering::Relaxed) {
                // Fetch data
                if let Ok(resp) = agent.get("https://api.example.com/sync").call() {
                    if let Ok(new_data) = resp.into_json::<SyncData>() {
                        *data_clone.lock().unwrap() = Some(new_data);

                        // Notify main thread
                        xous::send_message(cid,
                            xous::Message::new_scalar(
                                NetworkOp::SyncComplete as usize, 0, 0, 0, 0
                            )
                        ).ok();
                    }
                }

                // Sleep between syncs; stop() takes effect after the current sleep
                tt.sleep_ms(interval_ms).ok();
            }
        });

        Self { running, data }
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }

    fn get_data(&self) -> Option<SyncData> {
        self.data.lock().unwrap().clone()
    }
}
```

### Pattern: Receiving Data via TCP
```rust
fn spawn_tcp_receiver(cid: xous::CID, port: u16) {
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(format!("0.0.0.0:{}", port)) {
            Ok(l) => l,
            Err(e) => {
                log::error!("Failed to bind: {:?}", e);
                return;
            }
        };

        log::info!("Listening on port {}", port);

        loop {
            match listener.accept() {
                Ok((mut stream, addr)) => {
                    log::info!("Connection from {}", addr);
                    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();

                    let mut data = Vec::new();
                    if stream.read_to_end(&mut data).is_ok() {
                        // Store data somewhere accessible
                        // Signal main thread
                        xous::send_message(cid,
                            xous::Message::new_scalar(
                                NetworkOp::DataReceived as usize,
                                data.len(), 0, 0, 0
                            )
                        ).ok();
                    }
                }
                Err(e) => {
                    log::warn!("Accept failed: {:?}", e);
                }
            }
        }
    });
}
```

## TLS Certificate Handling

First connection to a new host may prompt user to trust the certificate:

```text
First request to a new host:
- tls::xtls::TlsConnector probes the certificate chain
- may show a trust dialog to the user
- trusted certs are stored in the PDDB
Subsequent requests use the cached trust.
```

## WiFi Status

For WiFi hardware control (scanning, enable/disable), see the **System Agent** (`agents/system.md`).

```rust
// Check if WiFi is connected using the net service.
// `network` is a field of the app: Option<net::NetManager>. See "One NetManager, kept" below.
let netmgr = self.network.get_or_insert_with(net::NetManager::new); // no args; NOT net::Net::new(&xns)

if let Some(ipv4) = netmgr.get_ipv4_config() {
    log::info!("Connected, IP: {:?}", ipv4.addr);
    // Proceed with network operations
} else {
    log::warn!("No network connection");
    // Use cached data or queue request
}
```

### One NetManager, kept

**Never let the last `net::NetManager` of a process drop. Make one when it is first needed and keep
it in the app for as long as the app runs.** Not `net::NetManager::new().get_ipv4_config()` as a
temporary: that cuts the connection `std::net` uses.

Why: the kernel gives a process one connection per server, whoever asks. `std::net` looks its
connection to the net service up once and keeps the number for good. `NetManager` gets the same
number, and when the last one drops, `NetConn`'s drop (`services/net/src/lib.rs`) disconnects it.
From then on every socket call of the process goes to a dead connection: `bind` and `accept` fail or
panic, also in threads that never saw the manager. The panic takes the whole app with it.

It hides well. If the manager is dropped before `std::net` is used for the first time, `std` gets a
fresh connection and the first listener works; the second time the app asks for its address the
connection is cut. An app that asks while it listens, for example on each redraw, dies at once. A
host build shows nothing, because there is no net service. So test on Xous in an emulator: open the
listener, make a real exchange, close it, do that again, then leave the app, come back, and do it a
third time. Four apps failed that and pass it now (2026-12-23).

By its source the same holds for the other connections `std` keeps (read, not tried):
`ticktimer_server::Ticktimer` (`thread::sleep`, `Instant`, `Mutex`), `xous_names::XousNames` (the
first use of `std::net` and of DNS) and `dns::Dns`. Keep one of each that the app uses. An app on
the kit has the first two: `main` keeps `XousNames`, and the appkit's `Screen` keeps a `Ticktimer`.

## Offline-First Patterns

Precursor often operates without WiFi. Design for it:

### Queue-and-Flush
```rust
struct SyncQueue {
    pending: Vec<PendingRequest>,
}

impl SyncQueue {
    fn enqueue(&mut self, req: PendingRequest) {
        self.pending.push(req);
        // Save queue to PDDB so it survives restarts
        self.save_to_pddb();
    }

    fn flush(&mut self, agent: &ureq::Agent) {
        // Requests are sent in order; stop at the first failure and keep the rest.
        let sent = self.pending.iter().take_while(|req| req.execute(agent).is_ok()).count();
        self.pending.drain(..sent);
        self.save_to_pddb();
    }
}
```

### Graceful Degradation
```rust
fn fetch_or_cache(pddb: &Pddb, agent: &ureq::Agent, url: &str) -> Option<Data> {
    // Try network first
    match agent.get(url).call() {
        Ok(resp) => {
            let data: Data = resp.into_json().ok()?;
            cache_to_pddb(pddb, &data);  // Update cache
            Some(data)
        }
        Err(_) => {
            // Fall back to cached data
            load_from_pddb(pddb)
        }
    }
}
```

## Battery-Aware Networking

WiFi is the biggest power consumer. Adjust behavior based on power state (see System Agent for `com.is_charging()?`):

| Scenario | Poll Interval | WiFi |
|----------|--------------|------|
| Charging + foreground | 5-10s | Always on |
| Battery + foreground | 30-60s | On during sync only |
| Background | 5+ min | Off between syncs |

```rust
fn sync_interval_ms(&self) -> usize {
    if self.is_charging {
        10_000   // 10s when charging
    } else if self.is_foreground {
        60_000   // 60s on battery, foreground
    } else {
        300_000  // 5min background
    }
}
```

## Cargo.toml
```toml
[dependencies]
# For HTTPS
ureq = { version = "2.9.4", features = ["json"] }
tls = { path = "../../libs/tls" }

# For JSON
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"

# std::net requires no additional dependencies
# For WiFi state: net = { path = "../../services/net" }
```

## Quality Criteria

- [ ] Timeouts set on all connections
- [ ] Errors handled gracefully (no panics)
- [ ] Network operations in background threads
- [ ] One `net::NetManager`, made at first need and never dropped while the app runs
- [ ] Main thread notified via messages
- [ ] Retry logic for transient failures
- [ ] User feedback during network operations
- [ ] Graceful degradation when offline
- [ ] Offline-first with PDDB cache/queue
- [ ] Battery-aware polling intervals

## Handoff

Provide to Build/Testing:
1. API endpoints used
2. Authentication requirements
3. Data formats (JSON schemas)
4. Required dependencies (ureq, tls, net)
5. Background thread design
6. Offline fallback strategy
7. Power budget (polling intervals)
