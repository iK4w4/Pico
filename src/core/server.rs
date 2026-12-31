//! Tiny built-in static file server (std-only) with per-root SSE
//! live reload, HTTP/1.1 keep-alive, and single-range support.
//!
//! Opened local files/folders are registered as *roots* and
//! served over `http://127.0.0.1:<random port>/r/<root-token>/<rel>`
//! so that relative assets, `fetch()` and ES modules work — they
//! all break on `file://`. One server instance serves every root
//! for the app's lifetime. Root tokens are unguessable 64-bit
//! values, not sequence numbers, so another local process that
//! can see the listening port cannot enumerate the user's opened
//! folders by guessing `1, 2, 3…`.
//!
//! Lifecycle: roots are reference-counted by the tabs
//! that show them. [`FileServer::register_root`] takes a
//! reference; [`FileServer::release_root`] drops one; at zero the
//! root stops being served and its reload subscribers are
//! dropped.
//!
//! Live reload: reload events are scoped per root. A
//! page served from root R subscribes to `/__pico/events/<R>`
//! and is only reloaded when R changes.
//!
//! Security posture (see SECURITY.md for the full register):
//! - Every request must carry a `Host` header naming this
//!   loopback server (127.0.0.1 / localhost / `[::1]`, with our
//!   port when a port is present). A DNS-rebinding site resolves
//!   its own name to 127.0.0.1 but cannot forge the Host header
//!   from a browser, so rebinding dies here with 403.
//! - No CORS headers are emitted, ever.
//! - Connections, header bytes, header count and SSE subscribers
//!   are all capped; header reads have a per-read timeout *and*
//!   a total deadline (slow-loris).
//! - Paths are percent-decoded exactly once, then normalized as
//!   strings (backslashes, NULs, `:` segments, Windows device
//!   names, trailing dot/space tricks refused) *before* the
//!   filesystem is touched, and the canonical target must
//!   remain inside the canonical root.
//!
//! HEAD responses never carry a body — the 416 responder and
//! the events-branch error responses now thread `send_body`
//! through like every other responder. (The malformed-head
//! error responses keep their body: a request whose head
//! cannot be parsed has no knowable method, and a conforming
//! HEAD client never reaches them.)

use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::addr::is_safe_local_path;

/// URL prefix of the live-reload event endpoint. The full path
/// is `/__pico/events/<root-token>` (per-root events).
pub const EVENTS_PREFIX: &str = "/__pico/events/";

/// URL prefix of the live-reload client script. The full path
/// is `/__pico/reload.js/<root-token>`. The client is served as
/// a same-origin *file*: the previous inline
/// `<script>` injection was silently blocked by any served page
/// carrying its own `script-src 'self'` CSP, which killed live
/// reload for exactly the pages most likely to have one. A
/// `src` reference to our own origin is permitted by
/// `script-src 'self'`, and the URL stays token-scoped like the
/// events endpoint it connects to.
pub const RELOAD_SCRIPT_PREFIX: &str = "/__pico/reload.js/";

/// Total request-head budget (request line + all headers).
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum simultaneous connections (files and SSE combined).
pub const MAX_CONNECTIONS: usize = 64;
/// Maximum simultaneous live-reload subscribers per root.
pub const MAX_SSE_SUBSCRIBERS_PER_ROOT: usize = 8;
/// Maximum requests served on one keep-alive connection.
pub const MAX_REQUESTS_PER_CONNECTION: usize = 100;
/// HTML larger than this is streamed without script injection.
pub const MAX_INJECT_HTML_BYTES: u64 = 8 * 1024 * 1024;

const HEADER_TIMEOUT: Duration = Duration::from_secs(3);
const HEAD_TOTAL_DEADLINE: Duration = Duration::from_secs(5);
const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Absolute keep-alive connection lifetime: the per-head
/// deadlines reset every request, so without this a client
/// sending one request per idle window holds a connection
/// slot for MAX_REQUESTS_PER_CONNECTION idle windows.
const MAX_CONNECTION_LIFETIME: Duration = Duration::from_secs(120);

/// The tag injected into served HTML for root `root_id`: a
/// `src` reference to the reload client served by this server
/// (see [`RELOAD_SCRIPT_PREFIX`]).
pub fn reload_script(root_id: u64) -> String {
    format!("<script src=\"{RELOAD_SCRIPT_PREFIX}{root_id}\"></script>")
}

/// The live-reload client itself, served at
/// `/__pico/reload.js/<root_id>`. It connects an `EventSource`
/// to *that root's* reload endpoint and reloads the page on a
/// reload event. `EventSource` reconnects automatically with
/// backoff when the connection drops, so no client-side retry
/// loop is needed.
pub fn reload_client_js(root_id: u64) -> String {
    format!(
        "(function(){{try{{var es=new EventSource(\"{EVENTS_PREFIX}{root_id}\");\
         es.onmessage=function(ev){{if(ev.data===\"reload\"){{location.reload();}}}};\
         }}catch(e){{}})();"
    )
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn rw_read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn rw_write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Find the last occurrence of `needle` in `haystack`, comparing
/// ASCII case-insensitively. Byte-based, so offsets are always
/// exact (a Unicode lowercase pass could shift them).
fn rfind_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).rev().find(|&i| {
        haystack[i..i + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

/// Inject the live-reload script for `root_id` into an HTML
/// document: immediately before the last `</body>`
/// (case-insensitive) when present, appended at the end
/// otherwise.
pub fn inject_reload_script(html: &[u8], root_id: u64) -> Vec<u8> {
    if rfind_ascii_ci(html, RELOAD_SCRIPT_PREFIX.as_bytes()).is_some()
        || rfind_ascii_ci(html, EVENTS_PREFIX.as_bytes()).is_some()
    {
        return html.to_vec();
    }
    let script = reload_script(root_id);
    if let Some(pos) = rfind_ascii_ci(html, b"</body>") {
        let mut out = Vec::with_capacity(html.len() + script.len());
        out.extend_from_slice(&html[..pos]);
        out.extend_from_slice(script.as_bytes());
        out.extend_from_slice(&html[pos..]);
        out
    } else {
        let mut out = html.to_vec();
        out.extend_from_slice(script.as_bytes());
        out
    }
}

// ---------------------------------------------------------------------------
// Live-reload hub (per-root channels)
// ---------------------------------------------------------------------------

/// One SSE subscription. Dropping it removes the sender from the
/// hub, so disconnected clients free their slot immediately (not
/// just at the next broadcast).
pub struct ReloadSubscription {
    hub: Arc<ReloadHub>,
    root_id: u64,
    id: u64,
    rx: std::sync::mpsc::Receiver<()>,
}

impl ReloadSubscription {
    pub fn recv_timeout(&self, timeout: Duration) -> Result<(), std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for ReloadSubscription {
    fn drop(&mut self) {
        self.hub.remove(self.root_id, self.id);
    }
}

/// Fan-out hub for live-reload events, keyed by root: the
/// watcher for root R broadcasts only to R's subscribers.
/// The hub's mutable state under ONE lock:
/// the subscriber map and the dropped-root tombstone
/// set together, so a subscribe's dropped-check and its
/// insertion are atomic against a concurrent `drop_root` —
/// with two locks the check could pass, the drop could run
/// to completion, and the insertion could still land after
/// both, resurrecting a dead root's entry.
struct HubState {
    subs: HashMap<u64, HashMap<u64, std::sync::mpsc::Sender<()>>>,
    /// Tombstones of dropped roots. Root ids
    /// are random 64-bit tokens that are never reused, so a
    /// tombstone is permanent and the set is session-bounded.
    dropped: std::collections::HashSet<u64>,
}

pub struct ReloadHub {
    state: Mutex<HubState>,
    next_id: AtomicU64,
}

impl ReloadHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(HubState {
                subs: HashMap::new(),
                dropped: std::collections::HashSet::new(),
            }),
            next_id: AtomicU64::new(1),
        })
    }

    /// The tombstone makes the drop stick.
    pub fn try_subscribe(self: &Arc<Self>, root_id: u64) -> Option<ReloadSubscription> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        {
            // The dropped check and the
            // insertion happen under the SAME lock acquisition
            // that `drop_root` takes — no window between them.
            let mut state = lock(&self.state);
            if state.dropped.contains(&root_id) {
                return None;
            }
            let root_subs = state.subs.entry(root_id).or_default();
            if root_subs.len() >= MAX_SSE_SUBSCRIBERS_PER_ROOT {
                return None;
            }
            root_subs.insert(id, tx);
        }
        Some(ReloadSubscription {
            hub: Arc::clone(self),
            root_id,
            id,
            rx,
        })
    }

    fn remove(&self, root_id: u64, id: u64) {
        let mut state = lock(&self.state);
        if let Some(root_subs) = state.subs.get_mut(&root_id) {
            root_subs.remove(&id);
            if root_subs.is_empty() {
                state.subs.remove(&root_id);
            }
        }
    }

    /// Drop every subscriber of a root (the root went away; their
    /// SSE handlers see the channel disconnect and close) and
    /// tombstone it against late subscribes — atomically,
    /// under the one lock: a subscribe
    /// racing the drop either lands before it (and is swept)
    /// or after it (and sees the tombstone) — never between.
    pub fn drop_root(&self, root_id: u64) {
        let mut state = lock(&self.state);
        state.dropped.insert(root_id);
        state.subs.remove(&root_id);
    }

    /// Notify every subscriber of one root. Dead subscribers are
    /// dropped.
    pub fn broadcast(&self, root_id: u64) {
        let mut state = lock(&self.state);
        if let Some(root_subs) = state.subs.get_mut(&root_id) {
            root_subs.retain(|_, tx| tx.send(()).is_ok());
        }
    }

    pub fn subscriber_count(&self, root_id: u64) -> usize {
        lock(&self.state)
            .subs
            .get(&root_id)
            .map_or(0, std::collections::HashMap::len)
    }
}

/// MIME type for a file, by extension.
pub fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        // Formats the frozen table missed. Under
        // `nosniff` a wrong type is a refusal, not a cosmetic
        // issue — an unmapped `.vtt` means captions silently
        // never appear, and unmapped HLS/DASH manifests fail
        // their players' MIME checks outright.
        "vtt" => "text/vtt",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",
        "opus" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "yaml" | "yml" => "application/yaml",
        "csv" => "text/csv; charset=utf-8",
        "toml" => "application/toml",
        "webmanifest" => "application/manifest+json",
        "bmp" => "image/bmp",
        "xhtml" => "application/xhtml+xml",
        _ => "application/octet-stream",
    }
}

fn is_html(path: &Path) -> bool {
    mime_for(path).starts_with("text/html")
}

// ---------------------------------------------------------------------------
// Connection gate (a counter + RAII permit)
// ---------------------------------------------------------------------------

struct ConnectionGate {
    count: Mutex<usize>,
    max: usize,
}

struct ConnectionPermit {
    gate: Arc<ConnectionGate>,
}

impl ConnectionGate {
    fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(0),
            max,
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Option<ConnectionPermit> {
        let mut count = lock(&self.count);
        if *count >= self.max {
            return None;
        }
        *count += 1;
        Some(ConnectionPermit {
            gate: Arc::clone(self),
        })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut count = lock(&self.gate.count);
        *count = count.saturating_sub(1);
    }
}

// ---------------------------------------------------------------------------
// File server
// ---------------------------------------------------------------------------

/// One registered servable root and its outstanding tab
/// references.
struct RootEntry {
    path: PathBuf,
    refs: usize,
}

/// A running static file server bound to 127.0.0.1 on a random
/// free port.
pub struct FileServer {
    port: u16,
    roots: Arc<RwLock<HashMap<u64, RootEntry>>>,
    hub: Arc<ReloadHub>,
    gate: Arc<ConnectionGate>,
}

fn random_root_token() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    // Fresh RandomState keys are seeded from the OS by std;
    // combined with the time, pid and a monotonic counter
    // through a splitmix finalizer, the result is a 64-bit token
    // that cannot be enumerated by a process that merely knows
    // the server is up.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    std::process::id().hash(&mut hasher);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
        .hash(&mut hasher);
    COUNTER
        .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::SeqCst)
        .hash(&mut hasher);
    let mut x = hasher.finish();
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    if x == 0 {
        1
    } else {
        x
    }
}

impl FileServer {
    /// Bind 127.0.0.1:0 (OS picks a free port) and start
    /// accepting.
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let roots: Arc<RwLock<HashMap<u64, RootEntry>>> = Arc::new(RwLock::new(HashMap::new()));
        let hub = ReloadHub::new();
        let gate = ConnectionGate::new(MAX_CONNECTIONS);
        let thread_roots = Arc::clone(&roots);
        let thread_hub = Arc::clone(&hub);
        let thread_gate = Arc::clone(&gate);
        thread::spawn(move || {
            // The listener is BLOCKING, so `accept` itself is
            // the idle state — the thread wakes only when a
            // connection arrives (there is no polling loop
            // and no shutdown/stop flag for this
            // process-lifetime server, so a self-connect
            // wakeup has nothing to hook into). The sleep
            // below runs only on accept ERRORS: consecutive
            // errors back off from 10 ms up to 100 ms instead
            // of spinning at a flat 10 ms, and any successful
            // accept resets the backoff.
            let mut error_backoff = Duration::from_millis(10);
            loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        error_backoff = Duration::from_millis(10);
                        let Some(permit) = thread_gate.try_acquire() else {
                            // At capacity: refuse immediately
                            // rather than queueing threads.
                            drop(s);
                            continue;
                        };
                        let r = Arc::clone(&thread_roots);
                        let h = Arc::clone(&thread_hub);
                        thread::spawn(move || {
                            let _permit = permit;
                            handle_conn(s, port, r, h);
                        });
                    }
                    Err(_) => {
                        thread::sleep(error_backoff);
                        error_backoff = (error_backoff * 2).min(Duration::from_millis(100));
                    }
                }
            }
        });
        Ok(Self {
            port,
            roots,
            hub,
            gate,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The live-reload hub: broadcast on it (per root) to reload
    /// the pages served from that root.
    pub fn reload_hub(&self) -> Arc<ReloadHub> {
        Arc::clone(&self.hub)
    }

    /// Register a directory as a servable root and take one
    /// reference on it. Returns its token; registering the same
    /// directory again returns the existing token with the
    /// reference count bumped. Non-local (UNC/device-namespace)
    /// roots are refused before and after canonicalisation.
    pub fn register_root(&self, root: &Path) -> std::io::Result<u64> {
        if !is_safe_local_path(root) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to serve a network or device-namespace path",
            ));
        }
        let canon = root.canonicalize()?;
        if !is_safe_local_path(&canon) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path resolves to a network location; refusing to serve it",
            ));
        }
        // A root that IS (or sits inside) a credential store
        // is refused outright: opening an HTML file inside
        // `.ssh`/`.git`/the WebView2 profile would otherwise
        // make that folder the root, and every sibling would
        // serve under a root-relative name the deny list
        // never sees. Judged on the canonical path, so an
        // alias into a sensitive dir is refused too. Generic
        // folder names (Downloads, Documents, a project dir)
        // are not sensitive roots and serve as before.
        if root_is_sensitive_dir(&canon) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to serve a credential or profile directory",
            ));
        }
        let mut map = rw_write(&self.roots);
        for (id, entry) in map.iter_mut() {
            if entry.path == canon {
                entry.refs += 1;
                return Ok(*id);
            }
        }
        let mut token = random_root_token();
        while map.contains_key(&token) {
            token = random_root_token();
        }
        map.insert(
            token,
            RootEntry {
                path: canon,
                refs: 1,
            },
        );
        Ok(token)
    }

    /// Drop one reference on a root. When the last reference
    /// goes, the root is unregistered: its URLs start returning
    /// 404 and its reload subscribers are disconnected.
    /// Releasing an unknown or already-released token is a
    /// no-op.
    pub fn release_root(&self, id: u64) {
        let gone = {
            let mut map = rw_write(&self.roots);
            match map.get_mut(&id) {
                Some(entry) => {
                    entry.refs = entry.refs.saturating_sub(1);
                    if entry.refs == 0 {
                        map.remove(&id);
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        };
        if gone {
            self.hub.drop_root(id);
        }
    }

    /// A second handle onto the same server — roots, hub and
    /// gate are shared `Arc`s, so handles are interchangeable.
    /// For background threads that need root lookups after the
    /// app took ownership.
    pub fn clone_handle(&self) -> Self {
        Self {
            port: self.port,
            roots: self.roots.clone(),
            hub: self.hub.clone(),
            gate: self.gate.clone(),
        }
    }

    /// Outstanding references on a root (diagnostics/tests).
    pub fn root_refs(&self, id: u64) -> Option<usize> {
        rw_read(&self.roots).get(&id).map(|e| e.refs)
    }

    pub fn root_path(&self, id: u64) -> Option<PathBuf> {
        rw_read(&self.roots).get(&id).map(|e| e.path.clone())
    }

    /// Build the URL for a file inside a root. `rel` uses `/`
    /// separators.
    pub fn url_for(&self, root_id: u64, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        if rel.is_empty() {
            format!("{}/r/{}/", self.base(), root_id)
        } else {
            format!("{}/r/{}/{}", self.base(), root_id, percent_encode_path(rel))
        }
    }

    /// If `url` is served by this server, return the root token
    /// it targets.
    pub fn root_id_for_url(&self, url: &str) -> Option<u64> {
        self.url_parts(url).map(|(id, _)| id)
    }

    /// Structured parse of a Pico server URL: the
    /// root token and the percent-decoded relative path, or
    /// `None` when the URL is not one of this server's
    /// `/r/<token>/…` URLs. Positional parsing — no substring
    /// splitting on `/r/`, which a page path could itself
    /// contain.
    pub fn url_parts(&self, url: &str) -> Option<(u64, String)> {
        let base = self.base();
        let rest = url.strip_prefix(&base)?.strip_prefix("/r/")?;
        let (id_str, rel_raw) = match rest.split_once('/') {
            Some((a, b)) => (a, b),
            None => (rest, ""),
        };
        if id_str.is_empty() || !id_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let id: u64 = id_str.parse().ok()?;
        // The query string is not part of the file path.
        let rel_raw = rel_raw.split(['?', '#']).next().unwrap_or("");
        let rel = percent_decode(rel_raw)?;
        Some((id, rel))
    }
}

/// Is `url` a URL served by a Pico static server on `port`?
/// True iff the scheme is http, the authority's host — userinfo
/// stripped, one trailing dot allowed — is 127.0.0.1, localhost
/// or `[::1]`, the port equals `port` (an absent port means the
/// http default, 80), and the path begins with `/r/`.
pub fn is_served_url(url: &str, port: u16) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    // Backslash ends the authority in WHATWG parsing:
    // `http://evil.example\@127.0.0.1:<port>/r/x` connects
    // to evil.example, so it must not classify as served.
    let auth_end = rest
        .find(|c| ['/', '\\', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let path = &rest[auth_end..];
    if !path.starts_with("/r/") {
        return false;
    }
    // Strip userinfo: everything up to the LAST '@'.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port_part) = if let Some(inner) = host_port.strip_prefix('[') {
        let Some(close) = inner.find(']') else {
            return false;
        };
        let tail = &inner[close + 1..];
        let p = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return false;
        };
        (&inner[..close], p)
    } else {
        match host_port.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        }
    };
    // A single trailing dot is the same host; two are not.
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.ends_with('.') {
        return false;
    }
    let host_ok = host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("::1");
    if !host_ok {
        return false;
    }
    let url_port = match port_part {
        None => 80,
        Some(p) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            match p.parse::<u16>() {
                Ok(n) => n,
                Err(_) => return false,
            }
        }
    };
    url_port == port
}

fn percent_encode_path(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len());
    for b in rel.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b'('
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decode a percent-encoded URL path segment string. Decoding
/// happens exactly once: `%252e` becomes the literal text
/// `%2e`, never `.`.
pub fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Request parsing (pure — host-testable without a socket)
// ---------------------------------------------------------------------------

/// A parsed, validated request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRequest {
    pub method: String,
    /// Origin-form target (`/path?query`), exactly as sent.
    pub target: String,
    pub host: String,
    /// "HTTP/1.0" or "HTTP/1.1".
    pub version: String,
    /// Whether the connection may be reused for another request:
    /// HTTP/1.1 unless `Connection: close`, HTTP/1.0 only with
    /// `Connection: keep-alive`, and never when the request
    /// declares a body (bodies are not consumed, so reuse could
    /// desync).
    pub keep_alive: bool,
    /// Raw `Range` header value, if any (parsed later, when the
    /// target file's length is known).
    pub range: Option<String>,
    /// Raw `If-None-Match` value, if any (cache
    /// validators — evaluated against the target file's ETag).
    pub if_none_match: Option<String>,
    /// Raw `If-Modified-Since` value, if any.
    pub if_modified_since: Option<String>,
    /// Raw `If-Range` value, if any (a range resume
    /// applies only while the validator still matches).
    pub if_range: Option<String>,
}

/// Validate a `Host` header value against this server. Only the
/// loopback spellings are accepted — one trailing dot on the
/// host included, matching [`is_served_url`]'s classification,
/// so a URL that classifies as served is not then refused here
/// — and an explicit port must be ours. This is the
/// DNS-rebinding wall: a rebinding hostname is neither
/// `localhost` nor a loopback literal, so it fails here.
pub fn validate_host_header(value: &str, expected_port: u16) -> bool {
    let v = value.trim().to_ascii_lowercase();
    if v.is_empty()
        || v.len() > 255
        || v.chars().any(|c: char| c.is_control() || c.is_whitespace())
        || v.contains('@')
    {
        return false;
    }
    let (host, port) = if let Some(rest) = v.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return false;
        };
        let host = &rest[..close];
        let tail = &rest[close + 1..];
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            match parse_port(p) {
                Some(p) => Some(p),
                None => return false,
            }
        } else {
            return false;
        };
        (host.to_string(), port)
    } else {
        if v.matches(':').count() > 1 {
            return false;
        }
        match v.split_once(':') {
            Some((h, p)) => match parse_port(p) {
                Some(p) => (h.to_string(), Some(p)),
                None => return false,
            },
            None => (v.clone(), None),
        }
    };
    if let Some(p) = port {
        if p != expected_port {
            return false;
        }
    }
    // One trailing dot is the same host; two are not — the
    // exact rule `is_served_url` classifies by.
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.ends_with('.') {
        return false;
    }
    host == "localhost" || host == "127.0.0.1" || host == "::1"
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// Parse and validate a complete request head (request line,
/// headers, terminating blank line). Errors are HTTP status
/// codes — 400 when malformed, 403 when the Host is not this
/// loopback server, 431 when the head is oversized.
pub fn parse_request_head(block: &[u8], expected_port: u16) -> Result<ParsedRequest, u16> {
    if block.len() > MAX_HEADER_BYTES {
        return Err(431);
    }
    let text = std::str::from_utf8(block).map_err(|_| 400u16)?;
    if !text.ends_with("\r\n\r\n") && !text.ends_with("\n\n") {
        return Err(400); // head must be properly terminated
    }
    let mut lines = text.split('\n');
    let request_line = lines.next().ok_or(400u16)?.trim_end_matches('\r');
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(400u16)?;
    let target = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some()
        || method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || (version != "HTTP/1.0" && version != "HTTP/1.1")
    {
        return Err(400);
    }
    // Origin-form only: absolute-form URIs (`http://other/...`)
    // and network-path targets (`//other/...`) are refused.
    if !target.starts_with('/')
        || target.starts_with("//")
        || target.contains('\\')
        || target.contains('#')
        || target.chars().any(|c: char| c.is_control())
    {
        return Err(400);
    }

    let mut host: Option<String> = None;
    let mut connection_close = false;
    let mut connection_keep_alive = false;
    let mut has_body = false;
    let mut range: Option<String> = None;
    let mut if_none_match: Option<String> = None;
    let mut if_modified_since: Option<String> = None;
    let mut if_range: Option<String> = None;
    let mut header_count = 0usize;
    let mut terminated = false;
    for raw_line in lines {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            terminated = true;
            break;
        }
        header_count += 1;
        if header_count > 64 {
            return Err(431);
        }
        // No obsolete line folding, no nameless headers.
        if line.starts_with([' ', '\t']) {
            return Err(400);
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(400);
        };
        if name.is_empty() || !name.bytes().all(is_token_char) {
            return Err(400);
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            if host.is_some() {
                return Err(400); // exactly one Host header
            }
            host = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("connection") {
            for tok in value.split(',') {
                let tok = tok.trim();
                if tok.eq_ignore_ascii_case("close") {
                    connection_close = true;
                } else if tok.eq_ignore_ascii_case("keep-alive") {
                    connection_keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            // Any declared body forbids connection reuse (bodies
            // are never consumed, so reuse could desync).
            match value.parse::<u64>() {
                Ok(0) => {}
                Ok(_) => has_body = true,
                Err(_) => return Err(400),
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            has_body = true;
        } else if name.eq_ignore_ascii_case("range") && range.is_none() {
            range = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("if-none-match") && if_none_match.is_none() {
            if_none_match = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("if-modified-since") && if_modified_since.is_none() {
            if_modified_since = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("if-range") && if_range.is_none() {
            if_range = Some(value.to_string());
        }
    }
    if !terminated {
        return Err(400);
    }
    let host = host.ok_or(400u16)?;
    if !validate_host_header(&host, expected_port) {
        return Err(403);
    }
    let keep_alive = !has_body
        && if version == "HTTP/1.1" {
            !connection_close
        } else {
            connection_keep_alive
        };
    Ok(ParsedRequest {
        method: method.to_string(),
        target: target.to_string(),
        host,
        version: version.to_string(),
        keep_alive,
        range,
        if_none_match,
        if_modified_since,
        if_range,
    })
}

/// Outcome of parsing a `Range` header value against a body
/// length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOutcome {
    /// Malformed, multi-range, or a unit we do not speak: ignore
    /// the header and serve the full body (RFC-sanctioned).
    Ignore,
    /// Satisfiable single range, inclusive byte offsets: 206.
    Slice(u64, u64),
    /// Well-formed but unsatisfiable for this length: 416.
    Unsatisfiable,
}

pub fn parse_range(value: &str, len: u64) -> RangeOutcome {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Ignore; // a range unit we do not speak
    };
    if spec.contains(',') {
        return RangeOutcome::Ignore; // multi-range (RFC 9110 allows ignoring)
    }
    let Some((a, b)) = spec.split_once('-') else {
        return RangeOutcome::Ignore;
    };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() && b.is_empty() {
        return RangeOutcome::Ignore;
    }
    if (!a.is_empty() && !a.bytes().all(|c| c.is_ascii_digit()))
        || (!b.is_empty() && !b.bytes().all(|c| c.is_ascii_digit()))
    {
        return RangeOutcome::Ignore;
    }
    if a.is_empty() {
        // Suffix range: the last b bytes. The digit check above
        // means this parse can only fail on u64 overflow — a
        // suffix longer than any file — so clamp to whole.
        let n: u64 = b.parse().unwrap_or(u64::MAX);
        if n == 0 {
            // RFC 9110 §14: a zero suffix length is
            // an *invalid* range-set — ignore the header and
            // serve the full body. 416 is reserved for valid
            // range-sets that do not overlap the representation.
            return RangeOutcome::Ignore;
        }
        if len == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        if n >= len {
            return RangeOutcome::Slice(0, len - 1);
        }
        return RangeOutcome::Slice(len - n, len - 1);
    }
    let start: u64 = match a.parse() {
        Ok(n) => n,
        Err(_) => return RangeOutcome::Ignore, // overflow: nonsense value
    };
    if b.is_empty() {
        if start >= len {
            return RangeOutcome::Unsatisfiable;
        }
        return RangeOutcome::Slice(start, len - 1);
    }
    let end: u64 = match b.parse() {
        Ok(n) => n,
        Err(_) => return RangeOutcome::Ignore,
    };
    if end < start {
        // RFC 9110 §14: last-byte-pos before
        // first-byte-pos is an invalid range-set — ignore the
        // header (serve 200), never 416.
        return RangeOutcome::Ignore;
    }
    if start >= len {
        return RangeOutcome::Unsatisfiable;
    }
    RangeOutcome::Slice(start, end.min(len - 1))
}

// ---------------------------------------------------------------------------
// Cache validators (RFC 9110 §13)
// ---------------------------------------------------------------------------

/// The cache validators for one served representation: an ETag
/// and the file's modification time (whole seconds, the
/// granularity HTTP dates carry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileValidators {
    pub etag: String,
    pub last_modified_secs: Option<u64>,
}

/// Weak ETag for a file from its metadata: length + mtime in
/// nanoseconds.
pub fn validators_for_metadata(meta: &std::fs::Metadata) -> FileValidators {
    let (secs, nanos) = match meta.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (Some(d.as_secs()), d.subsec_nanos()),
            Err(_) => (None, 0),
        },
        Err(_) => (None, 0),
    };
    let nanos_total = u128::from(secs.unwrap_or(0)) * 1_000_000_000 + u128::from(nanos);
    FileValidators {
        etag: format!("W/\"{}-{}\"", meta.len(), nanos_total),
        last_modified_secs: secs,
    }
}

/// Strong ETag for an in-memory body (the injected HTML): the
/// SHA-256 of the exact bytes served, so a same-second,
/// same-length edit can never revalidate to a stale page.
pub fn strong_etag_for_bytes(body: &[u8]) -> String {
    let mut h = crate::core::sha256::Sha256::new();
    h.update(body);
    format!("\"{}\"", h.finalize_hex())
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Format epoch seconds as an IMF-fixdate (`Sun, 06 Nov 1994
/// 08:49:37 GMT`) — the only date format HTTP senders generate.
pub fn format_http_date(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    // 1970-01-01 was a Thursday (index 4 with Sunday = 0).
    let weekday = WEEKDAYS[((days + 4).rem_euclid(7)) as usize];
    format!(
        "{weekday}, {d:02} {} {y} {:02}:{:02}:{:02} GMT",
        MONTHS[(m - 1) as usize],
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// Days since 1970-01-01 → (year, month, day). Howard
/// Hinnant's `civil_from_days` algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Days since 1970-01-01 for a civil date (inverse of
/// [`civil_from_days`]).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = u64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + (u64::from(d) - 1);
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Days in `month` (1-based) of the proleptic Gregorian `year`.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    }
}

/// A field of exactly `width` ASCII digits (no sign, no
/// spaces), as the fixed-width parts of an IMF-fixdate are.
fn fixed_digits(field: &str, width: usize) -> Option<u32> {
    if field.len() != width || !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    field.parse().ok()
}

/// Parse an IMF-fixdate back to epoch seconds. Anything else
/// (RFC 850 dates, asctime, garbage) returns `None` and the
/// header is ignored, which RFC 9110 permits recipients to do
/// for formats they do not generate.
pub fn parse_http_date(text: &str) -> Option<u64> {
    // Shape: "Sun, 06 Nov 1994 08:49:37 GMT" — fixed fields.
    let text = text.trim();
    let (_, rest) = text.split_once(", ")?;
    let mut parts = rest.split(' ');
    let day = fixed_digits(parts.next()?, 2)?;
    let month_name = parts.next()?;
    let month = MONTHS.iter().position(|m| *m == month_name)? as u32 + 1;
    let year = i64::from(fixed_digits(parts.next()?, 4)?);
    let mut hms = parts.next()?.split(':');
    let hh = u64::from(fixed_digits(hms.next()?, 2)?);
    let mm = u64::from(fixed_digits(hms.next()?, 2)?);
    let ss = u64::from(fixed_digits(hms.next()?, 2)?);
    if hms.next().is_some()
        || parts.next()? != "GMT"
        || parts.next().is_some()
        || !(1..=days_in_month(year, month)).contains(&day)
        || hh > 23
        || mm > 59
        || ss > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// The opaque tag of an ETag value, with any weak indicator
/// stripped — the basis of weak comparison (RFC 9110 §8.8.3).
fn etag_opaque(etag: &str) -> &str {
    let t = etag.trim();
    t.strip_prefix("W/").unwrap_or(t)
}

/// Does an `If-None-Match` header match `etag`? Weak
/// comparison over the comma-separated list; `*` matches any
/// current representation.
pub fn if_none_match_matches(header: &str, etag: &str) -> bool {
    header.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || etag_opaque(candidate) == etag_opaque(etag)
    })
}

/// Evaluate a conditional GET/HEAD (RFC 9110 §13.2.2):
/// `If-None-Match` takes precedence; `If-Modified-Since` is
/// consulted only in its absence. True = the client's copy is
/// fresh, answer 304.
pub fn is_fresh(
    if_none_match: Option<&str>,
    if_modified_since: Option<&str>,
    validators: &FileValidators,
) -> bool {
    if let Some(inm) = if_none_match {
        return if_none_match_matches(inm, &validators.etag);
    }
    if let (Some(ims), Some(mtime)) = (if_modified_since, validators.last_modified_secs) {
        if let Some(since) = parse_http_date(ims) {
            return mtime <= since;
        }
    }
    false
}

/// Does an `If-Range` value still match the representation
/// (RFC 9110 §13.1.5)? An ETag value demands *strong*
/// comparison — a weak ETag (ours, for streamed files) never
/// matches, so the range is dropped and the full body is sent.
/// A date value matches when it equals the representation's
/// Last-Modified second.
pub fn if_range_matches(value: &str, validators: &FileValidators) -> bool {
    let value = value.trim();
    if value.starts_with('"') || value.starts_with("W/") {
        !validators.etag.starts_with("W/") && etag_opaque(value) == etag_opaque(&validators.etag)
    } else {
        match (parse_http_date(value), validators.last_modified_secs) {
            (Some(date), Some(mtime)) => date == mtime,
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

/// Read one header line (through `\n`) without ever buffering
/// more than the global head budget. 431 when the budget is
/// exceeded, 400 on EOF before the line completes or when the
/// total head deadline passes mid-line (a byte-dribbling peer
/// must not stretch one line past the deadline).
fn read_header_line(
    reader: &mut impl BufRead,
    budget: &mut usize,
    deadline: Instant,
) -> Result<Vec<u8>, u16> {
    let mut line = Vec::new();
    loop {
        if Instant::now() > deadline {
            return Err(408);
        }
        let available = reader.fill_buf().map_err(|_| 400u16)?;
        if available.is_empty() {
            return Err(400);
        }
        match available.iter().position(|b| *b == b'\n') {
            Some(pos) => {
                let take = pos + 1;
                if take > *budget {
                    return Err(431);
                }
                line.extend_from_slice(&available[..take]);
                reader.consume(take);
                *budget -= take;
                return Ok(line);
            }
            None => {
                if available.len() > *budget {
                    return Err(431);
                }
                line.extend_from_slice(available);
                let n = available.len();
                reader.consume(n);
                *budget -= n;
            }
        }
    }
}

/// Outcome of trying to read one request head.
enum HeadRead {
    Head(Vec<u8>),
    /// Peer closed (or idled out) before a complete head arrived.
    Closed,
    /// Head exceeded the byte budget.
    TooLarge,
    /// Total deadline hit mid-head (slow-loris).
    TimedOut,
}

fn read_head(reader: &mut impl BufRead, deadline: Instant) -> HeadRead {
    let mut block: Vec<u8> = Vec::with_capacity(1024);
    let mut budget = MAX_HEADER_BYTES;
    let mut lines = 0usize;
    loop {
        if Instant::now() > deadline {
            return HeadRead::TimedOut;
        }
        match read_header_line(reader, &mut budget, deadline) {
            Ok(line) => {
                block.extend_from_slice(&line);
                if line == b"\r\n" || line == b"\n" {
                    return HeadRead::Head(block);
                }
                lines += 1;
                if lines > 65 {
                    return HeadRead::TooLarge;
                }
            }
            Err(431) => return HeadRead::TooLarge,
            Err(408) => return HeadRead::TimedOut,
            Err(_) => return HeadRead::Closed,
        }
    }
}

fn handle_conn(
    stream: TcpStream,
    port: u16,
    roots: Arc<RwLock<HashMap<u64, RootEntry>>>,
    hub: Arc<ReloadHub>,
) {
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    // Loopback latency matters more than packet coalescing here:
    // without NODELAY, the head/body two-write pattern stalls
    // ~40 ms per response against the peer's delayed ACK.
    let _ = stream.set_nodelay(true);
    let read_half = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::with_capacity(4096, read_half);
    let mut writer = stream;
    let mut served = 0usize;
    let accepted_at = Instant::now();

    loop {
        if accepted_at.elapsed() >= MAX_CONNECTION_LIFETIME {
            return;
        }
        // The first head gets the strict header timeout;
        // subsequent heads on a keep-alive connection get the
        // idle timeout. Both are bounded by a total deadline (L1).
        let _ = writer.set_read_timeout(Some(if served == 0 {
            HEADER_TIMEOUT
        } else {
            KEEPALIVE_IDLE_TIMEOUT
        }));
        let deadline = Instant::now() + HEAD_TOTAL_DEADLINE.max(KEEPALIVE_IDLE_TIMEOUT);
        let block = match read_head(&mut reader, deadline) {
            HeadRead::Head(b) => b,
            HeadRead::TooLarge => {
                // Malformed-head error: the method is unknowable,
                // so this response keeps its body (see module doc).
                let _ = respond_bytes(
                    &mut writer,
                    431,
                    "text/plain; charset=utf-8",
                    status_message(431),
                    true,
                    true,
                );
                return;
            }
            HeadRead::Closed | HeadRead::TimedOut => return,
        };

        let req = match parse_request_head(&block, port) {
            Ok(r) => r,
            Err(status) => {
                let _ = respond_bytes(
                    &mut writer,
                    status,
                    "text/plain; charset=utf-8",
                    status_message(status),
                    true,
                    true,
                );
                return;
            }
        };
        served += 1;
        let close_after = !req.keep_alive || served >= MAX_REQUESTS_PER_CONNECTION;
        // The body is suppressed for HEAD only.
        let send_body = req.method != "HEAD";

        if dispatch_request(&mut writer, &req, &roots, &hub, close_after, send_body) {
            return;
        }
        // Keep-alive: loop for the next request. Any buffered
        // pipelined bytes stay in `reader` — correct.
    }
}

/// Dispatch one parsed request (split out of `handle_conn`:
/// the connection loop above owns reading and keep-alive;
/// this owns where a request goes). Returns true when the
/// connection is finished — every dispatch arm closes after
/// itself except a completed file serve, which ends the
/// connection only when `close_after` says so.
fn dispatch_request(
    writer: &mut TcpStream,
    req: &ParsedRequest,
    roots: &Arc<RwLock<HashMap<u64, RootEntry>>>,
    hub: &Arc<ReloadHub>,
    close_after: bool,
    send_body: bool,
) -> bool {
    let path = req.target.split(['?', '#']).next().unwrap_or("/");

    if let Some(id_str) = path.strip_prefix(EVENTS_PREFIX) {
        match id_str.parse::<u64>() {
            Ok(root_id) if req.method == "GET" && rw_read(roots).contains_key(&root_id) => {
                serve_events(writer, hub, root_id);
            }
            Ok(_) if req.method == "GET" => {
                let _ = respond_bytes(
                    writer,
                    404,
                    "text/plain; charset=utf-8",
                    b"404 Not Found",
                    send_body,
                    true,
                );
            }
            Ok(_) => {
                // Non-GET on the events endpoint: 405; for
                // HEAD, send_body is false, so headers only.
                let _ = respond_bytes(
                    writer,
                    405,
                    "text/plain; charset=utf-8",
                    status_message(405),
                    send_body,
                    true,
                );
            }
            Err(_) => {
                let _ = respond_bytes(
                    writer,
                    404,
                    "text/plain; charset=utf-8",
                    b"404 Not Found",
                    send_body,
                    true,
                );
            }
        }
        return true;
    }
    // The live-reload client as a served file,
    // token-scoped exactly like the events endpoint.
    if let Some(id_str) = path.strip_prefix(RELOAD_SCRIPT_PREFIX) {
        match id_str.parse::<u64>() {
            Ok(root_id)
                if (req.method == "GET" || req.method == "HEAD")
                    && rw_read(roots).contains_key(&root_id) =>
            {
                let js = reload_client_js(root_id);
                let _ = respond_bytes(
                    writer,
                    200,
                    "text/javascript; charset=utf-8",
                    js.as_bytes(),
                    send_body,
                    true,
                );
            }
            Ok(_) if req.method == "GET" || req.method == "HEAD" => {
                let _ = respond_bytes(
                    writer,
                    404,
                    "text/plain; charset=utf-8",
                    b"404 Not Found",
                    send_body,
                    true,
                );
            }
            Ok(_) => {
                let _ = respond_bytes(
                    writer,
                    405,
                    "text/plain; charset=utf-8",
                    status_message(405),
                    send_body,
                    true,
                );
            }
            Err(_) => {
                let _ = respond_bytes(
                    writer,
                    404,
                    "text/plain; charset=utf-8",
                    b"404 Not Found",
                    send_body,
                    true,
                );
            }
        }
        return true;
    }
    if path == "/__pico/events" || path.starts_with("/__pico/") {
        // The global endpoint is gone (M1); anything else
        // under the reserved prefix is a 404, never a lookup.
        let _ = respond_bytes(
            writer,
            404,
            "text/plain; charset=utf-8",
            b"404 Not Found",
            send_body,
            true,
        );
        return true;
    }

    if req.method != "GET" && req.method != "HEAD" {
        let _ = respond_bytes(
            writer,
            405,
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
            true,
            true,
        );
        return true;
    }
    match resolve_file(path, roots) {
        Ok((file, root_id)) => {
            let meta = std::fs::metadata(&file).ok();
            let len = meta.as_ref().map_or(0, std::fs::Metadata::len);
            // Cache validators for this file.
            let validators = meta.as_ref().map(validators_for_metadata);
            // Range applies to streamed bodies. HTML small
            // enough for injection is never range-served: a
            // partial HTML body must not ship without its
            // reload-script logic being whole-document.
            let injectable = is_html(&file) && len <= MAX_INJECT_HTML_BYTES;
            // If-Range (RFC 9110 §13.1.5): a
            // range resume applies only while the validator
            // still matches; a changed file is re-sent whole
            // rather than spliced from two versions.
            let mut range_applies = !injectable;
            if range_applies {
                if let (Some(v), Some(ir)) = (&validators, req.if_range.as_deref()) {
                    if !if_range_matches(ir, v) {
                        range_applies = false;
                    }
                }
            }
            let want_range = if range_applies {
                req.range.as_deref()
            } else {
                None
            };
            // Conditional requests for streamed bodies are
            // answered here; injectable HTML is evaluated
            // inside respond_file, over the exact injected
            // bytes (its ETag is a hash of those bytes).
            let fresh = !injectable
                && validators.as_ref().is_some_and(|v| {
                    is_fresh(
                        req.if_none_match.as_deref(),
                        req.if_modified_since.as_deref(),
                        v,
                    )
                });
            if fresh {
                match validators.as_ref() {
                    Some(v) => {
                        if respond_not_modified(writer, v, close_after).is_err() {
                            return true;
                        }
                    }
                    None => return true,
                }
            } else {
                match want_range.map(|r| parse_range(r, len)) {
                    Some(RangeOutcome::Unsatisfiable) => {
                        if respond_range_unsatisfiable(writer, len, close_after, send_body).is_err()
                        {
                            return true;
                        }
                    }
                    Some(RangeOutcome::Slice(start, end)) => {
                        // A mid-stream error
                        // (above all: the file shrank under the
                        // promised Content-Length) closes the
                        // connection — never loop keep-alive on
                        // a desynced stream.
                        if respond_file(
                            writer,
                            &file,
                            len,
                            Some((start, end)),
                            send_body,
                            close_after,
                            root_id,
                            validators.clone(),
                            req.if_none_match.as_deref(),
                            req.if_modified_since.as_deref(),
                        )
                        .is_err()
                        {
                            return true;
                        }
                    }
                    Some(RangeOutcome::Ignore) | None => {
                        if respond_file(
                            writer,
                            &file,
                            len,
                            None,
                            send_body,
                            close_after,
                            root_id,
                            validators.clone(),
                            req.if_none_match.as_deref(),
                            req.if_modified_since.as_deref(),
                        )
                        .is_err()
                        {
                            return true;
                        }
                    }
                }
            }
        }
        Err(status) => {
            // Same rule as the 416 arm
            // above — a failed write closes the connection
            // instead of looping keep-alive on a desynced
            // stream.
            if respond_bytes(
                writer,
                status,
                "text/plain; charset=utf-8",
                status_message(status),
                send_body,
                close_after,
            )
            .is_err()
            {
                return true;
            }
        }
    }
    close_after
}

fn status_message(status: u16) -> &'static [u8] {
    match status {
        400 => b"400 Bad Request",
        403 => b"403 Forbidden",
        404 => b"404 Not Found",
        405 => b"405 Method Not Allowed",
        416 => b"416 Range Not Satisfiable",
        431 => b"431 Request Header Fields Too Large",
        // The busy/locked body — plain and retryable.
        503 => BUSY_BODY,
        _ => b"404 Not Found",
    }
}

/// Hold the connection open as an SSE stream for one root until
/// the client goes away or the root is unregistered (its
/// subscribers are dropped by the hub, which disconnects this
/// handler). Sends a comment heartbeat every 15 s.
fn serve_events(writer: &mut TcpStream, hub: &Arc<ReloadHub>, root_id: u64) {
    let Some(rx) = hub.try_subscribe(root_id) else {
        let _ = respond_bytes(
            writer,
            503,
            "text/plain; charset=utf-8",
            b"Too Many Subscribers",
            true,
            true,
        );
        return;
    };
    let _ = writer.set_read_timeout(None);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Accel-Buffering: no\r\n\r\n: pico live reload\n\n";
    if writer.write_all(head.as_bytes()).is_err() {
        return;
    }
    let _ = writer.flush();
    loop {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(()) => {
                if writer.write_all(b"data: reload\n\n").is_err() {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if writer.write_all(b": ping\n\n").is_err() {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if writer.flush().is_err() {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Path resolution
// ---------------------------------------------------------------------------

/// Normalize a once-percent-decoded relative path into safe
/// segments, as a pure string operation (host-testable, runs
/// before any filesystem access). Refuses: NULs and other
/// controls, backslashes, `..` segments, `:`-bearing segments
/// (drive/ADS tricks), segments ending in `.` or space (Windows
/// silently strips those, which is how `.. ` smuggles a
/// traversal past naive checks), and Windows device names in
/// any segment.
pub fn normalize_relative_path(decoded: &str) -> Result<Vec<String>, u16> {
    if decoded.chars().any(|c: char| c.is_control()) || decoded.contains('\\') {
        return Err(400);
    }
    let mut out = Vec::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(404),
            s => {
                if s.contains(':') || s.ends_with(['.', ' ']) {
                    return Err(400);
                }
                let stem = s.split('.').next().unwrap_or(s);
                if crate::core::download::is_windows_device_name(stem) {
                    return Err(400);
                }
                out.push(s.to_string());
            }
        }
    }
    Ok(out)
}

/// Sensitive-file deny list. The intent is narrow: names
/// that carry credentials or key material, so a served page
/// — same-origin with its whole root, and opening one file
/// serves its entire parent folder — cannot `fetch()` a
/// sibling secret and POST it out. It is a deny list, not a
/// dotfile ban: ordinary web assets under dot-directories
/// (`.well-known/…`) and public keys (`id_rsa.pub` — public
/// by definition) still serve. Adapted from Vite's default
/// `server.fs.deny` as extended in current versions, plus
/// the credential stores a home-directory root would expose:
/// any `.git`/`.ssh`/`.aws`/`.gnupg`/`.kube`/`.docker` path
/// component; basenames `.env`, `.env.*`, `.envrc`, `.npmrc`,
/// `.yarnrc`, `.yarnrc.yml`, `.netrc`, `.git-credentials`,
/// `.htpasswd`, `.dockercfg`, `credentials.json` and the
/// extensionless private keys `id_rsa`/`id_ed25519`/
/// `id_ecdsa`/`id_dsa`; extensions
/// `crt/pem/key/p12/pfx/cer/der/ppk/kdbx`. Other browsers'
/// credential stores too, for a broad root (a home folder
/// serving `AppData/…/Chrome/User Data/Default/Login Data`):
/// any `User Data`/`EBWebView`/`.password-store` component,
/// basenames `Login Data` (+ `For Account` and `-journal`
/// variants), `Local State`, `logins.json`, `key4.db`,
/// `cert9.db`, `cookies.sqlite` wherever they appear, and
/// the generic names `Cookies` and `hosts.yml` only in
/// credential-store context (a browser-profile ancestor or
/// a `Network` parent; a `gh` parent for the GitHub CLI
/// token file) so a project's own `Cookies` file or
/// `hosts.yml` still serves. Name-based,
/// checked on the normalized request segments before any
/// filesystem access and again on the canonical target's
/// segments relative to the root (see `resolve_file`), so an
/// in-root alias cannot smuggle a denied name past it.
/// Matching is case-insensitive: Windows filesystems are.
/// Directory names that are credential stores wherever
/// they appear in a path: a request path containing one is
/// denied (see [`is_sensitive_path`]), and a serving ROOT
/// that is or sits inside one is refused (see
/// [`root_is_sensitive_dir`]). Deliberately only strong
/// names — generic folders like Downloads or Documents
/// are normal places to open a page from.
const STRONG_SENSITIVE_DIRS: &[&str] = &[
    ".git",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    // Pico's WebView2 profile (cookies, login data)
    // and an `.env` directory: neither is ever a web
    // asset a served page may read.
    "WebView2",
    ".env",
    // Chromium-family profile roots (`User Data` for
    // Chrome/Edge/Brave, `EBWebView` for Edge WebView2
    // apps) and the `pass` password store: whole
    // credential stores, wherever they appear. A project
    // folder literally named `User Data` is the accepted
    // cost, same as `WebView2` above.
    "User Data",
    "EBWebView",
    ".password-store",
    // GNOME keyring store (`~/.local/share/keyrings`).
    "keyrings",
];

pub fn is_sensitive_path(segments: &[String]) -> bool {
    is_sensitive_path_ctx(segments, &[])
}

/// [`is_sensitive_path`] with the serving root's own
/// components as ancestor context, for the context-bound
/// names (`Cookies`, `hosts.yml`): a root that IS the
/// profile `Network` folder or the `gh` config folder
/// serves those files under a bare basename the request
/// path alone cannot judge.
fn is_sensitive_path_ctx(segments: &[String], root_context: &[String]) -> bool {
    const DENIED_COMPONENTS: &[&str] = STRONG_SENSITIVE_DIRS;
    const DENIED_BASENAMES: &[&str] = &[
        ".npmrc",
        ".yarnrc",
        ".yarnrc.yml",
        ".netrc",
        ".git-credentials",
        ".htpasswd",
        ".envrc",
        ".dockercfg",
        "credentials.json",
        "application_default_credentials.json",
        "credentials",
        "credentials.toml",
        "kubeconfig",
        "auth.json",
        "secrets.json",
        "wp-config.php",
        ".pypirc",
        ".pgpass",
        ".my.cnf",
        // Pico's own data files: opening one local page
        // must never make the browser's history, settings,
        // session or log fetchable by that page.
        "nav.json",
        "state.json",
        "session.json",
        // The auto-update record: pending version,
        // hashes and attempt state are Pico's own
        // bookkeeping, never a served page's to read.
        "update.json",
        "pico.log",
        "orphan-registry.txt",
        // Other browsers' credential stores: Chromium
        // `Login Data`/`Local State` (the latter holds
        // the DPAPI-wrapped cookie/login key), Firefox
        // `logins.json` + `key4.db`/`cert9.db` (and the
        // legacy `key3.db`, the `logins-backup.json`
        // copy, and the `cookies.sqlite` cookie store).
        // Strong names: no web project serves these.
        "login data",
        "login data for account",
        "local state",
        // Chromium autofill/cards + browsing history,
        // Firefox history/session/form stores: profile
        // data a served page must never read.
        "web data",
        "history",
        "top sites",
        "places.sqlite",
        "sessionstore.jsonlz4",
        "formhistory.sqlite",
        "webappsstore.sqlite",
        ".credentials",
        "credentials.yml",
        "credentials.yaml",
        "secrets.yml",
        "secrets.yaml",
        "secrets.toml",
        "secret.json",
        "tokens.json",
        "token.json",
        "service-account.json",
        "service_account.json",
        ".token",
        "wallet.dat",
        "logins.json",
        "logins-backup.json",
        "key4.db",
        "key3.db",
        "cert9.db",
        "cookies.sqlite",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
    ];
    const DENIED_EXTS: &[&str] = &[
        "crt",
        "pem",
        "key",
        "p12",
        "pfx",
        "cer",
        "der",
        "ppk",
        "kdbx",
        "ovpn",
        "env",
        "tfstate",
        "jks",
        "keystore",
        "gpg",
        "keytab",
        "p8",
        "mobileprovision",
        "truststore",
        "jceks",
        "pkcs12",
        "keyring",
    ];
    for seg in segments {
        if DENIED_COMPONENTS
            .iter()
            .any(|d| seg.eq_ignore_ascii_case(d))
        {
            return true;
        }
    }
    let Some(name) = segments.last() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    // Backup/editor copies of a denied name carry the
    // same contents (`credentials.json.bak`,
    // `wp-config.php.old`, `.npmrc~`): judge the name
    // with backup suffixes stripped, repeatedly.
    fn strip_backup_suffixes(mut name: &str) -> &str {
        loop {
            let stripped = [".bak", ".old", ".orig", ".save", ".swp", ".tmp", "~"]
                .iter()
                .find_map(|suffix| name.strip_suffix(suffix));
            match stripped {
                Some(rest) if !rest.is_empty() => name = rest,
                _ => return name,
            }
        }
    }
    let judged = strip_backup_suffixes(&lower);
    if judged == ".env" || judged.starts_with(".env.") || DENIED_BASENAMES.contains(&judged) {
        return true;
    }
    // SQLite sidecars of a denied database carry the
    // same rows mid-transaction (`places.sqlite-wal`,
    // `cookies.sqlite-journal`, ...). A backup suffix
    // BEFORE the sidecar (`places.sqlite.bak-wal`) is
    // the same store again, so sidecar and backup
    // suffixes strip alternately until neither applies.
    let mut sqlite_base = judged;
    loop {
        let stripped = ["-wal", "-shm", "-journal"]
            .iter()
            .find_map(|suffix| sqlite_base.strip_suffix(suffix))
            .map(strip_backup_suffixes);
        match stripped {
            Some(rest) if !rest.is_empty() && rest != sqlite_base => sqlite_base = rest,
            _ => break,
        }
    }
    if DENIED_BASENAMES.contains(&sqlite_base) {
        return true;
    }
    // Firefox session backups hold the same open-tab /
    // session history as the denied sessionstore file.
    if root_context
        .iter()
        .chain(segments[..segments.len() - 1].iter())
        .any(|seg| seg.eq_ignore_ascii_case("sessionstore-backups"))
    {
        return true;
    }
    // Chromium journal siblings of the login store carry
    // the same rows mid-transaction.
    if matches!(
        judged,
        "login data-journal" | "login data for account-journal"
    ) {
        return true;
    }
    // Context-bound generic names. Ancestors are the
    // request's own parent segments plus the serving
    // root's components (canonical check), so a root
    // inside a profile judges the same as a broad root
    // serving down into one.
    let ancestors: Vec<&String> = root_context
        .iter()
        .chain(segments[..segments.len() - 1].iter())
        .collect();
    let parent = ancestors.last().map(|s| s.as_str());
    // Chromium cookie store (`<Profile>/Network/Cookies`):
    // denied in profile context, allowed as a project's
    // own extensionless `Cookies` file elsewhere. Its
    // SQLite sidecars (`Cookies-wal`/`-shm`/`-journal`,
    // backup suffix before the sidecar included) carry
    // the same rows and judge by the same base name;
    // `cookies.txt` is a different name and still serves.
    if sqlite_base == "cookies"
        && (parent.is_some_and(|p| p.eq_ignore_ascii_case("Network"))
            || ancestors.iter().any(|seg| {
                [
                    "AppData",
                    "User Data",
                    "EBWebView",
                    "WebView2",
                    "Mozilla",
                    "Firefox",
                ]
                .iter()
                .any(|ctx| seg.eq_ignore_ascii_case(ctx))
            }))
    {
        return true;
    }
    // GitHub CLI token file (`~/.config/gh/hosts.yml`
    // holds the OAuth token): denied under a `gh`
    // parent, allowed elsewhere.
    if judged == "hosts.yml" && parent.is_some_and(|p| p.eq_ignore_ascii_case("gh")) {
        return true;
    }
    // Pico's own data files under their working names:
    // quarantined copies (`nav.json.corrupt`), temp
    // siblings (`state.json.<pid>.tmp`) and rotated logs
    // carry the same contents as the denied originals.
    if ["nav.json.", "state.json.", "session.json.", "update.json."]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || (lower.starts_with("pico") && lower.ends_with(".log"))
    {
        return true;
    }
    // Private keys under a suffix (`id_rsa.bak`); the
    // `.pub` half is public by definition and serves.
    if ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"]
        .iter()
        .any(|key| {
            lower
                .strip_prefix(key)
                .is_some_and(|rest| rest.starts_with('.') && rest != ".pub")
        })
    {
        return true;
    }
    // Pico's download task records
    // (`downloads/<id>.json`, sequential ids) carry the
    // task's cookies, referer and signed URL. The parent
    // is judged from the ancestors (request parents plus
    // root context, like `Cookies` above), so a root that
    // IS a `downloads` folder cannot serve `<id>.json`
    // under a bare basename either.
    if parent.is_some_and(|p| p.eq_ignore_ascii_case("downloads"))
        && lower.split_once(".json").is_some_and(|(stem, rest)| {
            !stem.is_empty()
                && stem.bytes().all(|b| b.is_ascii_digit())
                && (rest.is_empty() || rest.starts_with('.'))
        })
    {
        return true;
    }
    // Extension judged on the backup-stripped name:
    // `backup.pem.bak` / `vault.kdbx~` carry the same
    // contents as the denied original.
    match judged.rsplit_once('.') {
        Some((_, ext)) => DENIED_EXTS.contains(&ext),
        None => false,
    }
}

/// The sensitive check on a canonical target: its segments
/// relative to the canonical root, so a symlink, junction or
/// 8.3 alias inside the root that resolves to a denied name
/// is refused exactly as a direct request for that name is.
/// A target that does not sit under the root at all is
/// sensitive by default (the containment check refuses it
/// either way; this never widens it).
/// Is `root` itself a sensitive directory, or inside one?
/// Judged on the root's own trailing segments and
/// ancestors: any [`STRONG_SENSITIVE_DIRS`] component
/// anywhere in the canonical root path, or Pico's
/// download-task state dir (the `Pico/downloads` pair —
/// a bare `downloads`/`Downloads` folder is a normal
/// place to serve from and is NOT sensitive on its own).
/// Without this, opening a page inside `.ssh` made `.ssh`
/// the root and its siblings served under root-relative
/// names (`config`, `known_hosts`) the deny list judges
/// innocent.
fn root_is_sensitive_dir(root: &Path) -> bool {
    let segments: Vec<String> = root
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if segments.iter().any(|seg| {
        STRONG_SENSITIVE_DIRS
            .iter()
            .any(|d| seg.eq_ignore_ascii_case(d))
    }) {
        return true;
    }
    segments.windows(2).any(|pair| {
        pair[0].eq_ignore_ascii_case("pico") && pair[1].eq_ignore_ascii_case("downloads")
    })
}

fn canonical_is_sensitive(root: &Path, canon: &Path) -> bool {
    // Defense in depth behind register_root's refusal: a
    // root inside a sensitive dir serves NOTHING, even if
    // it was registered before this check existed or by a
    // path that skipped it.
    if root_is_sensitive_dir(root) {
        return true;
    }
    match canon.strip_prefix(root) {
        Ok(rel) => {
            let segments: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            // The root's own components are ancestor
            // context for the context-bound names: a root
            // that is a profile `Network` folder or a `gh`
            // config folder must not serve `Cookies` /
            // `hosts.yml` under a bare basename.
            let root_context: Vec<String> = root
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            is_sensitive_path_ctx(&segments, &root_context)
        }
        Err(_) => true,
    }
}

/// Resolve a request path to a regular file inside a registered
/// root, plus the root token it belongs to (for reload-script
/// injection). Err(status) is 400 for undecodable/unsafe paths,
/// 404 for everything else (missing files, traversal attempts,
/// directories without index, unregistered roots). is this io
/// failure a BUSY/LOCKED condition on a path that exists,
/// rather than a missing file? Windows sharing violations (raw
/// OS 32/33) and the cross-platform kinds that mean "there, but
/// not openable right now" map to a retryable 503; NotFound
/// stays 404.
pub fn open_error_status(e: &std::io::Error, path_exists: bool) -> u16 {
    if e.kind() == std::io::ErrorKind::NotFound && !path_exists {
        return 404;
    }
    #[cfg(windows)]
    if matches!(e.raw_os_error(), Some(32 | 33)) {
        return 503;
    }
    if path_exists {
        return 503;
    }
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => 503,
        _ => 404,
    }
}

/// The plain retryable body for a busy/locked file.
pub const BUSY_BODY: &[u8] = b"503 Service Unavailable - file is busy; retry shortly";

/// File identity + link count for hardlink-alias
/// detection, where the platform exposes them.
fn file_identity_and_links(path: &Path) -> Option<((u64, u64), u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(((meta.dev(), meta.ino()), meta.nlink()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let file = std::fs::File::open(path).ok()?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is a live file handle owned by
        // `file` for the call's duration, and `info` is a
        // valid out-pointer of the documented struct.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return None;
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Some((
            (u64::from(info.dwVolumeSerialNumber), index),
            u64::from(info.nNumberOfLinks),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// A hardlink canonicalizes to its innocent name, so the
/// deny list cannot see `innocent.txt` -> `.env`. When the
/// target is multi-link, compare its identity against
/// denied-name siblings in the same directory; a match is
/// the alias. Ordinary multi-link assets (package-manager
/// stores) have no denied sibling and serve. A hardlink
/// to a secret in a DIFFERENT directory stays invisible —
/// denying every multi-link file would break legitimate
/// hardlinked asset trees, so that residual is accepted.
fn hardlink_alias_to_sensitive(canon: &Path) -> bool {
    let Some((identity, links)) = file_identity_and_links(canon) else {
        return false;
    };
    if links <= 1 {
        return false;
    }
    let Some(parent) = canon.parent() else {
        return false;
    };
    // The sibling is judged with the FULL ancestor
    // context, exactly as a direct request for it is:
    // context-bound names (`Cookies` under AppData/User
    // Data ancestors, `hosts.yml` under `gh`) are only
    // sensitive with their ancestors present, and the
    // parent folder's bare name does not carry them when
    // the store sits in the profile root itself.
    let ancestors: Vec<String> = parent
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    // No entry cap: a cap is a bypass with a filler
    // count (plant enough innocent files and the denied
    // sibling falls past it). The name check is in-memory
    // and only sensitive-named siblings pay an identity
    // open, so the scan stays cheap where it matters.
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path() == canon {
            continue;
        }
        if !is_sensitive_path_ctx(std::slice::from_ref(&name), &ancestors) {
            continue;
        }
        if let Some((sibling_identity, _)) = file_identity_and_links(&entry.path()) {
            if sibling_identity == identity {
                return true;
            }
        }
    }
    false
}

fn resolve_file(
    path: &str,
    roots: &RwLock<HashMap<u64, RootEntry>>,
) -> Result<(PathBuf, u64), u16> {
    let rest = path.strip_prefix("/r/").ok_or(404u16)?;
    let (id_str, rel_raw) = match rest.split_once('/') {
        Some((a, b)) => (a, b),
        None => (rest, ""),
    };
    let id: u64 = id_str.parse().map_err(|_| 404u16)?;
    let root = rw_read(roots)
        .get(&id)
        .map(|e| e.path.clone())
        .ok_or(404u16)?;
    let rel_decoded = percent_decode(rel_raw).ok_or(400u16)?;
    let segments = normalize_relative_path(&rel_decoded)?;
    // Sensitive files are refused as if absent,
    // before the filesystem is touched (see is_sensitive_path).
    if is_sensitive_path(&segments) {
        return Err(404);
    }
    let mut target = root.clone();
    for seg in &segments {
        target.push(seg);
    }
    let canon = target.canonicalize().map_err(|e| {
        // Canonicalize failing on a path that EXISTS
        // (locked/busy) is a retryable 503, not a 404.
        open_error_status(&e, target.exists())
    })?;
    if !canon.starts_with(&root) {
        return Err(404);
    }
    // The requested name passed the deny list; the canonical
    // target must pass it too. An in-root alias (`notes.txt`
    // → `.env`, `link` → `.git`) resolves inside the root, so
    // containment alone lets it through — the relative
    // canonical segments are what the deny list judges.
    if canonical_is_sensitive(&root, &canon) {
        return Err(404);
    }
    if canon.is_file() && hardlink_alias_to_sensitive(&canon) {
        return Err(404);
    }
    if canon.is_dir() {
        let index = canon.join("index.html");
        match index.canonicalize() {
            // The index target gets the same canonical
            // sensitive check: `index.html` aliased to a
            // denied name is refused, not served as the page.
            Ok(c)
                if c.starts_with(&root)
                    && c.is_file()
                    && !canonical_is_sensitive(&root, &c)
                    && !hardlink_alias_to_sensitive(&c) =>
            {
                Ok((c, id))
            }
            _ => Err(404),
        }
    } else if canon.is_file() {
        Ok((canon, id))
    } else {
        Err(404)
    }
}

fn security_headers() -> &'static str {
    "X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n"
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn connection_token(close_after: bool) -> &'static str {
    if close_after {
        "close"
    } else {
        "keep-alive"
    }
}

fn respond_bytes(
    stream: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
    send_body: bool,
    close_after: bool,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{}Connection: {}\r\n\r\n",
        reason_phrase(status),
        body.len(),
        security_headers(),
        connection_token(close_after)
    );
    stream.write_all(head.as_bytes())?;
    if send_body {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn respond_range_unsatisfiable(
    stream: &mut TcpStream,
    len: u64,
    close_after: bool,
    send_body: bool,
) -> std::io::Result<()> {
    let body = status_message(416);
    let head = format!(
        "HTTP/1.1 416 {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nContent-Range: bytes */{len}\r\nCache-Control: no-store\r\n{}Connection: {}\r\n\r\n",
        reason_phrase(416),
        body.len(),
        security_headers(),
        connection_token(close_after)
    );
    stream.write_all(head.as_bytes())?;
    // Headers advertise the body a GET would have
    // received; a HEAD response must not carry the bytes.
    if send_body {
        stream.write_all(body)?;
    }
    stream.flush()
}

/// A 304 response: validators only, never a
/// body. Carries the representation's ETag / Last-Modified so
/// the client's cache entry is refreshed in place.
fn respond_not_modified(
    stream: &mut TcpStream,
    validators: &FileValidators,
    close_after: bool,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 304 {}\r\nETag: {}\r\nCache-Control: no-cache\r\n",
        reason_phrase(304),
        validators.etag
    );
    if let Some(secs) = validators.last_modified_secs {
        head.push_str(&format!("Last-Modified: {}\r\n", format_http_date(secs)));
    }
    head.push_str(security_headers());
    head.push_str(&format!(
        "Connection: {}\r\n\r\n",
        connection_token(close_after)
    ));
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// A 200 response for an in-memory body with cache validators:
/// `no-cache` + ETag + Last-Modified, so the
/// next load revalidates instead of re-downloading.
fn respond_bytes_validated(
    stream: &mut TcpStream,
    ctype: &str,
    body: &[u8],
    validators: &FileValidators,
    send_body: bool,
    close_after: bool,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 200 {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nETag: {}\r\nCache-Control: no-cache\r\n",
        reason_phrase(200),
        body.len(),
        validators.etag
    );
    if let Some(secs) = validators.last_modified_secs {
        head.push_str(&format!("Last-Modified: {}\r\n", format_http_date(secs)));
    }
    head.push_str(security_headers());
    head.push_str(&format!(
        "Connection: {}\r\n\r\n",
        connection_token(close_after)
    ));
    stream.write_all(head.as_bytes())?;
    if send_body {
        stream.write_all(body)?;
    }
    stream.flush()
}

/// Read at most `cap + 1` bytes of a file: the caller learns
/// "over the cap" from the length without the whole file ever
/// landing in memory, however large it grew since any
/// metadata check.
fn read_bounded(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Serve a resolved file: injected-in-memory for small HTML,
/// streamed (with optional single-range window) for everything
/// else. `validators`/`if_*` carry conditional
/// state: streamed bodies were already evaluated by the
/// caller; the injected-HTML branch evaluates here, over the
/// exact injected bytes.
/// The resolved path was canonical when `resolve_file`
/// judged it. If it no longer canonicalizes to itself,
/// the file was swapped (symlink/junction) between
/// resolution and open — refuse rather than serve
/// whatever now sits there.
fn still_canonical(file_path: &Path) -> bool {
    file_path.canonicalize().is_ok_and(|c| c == file_path)
}

#[allow(clippy::too_many_arguments)]
fn respond_file(
    stream: &mut TcpStream,
    file_path: &Path,
    len: u64,
    range: Option<(u64, u64)>,
    send_body: bool,
    close_after: bool,
    root_id: u64,
    validators: Option<FileValidators>,
    if_none_match: Option<&str>,
    if_modified_since: Option<&str>,
) -> std::io::Result<()> {
    if range.is_none() && is_html(file_path) && len <= MAX_INJECT_HTML_BYTES {
        // Bounded read: metadata said the file fits the
        // injection cap, but the read itself enforces it
        // (`take(MAX + 1)`), so a file that grows huge
        // between the metadata check and the read is never
        // pulled into memory whole — it falls through to the
        // streamed path below, uninjected.
        match read_bounded(file_path, MAX_INJECT_HTML_BYTES) {
            Ok(bytes) if bytes.len() as u64 <= MAX_INJECT_HTML_BYTES => {
                if !still_canonical(file_path) {
                    return respond_bytes(
                        stream,
                        404,
                        "text/plain; charset=utf-8",
                        b"404 Not Found",
                        send_body,
                        close_after,
                    );
                }
                let body = inject_reload_script(&bytes, root_id);
                // The validator covers the INJECTED bytes
                // (strong ETag = their SHA-256), so a
                // same-second same-length edit can never
                // revalidate to a stale page.
                let v = FileValidators {
                    etag: strong_etag_for_bytes(&body),
                    last_modified_secs: validators.as_ref().and_then(|v| v.last_modified_secs),
                };
                if is_fresh(if_none_match, if_modified_since, &v) {
                    return respond_not_modified(stream, &v, close_after);
                }
                return respond_bytes_validated(
                    stream,
                    mime_for(file_path),
                    &body,
                    &v,
                    send_body,
                    close_after,
                );
            }
            // Grew past the injection cap after the metadata
            // check: stream it uninjected below.
            Ok(_) => {}
            Err(e) => {
                // A read failure on the resolved (existing)
                // file is busy/locked, not missing.
                let status = open_error_status(&e, file_path.exists());
                return respond_bytes(
                    stream,
                    status,
                    "text/plain; charset=utf-8",
                    if status == 503 {
                        BUSY_BODY
                    } else {
                        b"404 Not Found"
                    },
                    send_body,
                    close_after,
                );
            }
        }
    }
    // An open failure here (the file lost a canonicalize→open
    // race, an AV lock, a vanished temp) must still produce a
    // RESPONSE. A plain 404 is the honest answer: as far as
    // this request can tell, the file is not there.
    let mut file = match std::fs::File::open(file_path) {
        Ok(f) => f,
        Err(e) => {
            // The file resolved (it exists); an open failure
            // here is a lock/busy condition on Windows
            // (sharing violation) — answer a plain retryable
            // 503, not "404 Not Found". A file that truly
            // vanished in the race stays 404.
            let status = open_error_status(&e, file_path.exists());
            return respond_bytes(
                stream,
                status,
                "text/plain; charset=utf-8",
                if status == 503 {
                    BUSY_BODY
                } else {
                    b"404 Not Found"
                },
                send_body,
                close_after,
            );
        }
    };
    // The length that governs the head is
    // the OPENED handle's, not the caller's pre-open metadata
    // — a file that shrinks between the two (the live-edit
    // workload exactly) otherwise gets a head promising bytes
    // that never arrive, and the keep-alive loop then serves
    // the NEXT response into the gap (protocol desync). The
    // range clamps to the real length; a range that starts
    // past the shrunken end degrades to a full 200 of what
    // exists now. Both are honest answers; a short body on a
    // reusable connection is not (see the read loop).
    if !still_canonical(file_path) {
        return respond_bytes(
            stream,
            404,
            "text/plain; charset=utf-8",
            b"404 Not Found",
            send_body,
            close_after,
        );
    }
    let handle_meta = file.metadata().ok();
    let len = handle_meta.as_ref().map_or(len, std::fs::Metadata::len);
    // Validators from the OPENED handle, like the length
    // above: they describe the bytes actually
    // being streamed, not a pre-open snapshot.
    let validators = handle_meta
        .as_ref()
        .map(validators_for_metadata)
        .or(validators);
    let (start, end, status) = match range {
        Some((s, e)) if s < len => (s, e.min(len - 1), 206u16),
        Some(_) if len > 0 => (0, len - 1, 200u16),
        Some(_) => (0, 0, 200u16),
        None => (0, len.saturating_sub(1), 200u16),
    };
    let body_len = if len == 0 { 0 } else { end - start + 1 };
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {}\r\nContent-Length: {body_len}\r\nAccept-Ranges: bytes\r\nCache-Control: no-cache\r\n{}Connection: {}\r\n",
        reason_phrase(status),
        mime_for(file_path),
        security_headers(),
        connection_token(close_after)
    );
    if let Some(v) = &validators {
        head.push_str(&format!("ETag: {}\r\n", v.etag));
        if let Some(secs) = v.last_modified_secs {
            head.push_str(&format!("Last-Modified: {}\r\n", format_http_date(secs)));
        }
    }
    if status == 206 {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{len}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if send_body && body_len > 0 {
        file.seek(SeekFrom::Start(start))?;
        let mut remaining = body_len;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                // EOF before the promised
                // length (the file shrank mid-stream). The
                // head already promised body_len bytes, so the
                // only honest move left is to CLOSE: returning
                // an error makes the caller drop the
                // connection instead of looping keep-alive
                // into a desynced stream.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "file shrank mid-stream",
                ));
            }
            stream.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
    }
    stream.flush()
}

// ---------------------------------------------------------------------------
// Watcher relevance + batching
// ---------------------------------------------------------------------------

/// Quiet period for watcher batching: a batch
/// closes only after this long with no new event — a sliding
/// window, not the fixed 120 ms delay it replaces, so a write
/// still in progress keeps the batch open and the reload
/// never fires mid-write. Sized for reload latency, not for
/// upload safety (chokidar's `awaitWriteFinish` default is
/// 2000 ms; Pico's hard cap below bounds the worst case).
pub const WATCH_QUIET_PERIOD: Duration = Duration::from_millis(200);
/// Hard cap on one watcher batch: a continuous event stream
/// (a bundler writing non-stop) still reloads within ~1 s.
pub const WATCH_BATCH_CAP: Duration = Duration::from_secs(1);

/// Should a change under this relative path trigger a reload?
/// Directories that never affect the rendered page are ignored
/// (dependency trees and VCS internals are the watcher-flood
/// sources), and so are editor save artifacts (the
/// set chokidar filters by default: Vim swap files,
/// `~` backups, Sublime temp files, generic `.tmp` files and
/// `#…#` autosaves), which otherwise each cost a full reload.
pub fn is_relevant_change(rel: &Path) -> bool {
    const IGNORED: &[&str] = &["node_modules", ".git"];
    for c in rel.components() {
        let name = c.as_os_str().to_string_lossy();
        if IGNORED.iter().any(|i| *i == name) {
            return false;
        }
    }
    if let Some(name) = rel.file_name() {
        if is_editor_temp_name(&name.to_string_lossy()) {
            return false;
        }
    }
    true
}

fn is_editor_temp_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".swp")
        || lower.ends_with(".swx")
        || lower.ends_with('~')
        || lower.ends_with(".tmp")
        || lower.contains(".subl")
        || (name.len() > 2 && name.starts_with('#') && name.ends_with('#'))
}

/// Collect one watcher batch starting from `first`: keep
/// receiving until the channel has been quiet for
/// [`WATCH_QUIET_PERIOD`], with the whole batch capped at
/// [`WATCH_BATCH_CAP`] from the first event.
/// A disconnected channel closes the batch immediately.
pub fn collect_watch_batch(
    rx: &std::sync::mpsc::Receiver<(u64, Vec<PathBuf>)>,
    first: (u64, Vec<PathBuf>),
) -> Vec<(u64, Vec<PathBuf>)> {
    let mut batch = vec![first];
    let started = Instant::now();
    loop {
        let elapsed = started.elapsed();
        if elapsed >= WATCH_BATCH_CAP {
            break;
        }
        let wait = WATCH_QUIET_PERIOD.min(WATCH_BATCH_CAP - elapsed);
        match rx.recv_timeout(wait) {
            Ok(m) => batch.push(m),
            Err(_) => break,
        }
    }
    batch
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(s: &str) -> Vec<String> {
        s.split('/').map(str::to_string).collect()
    }

    #[test]
    fn sensitive_backup_sidecar_and_session_backup_forms_denied() {
        for denied in [
            "backup.pem.bak",
            "vault.kdbx~",
            "prod.env.old",
            "Network/Cookies.bak",
            "gh/hosts.yml.bak",
            "Firefox/Profiles/x/places.sqlite-wal",
            "Firefox/Profiles/x/cookies.sqlite-journal",
            // Backup suffix before the sidecar is the
            // same store (`places.sqlite.bak-wal`).
            "Firefox/Profiles/x/places.sqlite.bak-wal",
            "Firefox/Profiles/x/places.sqlite.old-shm",
            "Firefox/Profiles/x/cookies.sqlite.bak-journal",
            // Chromium cookie-store sidecars in context.
            "Default/Network/Cookies-wal",
            "Default/Network/Cookies-shm",
            "Default/Network/Cookies-journal",
            "Default/Network/Cookies.bak-wal",
            "Firefox/Profiles/x/sessionstore-backups/recovery.jsonlz4",
            "Firefox/Profiles/x/sessionstore-backups/previous.jsonlz4",
        ] {
            assert!(is_sensitive_path(&segs(denied)), "denied: {denied}");
        }
        assert!(!is_sensitive_path(&segs("site/notes.txt.bak")));
        assert!(!is_sensitive_path(&segs("site/cookies.txt")));
        assert!(!is_sensitive_path(&segs("site/notes.txt")));
        assert!(!is_sensitive_path(&segs("site/notes.bak-wal")));
        // Context-bound: the same sidecar name outside a
        // profile/Network context, and a plain text file
        // inside one, still serve.
        assert!(!is_sensitive_path(&segs("site/Cookies-wal")));
        assert!(!is_sensitive_path(&segs("Default/Network/cookies.txt")));
    }

    #[test]
    fn sensitive_deny_list_covers_credential_stores() {
        for denied in [
            ".ssh/id_rsa",
            ".ssh/config",
            "home/.aws/credentials",
            ".gnupg/secring.gpg",
            ".kube/config",
            ".docker/config.json",
            ".netrc",
            "sub/.git-credentials",
            ".htpasswd",
            ".envrc",
            ".dockercfg",
            ".yarnrc",
            "credentials.json",
            "sub/Credentials.JSON",
            "id_rsa",
            "id_ed25519",
            "id_ecdsa",
            "id_dsa",
            "keys/backup.ppk",
            "vault.kdbx",
            ".SSH/anything",
            "nav.json",
            "sub/state.json",
            "session.json",
            "pico.log",
            "prod.env",
            "secrets.env",
            ".pypirc",
            ".azure/credentials",
            "client.ovpn",
            "wp-config.php",
            "secrets.json",
            "nav.json.corrupt",
            "sub/state.json.1234.tmp",
            "session.json.corrupt",
            "update.json",
            "sub/UPDATE.JSON",
            "update.json.1234.tmp",
            "update.json.corrupt",
            "pico-old.log",
            "AppData/Local/Pico/WebView2/Default/Network/Cookies",
            "AppData/Local/Pico/downloads/1.json",
            "downloads/42.json.tmp",
            "orphan-registry.txt",
            ".cargo/credentials.toml",
            "kubeconfig",
            "auth.json",
            "infra.tfstate",
            "release.jks",
            "id_rsa.bak",
            ".env/prod",
        ] {
            assert!(is_sensitive_path(&segs(denied)), "denied: {denied}");
        }
    }

    #[test]
    fn sensitive_deny_list_keeps_normal_web_assets() {
        for allowed in [
            ".well-known/security.txt",
            ".well-known/assetlinks.json",
            "favicon.ico",
            "index.html",
            "id_rsa.pub",
            "id_ed25519.pub",
            "credentials.json.txt",
            "mycredentials.json",
            "docker-compose.yml",
            "ssh-guide.html",
            "aws-notes.md",
            "env.js",
            "keynote.html",
            "downloads/report.json",
            "downloads/2024-summary.html",
            "picnic.log.html",
            "myupdate.json",
            "updates.json",
        ] {
            assert!(!is_sensitive_path(&segs(allowed)), "allowed: {allowed}");
        }
        assert!(is_sensitive_path(&segs(".env.example")));
    }

    #[test]
    fn host_header_trailing_dot_matches_served_url_classification() {
        // One trailing dot: accepted by both, so a served URL
        // is never refused by the Host wall.
        assert!(validate_host_header("localhost.:8080", 8080));
        assert!(validate_host_header("127.0.0.1.:8080", 8080));
        assert!(validate_host_header("localhost.", 8080));
        assert!(is_served_url("http://localhost.:8080/r/1/page.html", 8080));
        // Two trailing dots: refused by both.
        assert!(!validate_host_header("localhost..:8080", 8080));
        assert!(!is_served_url(
            "http://localhost..:8080/r/1/page.html",
            8080
        ));
        // The dot does not weaken the port or name checks.
        assert!(!validate_host_header("localhost.:9999", 8080));
        assert!(!validate_host_header("evil.example.:8080", 8080));
        assert!(validate_host_header("localhost:8080", 8080));
    }

    #[test]
    fn served_url_backslash_authority_is_remote() {
        assert!(!is_served_url(
            r"http://evil.example\@127.0.0.1:8080/r/1/x",
            8080
        ));
        assert!(is_served_url("http://127.0.0.1:8080/r/1/x", 8080));
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pico-server-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp root");
        dir.canonicalize().expect("canonical temp root")
    }

    fn roots_with(root: &Path) -> RwLock<HashMap<u64, RootEntry>> {
        let mut map = HashMap::new();
        map.insert(
            7u64,
            RootEntry {
                path: root.to_path_buf(),
                refs: 1,
            },
        );
        RwLock::new(map)
    }

    /// Create a file symlink; `false` when the OS or the
    /// account refuses (unprivileged Windows), so the caller
    /// can skip rather than fail.
    fn symlink_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    #[test]
    fn canonical_alias_to_sensitive_file_is_denied() {
        let root = temp_root("alias");
        std::fs::write(root.join(".env"), "SECRET").expect("write .env");
        std::fs::write(root.join("notes.txt"), "fine").expect("write notes");
        if !symlink_file(&root.join(".env"), &root.join("innocent.txt")) {
            let _ = std::fs::remove_dir_all(&root);
            return; // symlinks unavailable on this host/account
        }
        let roots = roots_with(&root);
        // The alias name is innocent; the canonical target is
        // `.env` inside the same root, so containment passes
        // and only the canonical sensitive check refuses it.
        assert_eq!(resolve_file("/r/7/innocent.txt", &roots), Err(404));
        // Direct request and normal files behave as before.
        assert_eq!(resolve_file("/r/7/.env", &roots), Err(404));
        let (file, id) = resolve_file("/r/7/notes.txt", &roots).expect("normal file serves");
        assert_eq!(id, 7);
        assert_eq!(std::fs::read_to_string(&file).expect("read notes"), "fine");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_index_alias_to_sensitive_file_is_denied() {
        let root = temp_root("index-alias");
        std::fs::write(root.join(".env"), "SECRET").expect("write .env");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        if !symlink_file(&root.join(".env"), &sub.join("index.html")) {
            let _ = std::fs::remove_dir_all(&root);
            return; // symlinks unavailable on this host/account
        }
        // A normal directory index still serves.
        let ok = root.join("ok");
        std::fs::create_dir_all(&ok).expect("mkdir ok");
        std::fs::write(ok.join("index.html"), "<p>hi</p>").expect("write index");
        let roots = roots_with(&root);
        assert_eq!(resolve_file("/r/7/sub", &roots), Err(404));
        assert_eq!(resolve_file("/r/7/sub/", &roots), Err(404));
        assert!(resolve_file("/r/7/ok", &roots).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sensitive_root_serves_nothing_and_registration_refuses_it() {
        // Opening a page INSIDE a credential store must not
        // make that store the root: siblings would serve
        // under root-relative names (`config`) the deny
        // list alone judges innocent.
        let base = temp_root("sensitive-root");
        for sensitive in [
            ".ssh",
            ".git",
            ".kube",
            "WebView2",
            "EBWebView",
            ".password-store",
            "User Data",
        ] {
            let dir = base.join(sensitive);
            std::fs::create_dir_all(&dir).expect("mkdir sensitive");
            std::fs::write(dir.join("index.html"), "<p>x</p>").expect("write index");
            std::fs::write(dir.join("config"), "SECRET").expect("write sibling");
            let canon = dir.canonicalize().expect("canonical sensitive");
            let roots = roots_with(&canon);
            assert_eq!(
                resolve_file("/r/7/config", &roots),
                Err(404),
                "{sensitive} root must serve no sibling"
            );
            assert_eq!(
                resolve_file("/r/7/index.html", &roots),
                Err(404),
                "{sensitive} root must serve nothing at all"
            );
            assert_eq!(resolve_file("/r/7/", &roots), Err(404));
            assert!(root_is_sensitive_dir(&canon), "{sensitive} is sensitive");
        }
        // A root UNDER a sensitive dir is refused too, as
        // is Pico's download-task state dir.
        let under_git = base.join(".git").join("hooks");
        std::fs::create_dir_all(&under_git).expect("mkdir under .git");
        assert!(root_is_sensitive_dir(
            &under_git.canonicalize().expect("canonical hooks")
        ));
        let dl_state = base.join("Pico").join("downloads");
        std::fs::create_dir_all(&dl_state).expect("mkdir dl state");
        std::fs::write(dl_state.join("1.json"), "{}").expect("write task");
        let dl_canon = dl_state.canonicalize().expect("canonical dl state");
        assert!(root_is_sensitive_dir(&dl_canon));
        assert_eq!(
            resolve_file("/r/7/1.json", &roots_with(&dl_canon)),
            Err(404)
        );
        // Registration refuses sensitive roots outright…
        let server = FileServer::start().expect("server starts");
        assert!(server.register_root(&base.join(".ssh")).is_err());
        assert!(server.register_root(&under_git).is_err());
        assert!(server.register_root(&dl_state).is_err());
        // …while a normal project — including one under a
        // generic Downloads folder — registers and serves.
        let project = base.join("Downloads").join("my-site");
        std::fs::create_dir_all(&project).expect("mkdir project");
        std::fs::write(project.join("index.html"), "<p>hi</p>").expect("write page");
        let project_canon = project.canonicalize().expect("canonical project");
        assert!(!root_is_sensitive_dir(&project_canon));
        let token = server
            .register_root(&project)
            .expect("normal root registers");
        assert!(server.root_refs(token).is_some());
        let roots = roots_with(&project_canon);
        assert!(resolve_file("/r/7/index.html", &roots).is_ok());
        assert!(resolve_file("/r/7/", &roots).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn other_browsers_credential_stores_denied_legit_kept() {
        for denied in [
            // Chromium profile under a broad (home) root.
            "AppData/Local/Google/Chrome/User Data/Default/Login Data",
            "AppData/Local/Google/Chrome/User Data/Default/Login Data For Account",
            "AppData/Local/Google/Chrome/User Data/Default/Login Data-journal",
            "AppData/Local/Google/Chrome/User Data/Local State",
            "AppData/Local/Microsoft/Edge/User Data/Default/Network/Cookies",
            "AppData/Local/BraveSoftware/Brave-Browser/User Data/Profile 1/Network/Cookies-journal",
            // Copied profile, no AppData/User Data ancestors:
            // strong basenames and the Network parent judge.
            "backup/Default/Login Data",
            "backup/Local State",
            "backup/Default/Network/Cookies",
            // Edge WebView2 app profile.
            "AppData/Local/SomeApp/EBWebView/Default/Login Data",
            "EBWebView/Default/Network/Cookies",
            // Firefox profile.
            "AppData/Roaming/Mozilla/Firefox/Profiles/abc.default/logins.json",
            "AppData/Roaming/Mozilla/Firefox/Profiles/abc.default/key4.db",
            "profiles/abc.default/cert9.db",
            "profiles/abc.default/cookies.sqlite",
            "profiles/abc.default/logins-backup.json",
            // pass store and GitHub CLI token file.
            ".password-store/email/example.com.gpg",
            "home/.config/gh/hosts.yml",
            "gh/hosts.yml",
            // Case-insensitive, as Windows is.
            "appdata/local/google/chrome/user data/default/login data",
            "GH/HOSTS.YML",
        ] {
            assert!(is_sensitive_path(&segs(denied)), "denied: {denied}");
        }
        for allowed in [
            // A project's own generic-named files still serve.
            "site/Cookies",
            "site/cookies.txt",
            "site/cookies.json",
            "docs/hosts.yml",
            "site/hosts.yml",
            "login-data.html",
            "local-state.js",
            "key4-notes.md",
            "my-logins.json",
            "user-data-guide.html",
            "password-store.html",
        ] {
            assert!(!is_sensitive_path(&segs(allowed)), "allowed: {allowed}");
        }
    }

    #[test]
    fn broad_root_profile_denied_legit_file_served() {
        // Broad root (home-like): the browser profile inside
        // it must not serve, a normal page must.
        let root = temp_root("broad-root");
        let profile = root
            .join("AppData")
            .join("Local")
            .join("Google")
            .join("Chrome")
            .join("User Data")
            .join("Default");
        std::fs::create_dir_all(profile.join("Network")).expect("mkdir profile");
        std::fs::write(profile.join("Login Data"), "SECRET").expect("write login data");
        std::fs::write(profile.join("Network").join("Cookies"), "SECRET").expect("write cookies");
        let site = root.join("site");
        std::fs::create_dir_all(&site).expect("mkdir site");
        std::fs::write(site.join("index.html"), "<p>hi</p>").expect("write index");
        std::fs::write(site.join("Cookies"), "project file").expect("write legit cookies");
        let roots = roots_with(&root);
        assert_eq!(
            resolve_file(
                "/r/7/AppData/Local/Google/Chrome/User%20Data/Default/Login%20Data",
                &roots
            ),
            Err(404)
        );
        assert_eq!(
            resolve_file(
                "/r/7/AppData/Local/Google/Chrome/User%20Data/Default/Network/Cookies",
                &roots
            ),
            Err(404)
        );
        assert!(resolve_file("/r/7/site/index.html", &roots).is_ok());
        assert!(
            resolve_file("/r/7/site/Cookies", &roots).is_ok(),
            "a project's own Cookies file still serves"
        );
        // Root IS the profile Network folder / gh folder:
        // bare basenames judged by root context.
        let network = profile
            .join("Network")
            .canonicalize()
            .expect("canon network");
        assert_eq!(
            resolve_file("/r/7/Cookies", &roots_with(&network)),
            Err(404)
        );
        // Copied profile: no User Data ancestor, so only the
        // root-context (parent = Network) rule can refuse.
        let copied = root.join("backup").join("Network");
        std::fs::create_dir_all(&copied).expect("mkdir copied network");
        std::fs::write(copied.join("Cookies"), "SECRET").expect("write copied cookies");
        std::fs::write(copied.join("notes.txt"), "fine").expect("write notes");
        let copied_canon = copied.canonicalize().expect("canon copied");
        assert!(!root_is_sensitive_dir(&copied_canon));
        assert_eq!(
            resolve_file("/r/7/Cookies", &roots_with(&copied_canon)),
            Err(404)
        );
        assert!(resolve_file("/r/7/notes.txt", &roots_with(&copied_canon)).is_ok());
        let gh = root.join(".config").join("gh");
        std::fs::create_dir_all(&gh).expect("mkdir gh");
        std::fs::write(gh.join("hosts.yml"), "oauth_token: SECRET").expect("write hosts");
        std::fs::write(gh.join("config.yml"), "git_protocol: https").expect("write config");
        let gh_canon = gh.canonicalize().expect("canon gh");
        assert_eq!(
            resolve_file("/r/7/hosts.yml", &roots_with(&gh_canon)),
            Err(404)
        );
        assert!(resolve_file("/r/7/config.yml", &roots_with(&gh_canon)).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hardlink_alias_to_sensitive_sibling_is_denied() {
        // A hardlink canonicalizes to its innocent name:
        // only file identity against a denied sibling in
        // the same directory can see it. A multi-link
        // ordinary asset (package-manager store shape)
        // must still serve.
        let root = temp_root("hardlink");
        std::fs::write(root.join(".env"), "SECRET").expect("write .env");
        if std::fs::hard_link(root.join(".env"), root.join("innocent.txt")).is_err() {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        std::fs::write(root.join("asset.js"), "code").expect("write asset");
        std::fs::hard_link(root.join("asset.js"), root.join("asset-copy.js"))
            .expect("hardlink asset");
        let roots = roots_with(&root);
        assert_eq!(resolve_file("/r/7/innocent.txt", &roots), Err(404));
        assert!(resolve_file("/r/7/asset.js", &roots).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hardlink_alias_judges_context_bound_siblings() {
        // `Cookies` is denied only in profile context
        // (AppData/User Data ancestors). A hardlink alias
        // beside it must be judged with those ancestors,
        // exactly as a direct request for `Cookies` is —
        // the parent folder name alone does not carry the
        // context when the store sits in the profile root.
        let root = temp_root("hardlink-ctx");
        let profile = root.join("AppData").join("User Data").join("Default");
        std::fs::create_dir_all(&profile).expect("mkdir profile");
        std::fs::write(profile.join("Cookies"), "SECRET").expect("write Cookies");
        if std::fs::hard_link(profile.join("Cookies"), profile.join("innocent.txt")).is_err() {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let roots = roots_with(&root);
        assert_eq!(
            resolve_file("/r/7/AppData/User%20Data/Default/Cookies", &roots),
            Err(404),
            "direct Cookies request is denied in profile context"
        );
        assert_eq!(
            resolve_file("/r/7/AppData/User%20Data/Default/innocent.txt", &roots),
            Err(404),
            "hardlink alias to Cookies is denied with the same context"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hardlink_alias_scan_has_no_entry_cap() {
        // The sibling scan must not stop at an entry cap:
        // a denied sibling past the cap would let the
        // alias serve. Fill the directory past the old
        // 8192 cap, then plant the alias pair.
        let root = temp_root("hardlink-cap");
        for i in 0..8300 {
            std::fs::write(root.join(format!("filler-{i}.txt")), "x").expect("filler");
        }
        std::fs::write(root.join(".env"), "SECRET").expect("write .env");
        if std::fs::hard_link(root.join(".env"), root.join("innocent.txt")).is_err() {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let roots = roots_with(&root);
        assert_eq!(resolve_file("/r/7/innocent.txt", &roots), Err(404));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn credential_backups_and_more_stores_denied() {
        fn segs(path: &str) -> Vec<String> {
            path.split('/').map(str::to_string).collect()
        }
        for denied in [
            "site/credentials.json.bak",
            "site/secrets.json.old",
            "site/wp-config.php.bak",
            "site/.npmrc.bak",
            "site/kubeconfig.orig",
            "profile/Web Data",
            "profile/History",
            "abc.default/places.sqlite",
            "abc.default/sessionstore.jsonlz4",
            "abc.default/formhistory.sqlite",
            "site/service-account.json",
            "site/credentials.yml",
            "site/secrets.toml",
            "site/token.json",
            "keys/auth.p8",
            "keys/login.keyring",
            "keys/backup.gpg",
            "home/.local/share/keyrings/login.keyring",
        ] {
            assert!(is_sensitive_path(&segs(denied)), "denied: {denied}");
        }
        for allowed in [
            "site/credentials.json.txt",
            "site/history.html",
            "site/token-guide.md",
            "site/backup-notes.txt",
        ] {
            assert!(!is_sensitive_path(&segs(allowed)), "allowed: {allowed}");
        }
    }

    #[test]
    fn bounded_read_never_exceeds_cap_plus_one() {
        let root = temp_root("bounded");
        let big = root.join("big.html");
        std::fs::write(&big, vec![b'x'; 100_000]).expect("write big");
        let bytes = read_bounded(&big, 1024).expect("bounded read");
        assert_eq!(bytes.len(), 1025, "cap + 1, never the whole file");
        let small = root.join("small.html");
        std::fs::write(&small, b"<p>hi</p>").expect("write small");
        assert_eq!(
            read_bounded(&small, 1024).expect("small read"),
            b"<p>hi</p>"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
