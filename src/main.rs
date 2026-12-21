//! Xpand printer agent (Rust rewrite of the Electron agent).
//!
//! Localhost-only HTTP server the browser (or a same-machine server)
//! posts raw print streams to: `POST /print {language, data}` spools
//! the stream verbatim to the configured OS printer. Same contract as
//! the Electron agent, so existing callers work unchanged.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Persisted agent configuration (`.agent-config.json`, same shape as
/// the Electron agent).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    printer: String,
    #[serde(default)]
    paused: bool,
}

fn default_port() -> u16 {
    9101
}

impl Config {
    fn load() -> Self {
        let path = config_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(config_path(), text);
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self { port: default_port(), printer: String::new(), paused: false }
    }
}

/// Config lives beside the executable (or `$AGENT_CONFIG` when set).
fn config_path() -> PathBuf {
    if let Ok(path) = std::env::var("AGENT_CONFIG") {
        return PathBuf::from(path);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(".agent-config.json")))
        .unwrap_or_else(|| PathBuf::from(".agent-config.json"))
}

/// Shared agent state.
struct AppState {
    config: Mutex<Config>,
    /// Serializes prints so concurrent jobs never interleave on the spooler.
    print_lock: Mutex<()>,
    queue_len: AtomicUsize,
}

/// Print request from the browser/server: `{language, data}`.
#[derive(Debug, Deserialize)]
struct PrintRequest {
    language: Option<String>,
    data: String,
}

/// Health payload (`GET /health`).
#[derive(Serialize)]
struct Health {
    ok: bool,
    version: &'static str,
    printer: String,
    paused: bool,
    #[serde(rename = "queueLength")]
    queue_length: usize,
}

/// Printers payload (`GET /printers`).
#[derive(Serialize)]
struct Printers {
    printers: Vec<String>,
}

/// Print result payload (`POST /print`).
#[derive(Serialize)]
struct PrintResult {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    printer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// `GET /health` — liveness + current binding.
async fn health(State(state): State<Arc<AppState>>) -> Json<Health> {
    let config = state.config.lock().await;
    Json(Health {
        ok: true,
        version: VERSION,
        printer: config.printer.clone(),
        paused: config.paused,
        queue_length: state.queue_len.load(Ordering::SeqCst),
    })
}

/// `GET /printers` — OS printer names (CUPS `lpstat` on Unix).
async fn printers() -> Json<Printers> {
    Json(Printers { printers: list_printers().await })
}

/// `GET /config` — current config.
async fn get_config(State(state): State<Arc<AppState>>) -> Json<Config> {
    Json(state.config.lock().await.clone())
}

/// `POST /config` — partial update, persisted.
async fn post_config(
    State(state): State<Arc<AppState>>,
    Json(update): Json<serde_json::Value>,
) -> Json<Config> {
    let mut config = state.config.lock().await;
    if let Some(port) = update.get("port").and_then(|v| v.as_u64()) {
        config.port = port as u16;
    }
    if let Some(printer) = update.get("printer").and_then(|v| v.as_str()) {
        config.printer = printer.to_string();
    }
    if let Some(paused) = update.get("paused").and_then(|v| v.as_bool()) {
        config.paused = paused;
    }
    config.save();
    Json(config.clone())
}

/// `POST /print` — spool one raw stream (serialized, one retry).
async fn print(
    State(state): State<Arc<AppState>>,
    Json(request): Json<PrintRequest>,
) -> Json<PrintResult> {
    let (printer, paused) = {
        let config = state.config.lock().await;
        (config.printer.clone(), config.paused)
    };
    let language = request.language.as_deref().unwrap_or("zpl");
    if paused {
        return Json(PrintResult { ok: false, printer: None, bytes: None, error: Some("agent paused".into()) });
    }
    if printer.is_empty() {
        return Json(PrintResult {
            ok: false,
            printer: None,
            bytes: None,
            error: Some("no printer selected".into()),
        });
    }
    state.queue_len.fetch_add(1, Ordering::SeqCst);
    let _guard = state.print_lock.lock().await;
    let data = request.data;
    let bytes = data.len();
    let mut attempt = spool(&printer, language, &data).await;
    if attempt.is_err() {
        // One retry for transient failures (spooler hiccup/busy printer),
        // mirroring the Electron agent.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        attempt = spool(&printer, language, &data).await;
    }
    state.queue_len.fetch_sub(1, Ordering::SeqCst);
    match attempt {
        Ok(()) => Json(PrintResult { ok: true, printer: Some(printer), bytes: Some(bytes), error: None }),
        Err(error) => Json(PrintResult { ok: false, printer: Some(printer), bytes: None, error: Some(error) }),
    }
}

/// Lists OS printer names via CUPS on Unix; empty elsewhere for now.
async fn list_printers() -> Vec<String> {
    #[cfg(unix)]
    {
        let output = tokio::process::Command::new("lpstat").arg("-p").output().await;
        if let Ok(output) = output {
            let text = String::from_utf8_lossy(&output.stdout);
            return text
                .lines()
                .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
                .collect();
        }
        Vec::new()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// Spools one raw stream to `printer` (CUPS `lp` on Unix).
async fn spool(printer: &str, _language: &str, data: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        let mut child = tokio::process::Command::new("lp")
            .args(["-d", printer])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spooler unavailable: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(data.as_bytes())
                .await
                .map_err(|e| format!("write to spooler failed: {e}"))?;
        }
        let output = child.wait_with_output().await.map_err(|e| format!("spooler failed: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!("spooler failed: {}", String::from_utf8_lossy(&output.stderr).trim()))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (printer, _language, data);
        Err("printing not implemented on this platform yet".into())
    }
}

/// Starts the localhost server (browser delivery mode; no remote API).
#[tokio::main]
async fn main() {
    let config = Config::load();
    let port = config.port;
    let state = Arc::new(AppState {
        config: Mutex::new(config),
        print_lock: Mutex::new(()),
        queue_len: AtomicUsize::new(0),
    });
    let cors = tower_http::cors::CorsLayer::permissive();
    let app = Router::new()
        .route("/health", get(health))
        .route("/printers", get(printers))
        .route("/config", get(get_config).post(post_config))
        .route("/print", post(print))
        .layer(cors)
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind 127.0.0.1 failed");
    println!("xpand-printer-agent {VERSION} listening on http://127.0.0.1:{port}");
    axum::serve(listener, app).await.expect("server failed");
}
