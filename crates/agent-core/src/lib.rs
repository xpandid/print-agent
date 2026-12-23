//! Xpand printer agent (Rust rewrite of the Electron agent).
//!
//! Localhost-only HTTP server the browser (or a same-machine server)
//! posts raw print streams to: `POST /print {language, data}` spools
//! the stream verbatim to the configured OS printer. Same contract as
//! the Electron agent, so existing callers work unchanged.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
    #[serde(default)]
    autostart: bool,
    /// Extra browser origins allowed by CORS (e.g. ERP tenant domains).
    #[serde(default)]
    allowed_origins: Vec<String>,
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
        Self { port: default_port(), printer: String::new(), paused: false, autostart: false, allowed_origins: Vec::new() }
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

/// One completed print job (persisted history, newest last).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobRecord {
    id: u64,
    at: String,
    language: String,
    printer: String,
    bytes: usize,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Raw stream kept for retry; stripped from the history API response.
    #[serde(default)]
    data: String,
}

/// Persisted history envelope (`history.json` beside the config).
#[derive(Serialize, Deserialize)]
struct HistoryFile {
    next_id: u64,
    jobs: Vec<JobRecord>,
}

/// Path of the persisted history file (beside config, or `$AGENT_HISTORY`).
fn history_path() -> PathBuf {
    if let Ok(path) = std::env::var("AGENT_HISTORY") {
        return PathBuf::from(path);
    }
    config_path().parent().map(|dir| dir.join("history.json")).unwrap_or_else(|| PathBuf::from("history.json"))
}

/// Loads persisted history (empty on any error).
fn load_history() -> (u64, std::collections::VecDeque<JobRecord>) {
    let parsed = std::fs::read_to_string(history_path())
        .ok()
        .and_then(|text| serde_json::from_str::<HistoryFile>(&text).ok());
    match parsed {
        Some(file) => (file.next_id.max(1), file.jobs.into_iter().collect()),
        None => (1, std::collections::VecDeque::new()),
    }
}

/// Persists history (best-effort).
fn save_history(next_id: u64, jobs: &std::collections::VecDeque<JobRecord>) {
    let file = HistoryFile { next_id, jobs: jobs.iter().cloned().collect() };
    if let Ok(text) = serde_json::to_string(&file) {
        let _ = std::fs::write(history_path(), text);
    }
}

/// Shared agent state.
struct AppState {
    config: Mutex<Config>,
    /// Serializes prints so concurrent jobs never interleave on the spooler.
    print_lock: Mutex<()>,
    queue_len: AtomicUsize,
    history: Mutex<std::collections::VecDeque<JobRecord>>,
    next_id: AtomicU64,
}

/// Print request from the browser/server: `{language, data}` or
/// `{language: "pdf", dataBase64}` (PDF-first; binary-safe).
#[derive(Debug, Deserialize)]
struct PrintRequest {
    language: Option<String>,
    #[serde(default)]
    data: String,
    #[serde(rename = "dataBase64", default)]
    data_base64: Option<String>,
}

/// Decodes a request payload: base64 for PDF, raw bytes otherwise.
/// Returns (bytes, stored form for history/retry).
fn payload_bytes(language: &str, text: &str, b64: Option<&str>) -> Result<(Vec<u8>, String), String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    if language == "pdf" {
        let encoded = b64.ok_or("pdf requires dataBase64")?;
        let bytes = STANDARD.decode(encoded).map_err(|e| format!("invalid dataBase64: {e}"))?;
        Ok((bytes, encoded.to_string()))
    } else {
        Ok((text.as_bytes().to_vec(), text.to_string()))
    }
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
    /// Printer language when detectable; absent for now (raw spooling).
    #[serde(rename = "detectedLanguage", skip_serializing_if = "Option::is_none")]
    detected_language: Option<String>,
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
        detected_language: Some("pdf".to_string()),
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
    if let Some(origins) = update.get("allowedOrigins").and_then(|v| v.as_array()) {
        config.allowed_origins = origins.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    }
    if let Some(autostart) = update.get("autostart").and_then(|v| v.as_bool()) {
        config.autostart = autostart;
        let _ = apply_autostart(autostart);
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
    let language = request.language.as_deref().unwrap_or("pdf");
    let early_error = if paused {
        Some("agent paused")
    } else if printer.is_empty() {
        Some("no printer selected")
    } else {
        None
    };
    let (payload, stored) = match payload_bytes(language, &request.data, request.data_base64.as_deref()) {
        Ok(pair) => pair,
        Err(error) => return Json(PrintResult { ok: false, printer: None, bytes: None, error: Some(error) }),
    };
    if let Some(error) = early_error {
        record_job(&state, language.to_string(), printer.clone(), payload.len(), false, Some(error.into()), stored.clone()).await;
        return Json(PrintResult { ok: false, printer: None, bytes: None, error: Some(error.into()) });
    }
    let data = stored;
    state.queue_len.fetch_add(1, Ordering::SeqCst);
    let _guard = state.print_lock.lock().await;
    let bytes = payload.len();
    let mut attempt = spool(&printer, language, &payload).await;
    if attempt.is_err() {
        // One retry for transient failures (spooler hiccup/busy printer),
        // mirroring the Electron agent.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        attempt = spool(&printer, language, &payload).await;
    }
    state.queue_len.fetch_sub(1, Ordering::SeqCst);
    let (ok, error) = match &attempt {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error.clone())),
    };
    record_job(&state, language.to_string(), printer.clone(), bytes, ok, error.clone(), data).await;
    match attempt {
        Ok(()) => Json(PrintResult { ok: true, printer: Some(printer), bytes: Some(bytes), error: None }),
        Err(error) => Json(PrintResult { ok: false, printer: Some(printer), bytes: None, error: Some(error) }),
    }
}


/// Current local time as `HH:MM:SS` for history rows.
fn chrono_now() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Records a finished job in persisted history (cap 100).
async fn record_job(state: &AppState, language: String, printer: String, bytes: usize, ok: bool, error: Option<String>, data: String) {
    let mut history = state.history.lock().await;
    history.push_back(JobRecord {
        id: state.next_id.fetch_add(1, Ordering::SeqCst),
        at: chrono_now(),
        language,
        printer,
        bytes,
        ok,
        error,
        data,
    });
    while history.len() > 100 {
        history.pop_front();
    }
    save_history(state.next_id.load(Ordering::SeqCst), &history);
}

/// Retry request payload (`{id}`).
#[derive(Deserialize)]
struct RetryRequest {
    id: u64,
}

/// `POST /retry` — re-spool a failed job by id (payload kept in history).
async fn retry(State(state): State<Arc<AppState>>, Json(request): Json<RetryRequest>) -> Json<PrintResult> {
    let job = {
        let history = state.history.lock().await;
        history.iter().find(|job| job.id == request.id).cloned()
    };
    let Some(job) = job else {
        return Json(PrintResult { ok: false, printer: None, bytes: None, error: Some("job not found".into()) });
    };
    let (printer, paused) = {
        let config = state.config.lock().await;
        (config.printer.clone(), config.paused)
    };
    let early_error = if paused {
        Some("agent paused")
    } else if printer.is_empty() {
        Some("no printer selected")
    } else {
        None
    };
    if let Some(error) = early_error {
        record_job(&state, job.language.clone(), printer.clone(), job.data.len(), false, Some(error.into()), job.data.clone()).await;
        return Json(PrintResult { ok: false, printer: None, bytes: None, error: Some(error.into()) });
    }
    let data = job.data.clone();
    let language = job.language.clone();
    let (payload, _) = match payload_bytes(&language, &data, Some(&data)) {
        Ok(pair) => pair,
        Err(error) => return Json(PrintResult { ok: false, printer: None, bytes: None, error: Some(error) }),
    };
    let bytes = payload.len();
    state.queue_len.fetch_add(1, Ordering::SeqCst);
    let _guard = state.print_lock.lock().await;
    let mut attempt = spool(&printer, &language, &payload).await;
    if attempt.is_err() {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        attempt = spool(&printer, &language, &payload).await;
    }
    state.queue_len.fetch_sub(1, Ordering::SeqCst);
    let (ok, error) = match &attempt {
        Ok(()) => (true, None),
        Err(error) => (false, Some(error.clone())),
    };
    record_job(&state, language, printer.clone(), bytes, ok, error.clone(), data).await;
    match attempt {
        Ok(()) => Json(PrintResult { ok: true, printer: Some(printer), bytes: Some(bytes), error: None }),
        Err(error) => Json(PrintResult { ok: false, printer: Some(printer), bytes: None, error: Some(error) }),
    }
}

/// Registers/removes login autostart for the current executable
/// (macOS LaunchAgent, Windows HKCU Run key, Linux .desktop entry).
fn apply_autostart(enable: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    {
        let dir = home_dir().join("Library/LaunchAgents");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = dir.join("com.xpand.printer-agent.plist");
        if enable {
            let plist = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>Label</key><string>com.xpand.printer-agent</string><key>ProgramArguments</key><array><string>{}</string></array><key>RunAtLoad</key><true/></dict></plist>",
                exe.display()
            );
            std::fs::write(&file, plist).map_err(|e| e.to_string())?;
        } else {
            let _ = std::fs::remove_file(&file);
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("reg");
        if enable {
            cmd.args(["add", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "XpandPrinterAgent", "/t", "REG_SZ", "/d", &format!("\"{}\"", exe.display()), "/f"]);
        } else {
            cmd.args(["delete", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "XpandPrinterAgent", "/f"]);
        }
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).to_string()) }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = home_dir().join(".config/autostart");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = dir.join("xpand-printer-agent.desktop");
        if enable {
            let body = format!("[Desktop Entry]\nType=Application\nName=Xpand Printer Agent\nExec={}\nX-GNOME-Autostart-enabled=true\n", exe.display());
            std::fs::write(&file, body).map_err(|e| e.to_string())?;
        } else {
            let _ = std::fs::remove_file(&file);
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (enable, exe);
        Err("autostart unsupported on this platform".into())
    }
}

/// User home directory (autostart registration targets).
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `GET /history` — recent completed jobs (newest last, max 20).
async fn history(State(state): State<Arc<AppState>>) -> Json<Vec<serde_json::Value>> {
    let guard = state.history.lock().await;
    Json(
        guard
            .iter()
            .map(|job| {
                serde_json::json!({
                    "id": job.id,
                    "at": job.at,
                    "language": job.language,
                    "printer": job.printer,
                    "bytes": job.bytes,
                    "ok": job.ok,
                    "error": job.error,
                })
            })
            .collect(),
    )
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

/// Spools one stream to `printer` (CUPS `lp` on Unix).
/// PDF-first: PDFs go through a temp file so CUPS renders via the
/// printer driver; raw label streams use `-o raw` stdin.
async fn spool(printer: &str, language: &str, data: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        if language == "pdf" {
            let path = std::env::temp_dir().join(format!("xpand-print-{}.pdf", std::process::id()));
            std::fs::write(&path, data).map_err(|e| format!("write pdf temp failed: {e}"))?;
            let output = tokio::process::Command::new("lp")
                .args(["-d", printer])
                .arg(&path)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .await
                .map_err(|e| format!("spooler unavailable: {e}"))?;
            let _ = std::fs::remove_file(&path);
            if output.status.success() {
                let _ = language;
                return Ok(());
            }
            return Err(format!("spooler failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
        }
        let mut command = tokio::process::Command::new("lp");
        command.args(["-d", printer]);
        if matches!(language, "zpl" | "tspl" | "esc" | "escpos") {
            command.args(["-o", "raw"]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spooler unavailable: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(data)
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
        let _ = (printer, language, data);
        Err("printing not implemented on this platform yet".into())
    }
}

/// `GET /` — config page served by the daemon itself (no GUI toolkit
/// needed; a Tauri shell can wrap this later).
async fn config_page() -> axum::response::Html<&'static str> {
    axum::response::Html(CONFIG_PAGE)
}

/// Config page markup — single source in `ui/index.html` (Tauri frontendDist).
const CONFIG_PAGE: &str = include_str!("../../../ui/index.html");


/// Starts the localhost server (browser delivery mode; no remote API).
/// Configured listen port (persisted config, default 9101).
pub fn configured_port() -> u16 {
    Config::load().port
}

/// Whether a browser Origin may call the agent API: the Tauri shell,
/// the daemon's own page, or a local dev origin — never public sites.
fn origin_allowed(origin: &str) -> bool {
    if matches!(origin, "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost") {
        return true;
    }
    // Operator-configured ERP origins (config file or env), exact match.
    let from_config = Config::load().allowed_origins.iter().any(|allowed| allowed == origin);
    let from_env = std::env::var("AGENT_ALLOWED_ORIGINS")
        .map(|list| list.split(',').any(|allowed| allowed.trim() == origin))
        .unwrap_or(false);
    if from_config || from_env {
        return true;
    }
    let rest = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
    match rest {
        Some(rest) => {
            let host = rest.split('/').next().unwrap_or("");
            let host = host.rsplit('@').next().unwrap_or(host);
            let host = host.split(':').next().unwrap_or(host);
            matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        }
        None => false,
    }
}

pub async fn serve() {
    let config = Config::load();
    let port = config.port;
    let (next_id, saved_history) = load_history();
    let state = Arc::new(AppState {
        config: Mutex::new(config),
        print_lock: Mutex::new(()),
        queue_len: AtomicUsize::new(0),
        history: Mutex::new(saved_history),
        next_id: AtomicU64::new(next_id),
    });
    let cors = tower_http::cors::CorsLayer::new()
        .allow_origin(tower_http::cors::AllowOrigin::predicate(
            |origin: &axum::http::HeaderValue, _parts| origin.to_str().map(origin_allowed).unwrap_or(false),
        ))
        .allow_methods([axum::http::Method::GET, axum::http::Method::POST, axum::http::Method::OPTIONS])
        .allow_headers([axum::http::header::CONTENT_TYPE]);
    let app = Router::new()
        .route("/", get(config_page))
        .route("/health", get(health))
        .route("/printers", get(printers))
        .route("/config", get(get_config).post(post_config))
        .route("/print", post(print))
        .route("/retry", post(retry))
        .route("/history", get(history))
        .layer(cors)
        .with_state(state);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => listener,
        Err(error) => {
            // Another instance already owns the port — exit the daemon
            // quietly instead of panicking the worker task.
            eprintln!("xpand-printer-agent: 127.0.0.1:{port} already in use ({error}); another instance is running, daemon not started");
            return;
        }
    };
    println!("xpand-printer-agent {VERSION} listening on http://127.0.0.1:{port}");
    if let Err(error) = axum::serve(listener, app).await {
        eprintln!("xpand-printer-agent: server failed: {error}");
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// Default config binds the documented port.
    #[test]
    fn default_config_port_is_9101() {
        assert_eq!(Config::default().port, 9101);
    }

    /// Only local/Tauri origins may call the API.
    #[test]
    fn origin_allowlist() {
        assert!(origin_allowed("tauri://localhost"));
        assert!(origin_allowed("http://tauri.localhost"));
        assert!(origin_allowed("http://localhost:8000"));
        assert!(origin_allowed("https://127.0.0.1:9101"));
        assert!(!origin_allowed("https://evil.example.com"));
        assert!(!origin_allowed("http://localhost.evil.com"));
        assert!(!origin_allowed("null"));
        assert!(!origin_allowed("https://acme.example.com"));
        // Configured ERP tenant origin passes (config file or env).
        let dir = std::env::temp_dir().join(format!("xpand-agent-origin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"port":9101,"printer":"","paused":false,"autostart":false,"allowed_origins":["https://acme.example.com"]}"#).unwrap();
        std::env::set_var("AGENT_CONFIG", &path);
        assert!(origin_allowed("https://acme.example.com"));
        assert!(!origin_allowed("https://other.example.com"));
        std::env::remove_var("AGENT_CONFIG");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// History survives a save/load round-trip with payloads for retry.
    #[test]
    fn history_roundtrip_keeps_payload() {
        let dir = std::env::temp_dir().join(format!("xpand-agent-test-{}", std::process::id()));
        let path = dir.join("history.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("AGENT_HISTORY", &path);
        let jobs: std::collections::VecDeque<JobRecord> = vec![JobRecord {
            id: 7,
            at: "12:00:00".into(),
            language: "zpl".into(),
            printer: "Zebra".into(),
            bytes: 4,
            ok: false,
            error: Some("busy".into()),
            data: "^XA^XZ".into(),
        }]
        .into_iter()
        .collect();
        save_history(8, &jobs);
        let (next_id, loaded) = load_history();
        assert_eq!(next_id, 8);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.front().unwrap().data, "^XA^XZ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PDF payloads decode from base64; text payloads pass through.
    #[test]
    fn payload_bytes_pdf_and_text() {
        let (bytes, stored) = payload_bytes("pdf", "", Some("JVBERi0=")).unwrap();
        assert_eq!(bytes, b"%PDF-");
        assert_eq!(stored, "JVBERi0=");
        let (bytes, _) = payload_bytes("zpl", "^XA^XZ", None).unwrap();
        assert_eq!(bytes, b"^XA^XZ");
        assert!(payload_bytes("pdf", "", None).is_err());
    }

    /// Local clock format is HH:MM:SS.
    #[test]
    fn chrono_now_is_hh_mm_ss() {
        let now = chrono_now();
        assert_eq!(now.len(), 8);
        assert_eq!(now.chars().nth(2), Some(':'));
    }
}
