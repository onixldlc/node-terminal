//! node-terminal: serves real PTYs over WebSocket to any number of frontends.
//!
//! Every terminal tab in a frontend opens its own WebSocket and gets its own
//! login shell on this machine. `ssh`, `top`, editors, everything runs here;
//! the browser only renders the bytes we send it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use proto::{ClientMsg, NodeMsg, DEFAULT_PORT, MAX_MESSAGE, PROTOCOL_VERSION, WS_PATH};


const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(25);
/// How often a shell's history file is checked for new commands.
const HISTORY_CHECK_EVERY: Duration = Duration::from_millis(400);

struct Config {
    listen: SocketAddr,
    token: Option<String>,
    token_file: PathBuf,
    name: Option<String>,
    shell: Option<String>,
    tls: Tls,
    /// Extra names for the self-signed certificate.
    tls_names: Vec<String>,
    config_dir: PathBuf,
    allowed_origins: Vec<String>,
}

enum Tls {
    /// A self-signed certificate made on first start (the default).
    Auto,
    Files { cert: PathBuf, key: PathBuf },
    Off,
}

struct AppState {
    token: String,
    node: String,
    hostname: String,
    user: String,
    shell: Option<String>,
    allowed_origins: Vec<String>,
    clients: AtomicUsize,
    sessions: AtomicUsize,
    next_session: AtomicU64,
    /// Running sessions, so upload connections can find theirs.
    live: Mutex<HashMap<u64, Arc<Live>>>,
}

/// Increments a counter for as long as it is alive.
struct Gauge<'a>(&'a AtomicUsize);

impl<'a> Gauge<'a> {
    fn hold(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Gauge(counter)
    }
}

impl Drop for Gauge<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

macro_rules! log {
    ($($arg:tt)*) => {{
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let (h, m, s) = ((now / 3600) % 24, (now / 60) % 60, now % 60);
        eprintln!("[{h:02}:{m:02}:{s:02}Z] {}", format!($($arg)*));
    }};
}

/// The release version, from the VERSION file at the top of the repository
/// (changing it is what starts a release, see .github/workflows/build.yml).
pub fn version() -> &'static str {
    include_str!("../../../VERSION").trim()
}

mod history;
mod live;
mod session;
mod upload;
mod zmodem;

use live::Live;
use history::ShellHistory;
use session::{Program, Session};

const USAGE: &str = "\
node-terminal: serve terminal sessions on this machine to web-terminal frontends

USAGE:
    node-terminal [OPTIONS]

OPTIONS:
    -l, --listen <ADDR>        Address to listen on [default: 127.0.0.1:7022]
                               Use 0.0.0.0:7022 to accept frontends from the network.
    -t, --token <TOKEN>        Access token (or set NODE_TERMINAL_TOKEN). If neither is given
                               the token is read from --token-file, and generated there
                               on first start.
        --token-file <PATH>    [default: ~/.config/node-terminal/node-token]
    -n, --name <NAME>          Name shown in the frontend [default: hostname]
        --shell <PATH>         Program to run instead of your login shell
        --tls-cert <PEM>       Use this certificate chain ...
        --tls-key <PEM>        ... and this private key, instead of the self-signed
                               certificate made on first start
        --tls-name <NAME>      Also put this host name or IP in the self-signed
                               certificate (repeatable; hostname and IPs are automatic)
        --no-tls               Serve plain ws:// (everything, the token included,
                               crosses the network unencrypted)
        --allow-origin <URL>   Only accept browsers whose page origin is URL
                               (repeatable, e.g. http://localhost:8080)
    -h, --help                 Show this help
    -V, --version              Show version
";

fn parse_args() -> Result<Config, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into());
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    adopt_old_config(&config_dir.join("web-ssh"), &config_dir.join("node-terminal"));
    let mut cfg = Config {
        listen: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)),
        token: std::env::var("NODE_TERMINAL_TOKEN").ok().filter(|t| !t.is_empty()),
        token_file: config_dir.join("node-terminal").join("node-token"),
        name: None,
        shell: None,
        tls: Tls::Auto,
        tls_names: Vec::new(),
        config_dir: config_dir.join("node-terminal"),
        allowed_origins: Vec::new(),
    };
    let (mut tls_cert, mut tls_key, mut no_tls) = (None, None, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match flag.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("node-terminal {}", version());
                std::process::exit(0);
            }
            "-l" | "--listen" => {
                let v = value(&flag)?;
                cfg.listen = v
                    .parse()
                    .or_else(|_| format!("0.0.0.0:{v}").parse())
                    .map_err(|_| format!("bad listen address {v:?} (want e.g. 0.0.0.0:7022)"))?;
            }
            "-t" | "--token" => cfg.token = Some(value(&flag)?),
            "--token-file" => cfg.token_file = PathBuf::from(value(&flag)?),
            "-n" | "--name" => cfg.name = Some(value(&flag)?),
            "--shell" => cfg.shell = Some(value(&flag)?),
            "--tls-cert" => tls_cert = Some(PathBuf::from(value(&flag)?)),
            "--tls-key" => tls_key = Some(PathBuf::from(value(&flag)?)),
            "--tls-name" => cfg.tls_names.push(value(&flag)?),
            "--no-tls" => no_tls = true,
            "--allow-origin" => cfg
                .allowed_origins
                .push(value(&flag)?.trim_end_matches('/').to_string()),
            other => return Err(format!("unknown option {other:?}\n\n{USAGE}")),
        }
    }
    cfg.tls = match (tls_cert, tls_key, no_tls) {
        (Some(_), _, true) | (_, Some(_), true) => return Err("--no-tls and --tls-cert/--tls-key contradict each other".into()),
        (Some(cert), Some(key), false) => Tls::Files { cert, key },
        (None, None, false) => Tls::Auto,
        (None, None, true) => Tls::Off,
        _ => return Err("--tls-cert and --tls-key must be given together".into()),
    };
    Ok(cfg)
}

fn random_token() -> std::io::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// This used to be called web-ssh-node and kept its token and certificate
/// in ~/.config/web-ssh. Copy them over once so the token stays the same.
fn adopt_old_config(old: &Path, new: &Path) {
    if new.exists() || !old.join("node-token").is_file() {
        return;
    }
    let copied = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(new)?;
        #[cfg(unix)]
        std::fs::set_permissions(new, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        for name in ["node-token", "node-cert.pem", "node-key.pem", "node-cert.names"] {
            if old.join(name).is_file() {
                std::fs::copy(old.join(name), new.join(name))?;
            }
        }
        Ok(())
    })();
    match copied {
        Ok(()) => eprintln!("copied the token and certificate from {} to {}", old.display(), new.display()),
        Err(e) => eprintln!("warning: could not copy {} to {}: {e}", old.display(), new.display()),
    }
}

/// Returns the token and whether it was freshly generated.
fn load_or_create_token(path: &Path) -> std::io::Result<(String, bool)> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            return Ok((existing.to_string(), false));
        }
    }
    let token = random_token()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    std::io::Write::write_all(&mut opts.open(path)?, format!("{token}\n").as_bytes())?;
    Ok((token, true))
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates
    // on success (we also reserve the last byte).
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
    if rc != 0 {
        return "localhost".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn username() -> String {
    // SAFETY: getpwuid returns a pointer into static storage or NULL.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "?".into())
}

/// Length-checked comparison that doesn't stop at the first differing byte.
fn token_matches(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[tokio::main]
async fn main() {
    let cfg = match parse_args() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let token = match cfg.token.clone() {
        Some(t) => t,
        None => match load_or_create_token(&cfg.token_file) {
            Ok((t, created)) => {
                if created {
                    log!("generated a new access token in {}", cfg.token_file.display());
                    log!("token: {t}");
                } else {
                    log!(
                        "using the token in {} (print it with: cat {})",
                        cfg.token_file.display(),
                        cfg.token_file.display()
                    );
                }
                t
            }
            Err(e) => {
                eprintln!("error: cannot read or create {}: {e}", cfg.token_file.display());
                std::process::exit(1);
            }
        },
    };
    if token.len() < 12 {
        log!("warning: the access token is short; anyone who guesses it gets a shell");
    }

    let host = hostname();
    let state = Arc::new(AppState {
        token,
        node: cfg.name.clone().unwrap_or_else(|| host.clone()),
        hostname: host,
        user: username(),
        shell: cfg.shell.clone(),
        allowed_origins: cfg.allowed_origins.clone(),
        clients: AtomicUsize::new(0),
        sessions: AtomicUsize::new(0),
        next_session: AtomicU64::new(1),
        live: Mutex::default(),
    });

    // The certificate first: the welcome page shows its fingerprint.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (tls, fingerprint) = match &cfg.tls {
        Tls::Off => (None, None),
        Tls::Files { cert, key } => {
            let fp = std::fs::read_to_string(cert).ok().and_then(|p| tls::fingerprint_pem(&p).ok());
            match axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key).await {
                Ok(c) => (Some(c), fp),
                Err(e) => {
                    eprintln!("error: loading TLS certificate/key: {e}");
                    std::process::exit(1);
                }
            }
        }
        Tls::Auto => {
            let id = match tls::self_signed(&cfg.config_dir, "node", &cfg.tls_names) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("error: making a TLS certificate: {e}");
                    std::process::exit(1);
                }
            };
            log!(
                "TLS: {} self-signed certificate {} for {}",
                if id.created { "made a" } else { "using the" },
                id.cert_path.display(),
                id.names.join(", ")
            );
            if !id.uncovered.is_empty() {
                log!(
                    "TLS: the certificate doesn't cover {} (browsers using those addresses warn about the name); \
                     add --tls-name for an address people use, or delete {} to make a new certificate",
                    id.uncovered.join(", "),
                    id.cert_path.display()
                );
            }
            match axum_server::tls_rustls::RustlsConfig::from_pem(id.cert_pem.into_bytes(), id.key_pem.into_bytes()).await {
                Ok(c) => (Some(c), Some(id.fingerprint)),
                Err(e) => {
                    eprintln!("error: loading the TLS certificate: {e}");
                    std::process::exit(1);
                }
            }
        }
    };

    let welcome = welcome_page(&state.node, fingerprint.as_deref());
    let app = Router::new()
        .route(WS_PATH, get(ws_upgrade))
        .route("/", get(move || async move { axum::response::Html(welcome) }))
        .with_state(state.clone());
    let make = app.into_make_service_with_connect_info::<SocketAddr>();

    let scheme = if tls.is_some() { "wss" } else { "ws" };
    log!(
        "node-terminal {} {:?} serving shells for user {:?} on {scheme}://{}{WS_PATH}",
        version(),
        state.node,
        state.user,
        cfg.listen
    );
    if let Some(fp) = &fingerprint {
        log!("TLS certificate SHA-256: {fp}");
        if matches!(cfg.tls, Tls::Auto) {
            log!(
                "browsers don't know this certificate yet: open https://<this host>:{}/ once, check the fingerprint and accept it",
                cfg.listen.port()
            );
        }
    }
    if cfg.listen.ip().is_loopback() {
        log!("only reachable from this machine; pass --listen 0.0.0.0:{} to accept remote frontends", cfg.listen.port());
    }
    if tls.is_none() {
        log!("WARNING: TLS is off (--no-tls). The token and everything typed, passwords included, cross the network in clear text.");
    }

    let result = match tls {
        Some(tls) => {
            let handle = axum_server::Handle::new();
            let h = handle.clone();
            tokio::spawn(async move {
                shutdown_signal().await;
                h.graceful_shutdown(Some(Duration::from_secs(2)));
            });
            axum_server::bind_rustls(cfg.listen, tls).handle(handle).serve(make).await
        }
        None => match tokio::net::TcpListener::bind(cfg.listen).await {
            Ok(listener) => axum::serve(listener, make).with_graceful_shutdown(shutdown_signal()).await,
            Err(e) => Err(e),
        },
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    log!("bye");
}

/// What `https://node:port/` shows: mostly for people who came here to
/// accept the certificate.
fn welcome_page(node: &str, fingerprint: Option<&str>) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let fp = match fingerprint {
        Some(fp) => format!(
            "<p>Its certificate's SHA-256 fingerprint is</p><p><code>{}</code></p>\
             <p>It should match the one <code>node-terminal</code> printed when it started.</p>",
            esc(fp)
        ),
        None => "<p>This node doesn't use TLS.</p>".into(),
    };
    format!(
        r#"<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<meta name="color-scheme" content="dark"><title>node-terminal {name}</title>
<style>body{{font:15px/1.5 system-ui,sans-serif;background:#242424;color:#fff;max-width:36rem;margin:12vh auto;padding:0 1rem}}
code{{word-break:break-all;color:#78aeed}}button{{font:inherit;font-weight:700;color:#fff;background:#3584e4;border:0;border-radius:999px;padding:.5rem 1.2rem;cursor:pointer}}</style>
<h1>node-terminal “{name}”</h1>
<p>If you came here to accept this node's certificate: done. This browser can now connect to it; go back to web-terminal and press Retry.</p>
{fp}
<p><button onclick="window.close()">Close This Tab</button></p>"#,
        name = esc(node),
    )
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    log!("shutting down");
}

/// Lists a session in `AppState::live` for as long as it runs.
struct Registered<'a> {
    st: &'a AppState,
    id: u64,
    live: Arc<Live>,
}

impl<'a> Registered<'a> {
    fn new(st: &'a AppState, id: u64, live: Arc<Live>) -> Self {
        st.live.lock().unwrap_or_else(|e| e.into_inner()).insert(id, live.clone());
        Registered { st, id, live }
    }
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.live.close();
        self.st.live.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
    }
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !st.allowed_origins.is_empty() {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !st.allowed_origins.iter().any(|o| o == origin) {
            log!("{peer}: refused connection from origin {origin:?}");
            return (StatusCode::FORBIDDEN, "origin not allowed\n").into_response();
        }
    }
    ws.max_message_size(MAX_MESSAGE)
        .on_upgrade(move |socket| handle_socket(socket, st, peer))
}

type Tx = SplitSink<WebSocket, Message>;
type Rx = SplitStream<WebSocket>;

async fn send(tx: &mut Tx, msg: &NodeMsg) -> Result<(), axum::Error> {
    let json = serde_json::to_string(msg).expect("NodeMsg serializes");
    tx.send(Message::Text(json.into())).await
}

async fn close(tx: &mut Tx, code: u16, reason: &str) {
    let _ = tx
        .send(Message::Close(Some(CloseFrame { code, reason: Utf8Bytes::from(reason.to_string()) })))
        .await;
}

/// Sends the commands the shell has added to its history, if any. False if
/// the frontend is gone.
async fn send_history(tx: &mut Tx, history: Option<&mut ShellHistory>) -> bool {
    let lines = history.map(ShellHistory::take_new).unwrap_or_default();
    lines.is_empty() || send(tx, &NodeMsg::History { lines }).await.is_ok()
}

fn parse(text: &str) -> Option<ClientMsg> {
    serde_json::from_str(text).ok()
}

async fn handle_socket(socket: WebSocket, st: Arc<AppState>, peer: SocketAddr) {
    let (mut tx, mut rx) = socket.split();

    // 1. Authenticate. The token travels in the first message rather than
    //    the URL so it doesn't end up in proxy or server logs.
    let authed = match tokio::time::timeout(AUTH_TIMEOUT, rx.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => {
            matches!(parse(&t), Some(ClientMsg::Auth { token }) if token_matches(&token, &st.token))
        }
        _ => false,
    };
    if !authed {
        log!("{peer}: authentication failed");
        tokio::time::sleep(Duration::from_millis(750)).await; // slow down guessing
        let _ = send(&mut tx, &NodeMsg::Error { message: "authentication failed: wrong token".into() }).await;
        close(&mut tx, 4001, "authentication failed").await;
        return;
    }

    let _client = Gauge::hold(&st.clients);
    let hello = NodeMsg::Hello {
        node: st.node.clone(),
        hostname: st.hostname.clone(),
        user: st.user.clone(),
        version: version().into(),
        protocol: PROTOCOL_VERSION,
        clients: st.clients.load(Ordering::SeqCst),
        sessions: st.sessions.load(Ordering::SeqCst),
    };
    if send(&mut tx, &hello).await.is_err() {
        return;
    }

    // 2. Wait for the frontend to ask for a terminal. Status probes just
    //    disconnect here.
    // The shell history arrives in pieces: History messages, then Open.
    let mut earlier: Vec<String> = Vec::new();
    let mut earlier_bytes = 0;
    let (cols, rows, ssh, history) = loop {
        match rx.next().await {
            Some(Ok(Message::Text(t))) => match parse(&t) {
                Some(ClientMsg::History { lines }) => {
                    earlier_bytes += t.len();
                    if earlier_bytes <= history::MAX_BYTES {
                        earlier.extend(lines);
                    }
                }
                Some(ClientMsg::Open { cols, rows, ssh, history }) => {
                    let history = history.map(|last| {
                        let mut all = std::mem::take(&mut earlier);
                        all.extend(last);
                        all
                    });
                    break (cols, rows, ssh, history);
                }
                Some(ClientMsg::Upload { session, name, size }) => {
                    drop(_client); // an upload is not another frontend
                    upload::serve(tx, rx, st, peer, session, name, size).await;
                    return;
                }
                Some(_) => continue,
                None => {
                    let _ = send(&mut tx, &NodeMsg::Error { message: "malformed message".into() }).await;
                    close(&mut tx, 4002, "malformed message").await;
                    return;
                }
            },
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
            Some(Ok(_)) => continue,
        }
    };

    // 3. Spawn the shell.
    let id = st.next_session.fetch_add(1, Ordering::SeqCst);
    if let Some(args) = &ssh {
        let bad = args.is_empty() || args.len() > 200 || args.iter().any(|a| a.len() > 4096 || a.contains('\0'));
        if bad {
            let _ = send(&mut tx, &NodeMsg::Error { message: "invalid ssh arguments".into() }).await;
            close(&mut tx, 4002, "invalid ssh arguments").await;
            return;
        }
    }
    // A shell tab whose frontend keeps the history: bash gets it (history.rs).
    let shell = st.shell.clone().unwrap_or_else(session::default_shell);
    let mut history = match (&ssh, history) {
        (None, Some(lines)) if history::is_bash(&shell) => match ShellHistory::create(&lines) {
            Ok(h) => Some(h),
            Err(e) => {
                log!("{peer}: session #{id} goes without the frontend's history: {e}");
                None
            }
        },
        _ => None,
    };
    let rcfile = history.as_ref().map(ShellHistory::rcfile);
    let program = match (&ssh, &rcfile) {
        (Some(args), _) => Program::Ssh(args),
        (None, Some(rc)) => Program::BashRc(&shell, rc),
        (None, None) => Program::Shell(st.shell.as_deref()),
    };
    let mut sess = match Session::spawn(program, cols, rows) {
        Ok(s) => s,
        Err(e) => {
            log!("{peer}: session #{id} failed to start: {e}");
            let _ = send(&mut tx, &NodeMsg::Error { message: e }).await;
            close(&mut tx, 4003, "spawn failed").await;
            return;
        }
    };
    let _session = Gauge::hold(&st.sessions);
    log!(
        "{peer}: session #{id} started ({}{}, pid {}, {cols}x{rows}); {} session(s) from {} client(s)",
        sess.shell,
        if history.is_some() { " with the frontend's history" } else { "" },
        sess.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
        st.sessions.load(Ordering::SeqCst),
        st.clients.load(Ordering::SeqCst),
    );
    let (display_tx, mut display_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let live = Arc::new(Live::new(sess.pid, sess.input_sender().expect("new session has input"), display_tx));
    let _registered = Registered::new(&st, id, live.clone());
    if send(&mut tx, &NodeMsg::Ready { session: id, shell: sess.shell.clone() }).await.is_err() {
        return; // `sess` drops here and hangs up the shell
    }

    // 4. Pump bytes both ways until the shell exits or the browser leaves.
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut history_check = tokio::time::interval(HISTORY_CHECK_EVERY);
    let status = loop {
        tokio::select! {
            // Text an upload wants shown goes before newer output.
            biased;
            Some(bytes) = display_rx.recv() => {
                if tx.send(Message::Binary(bytes.into())).await.is_err() {
                    break None;
                }
            }
            out = sess.output.recv() => match out {
                Some(bytes) => {
                    // During a ZMODEM upload the output is rz talking to us.
                    let bytes = match live.current_tap() {
                        Some(tap) => match tap.output.send(bytes).await {
                            Ok(()) => continue,
                            Err(back) => back.0,
                        },
                        None => bytes,
                    };
                    if tx.send(Message::Binary(bytes.into())).await.is_err() {
                        break None;
                    }
                }
                // Slave side closed: the shell is gone or about to be.
                None => break tokio::time::timeout(Duration::from_secs(3), &mut sess.exited).await.ok().and_then(Result::ok),
            },
            status = &mut sess.exited => {
                // Flush whatever the shell printed last.
                let drain = async {
                    while let Some(bytes) = sess.output.recv().await {
                        if tx.send(Message::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                };
                let _ = tokio::time::timeout(Duration::from_millis(300), drain).await;
                break status.ok();
            }
            msg = rx.next() => match msg {
                Some(Ok(Message::Binary(data))) => match live.current_tap() {
                    // Keys typed during a ZMODEM upload: Ctrl+C cancels it.
                    Some(tap) => {
                        let _ = tap.keys.try_send(data.to_vec());
                    }
                    None => sess.write(data.to_vec()),
                },
                Some(Ok(Message::Text(t))) => match parse(&t) {
                    Some(ClientMsg::Resize { cols, rows }) => sess.resize(cols, rows),
                    Some(ClientMsg::CancelUpload) => {
                        if let Some(tap) = live.current_tap() {
                            let _ = tap.keys.try_send(vec![3]);
                        }
                    }
                    Some(ClientMsg::History { lines }) => {
                        if let Some(h) = history.as_mut() {
                            if let Err(e) = h.append(&lines) {
                                log!("{peer}: session #{id}: can't add to its history: {e}");
                            }
                        }
                    }
                    _ => {}
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                    log!("{peer}: session #{id} closed by the frontend; hanging up");
                    sess.hangup();
                    return;
                }
                Some(Ok(_)) => {} // ping/pong
            },
            _ = history_check.tick(), if history.is_some() => {
                if !send_history(&mut tx, history.as_mut()).await {
                    break None;
                }
            }
            _ = ping.tick() => {
                if tx.send(Message::Ping(Default::default())).await.is_err() {
                    log!("{peer}: session #{id} lost the frontend; hanging up");
                    sess.hangup();
                    return;
                }
            }
        }
    };

    match status {
        Some(status) => {
            sess.finished();
            // The commands run last, `exit` among them.
            send_history(&mut tx, history.as_mut()).await;
            log!("{peer}: session #{id} exited with code {}", status.exit_code());
            let _ = send(
                &mut tx,
                &NodeMsg::Exit { code: status.exit_code(), signal: status.signal().map(str::to_string) },
            )
            .await;
            close(&mut tx, 1000, "shell exited").await;
        }
        None => {
            log!("{peer}: session #{id} ended (frontend went away)");
            sess.hangup();
        }
    }
}
