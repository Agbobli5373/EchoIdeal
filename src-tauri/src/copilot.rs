//! GitHub Copilot as an AI provider, through the user's own Copilot CLI.
//!
//! EchoIdeal starts `copilot --acp` once and talks to it over the Agent Client
//! Protocol (JSON-RPC 2.0, one message per line on stdin/stdout). Requests run
//! on the user's Copilot plan and sign-in (`copilot login`); EchoIdeal never
//! sees a token. Each prompt gets a fresh session so answers don't carry
//! context between requests, and one spare session is kept ready so a prompt
//! doesn't wait for one to open.
//!
//! Copilot is a coding agent. Meeting transcripts and screenshots are
//! untrusted text, so it runs with no tools: no built-in tools, none of the
//! user's MCP servers or plugins, an empty working folder, and every
//! permission request the agent still sends is refused.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

const ACP_PROTOCOL_VERSION: u64 = 1;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
// Opening a session waits for the CLI's own startup work, which can be slow
// on the first one.
const SESSION_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_EVENT: &str = "copilot_stream_chunk";

type Reply = Result<Value, String>;
type PendingMap = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;
type StreamMap = Arc<std::sync::Mutex<HashMap<String, mpsc::UnboundedSender<String>>>>;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotModel {
    id: String,
    name: String,
    description: Option<String>,
    /// Cost relative to the base rate, as Copilot reports it ("1x", "15x").
    usage: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotStatus {
    installed: bool,
    path: Option<String>,
    version: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotModels {
    models: Vec<CopilotModel>,
    current: Option<String>,
}

#[derive(Deserialize)]
pub struct HistoryMessage {
    role: String,
    content: String,
}

/// One `copilot_stream_chunk` event: answer text, or the last event of a
/// request (`done`, with `error` if it failed). They share one channel so
/// the end can't overtake the text.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StreamChunk {
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// One running `copilot --acp` process.
struct Connection {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    pending: PendingMap,
    streams: StreamMap,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    stderr_tail: Arc<std::sync::Mutex<VecDeque<String>>>,
    /// What this process was started with; a change restarts it.
    key: String,
    workdir: PathBuf,
    supports_images: AtomicBool,
    spare_session: Mutex<Option<String>>,
    models: std::sync::Mutex<Option<CopilotModels>>,
    /// What each session has cost so far, from Copilot's usage events.
    usage: UsageMap,
}

#[derive(Default)]
pub struct CopilotState {
    conn: Mutex<Option<Arc<Connection>>>,
    /// Prompts in progress: request id → (connection, session id).
    active: std::sync::Mutex<HashMap<String, (Arc<Connection>, String)>>,
    /// Serialises reads and writes of the usage file.
    ledger: std::sync::Mutex<()>,
}

// ---------- the credit cap ----------
//
// Copilot's own --max-ai-credits caps one session, and EchoIdeal opens a
// session per answer, so EchoIdeal keeps its own monthly total instead. Each
// session's cost comes from Copilot's `session.usage_checkpoint` event. Like
// Copilot's cap it's soft: an answer's cost is known only once it's done, so
// the answer that crosses the cap finishes and the next one is refused.

const NANO_AIU_PER_CREDIT: f64 = 1_000_000_000.0;

type UsageMap = Arc<std::sync::Mutex<HashMap<String, SessionUsage>>>;

/// One session's cost, as Copilot reports it.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct SessionUsage {
    nano_aiu: u64,
    premium_requests: f64,
}

/// Copilot spending through EchoIdeal in one calendar month.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLedger {
    /// The user's local month, "2026-12".
    month: String,
    nano_aiu: u64,
    premium_requests: f64,
    answers: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotUsage {
    month: String,
    credits: f64,
    premium_requests: f64,
    answers: u32,
}

impl UsageLedger {
    /// The ledger as it stands for `month`: a new month starts from zero.
    fn for_month(self, month: &str) -> Self {
        if self.month == month {
            self
        } else {
            UsageLedger { month: month.to_string(), ..Default::default() }
        }
    }

    fn credits(&self) -> f64 {
        self.nano_aiu as f64 / NANO_AIU_PER_CREDIT
    }

    fn add(&mut self, usage: SessionUsage) {
        self.nano_aiu = self.nano_aiu.saturating_add(usage.nano_aiu);
        self.premium_requests += usage.premium_requests;
        self.answers += 1;
    }

    /// Why a new answer is refused, if the cap is used up.
    fn over_cap(&self, cap: Option<f64>) -> Option<String> {
        let cap = cap.filter(|c| *c > 0.0)?;
        (self.credits() >= cap).then(|| {
            format!(
                "Copilot has used {:.2} of the {} AI credits you allowed EchoIdeal this month. \
                 Raise the cap in AI & speech settings, or wait until next month.",
                self.credits(),
                cap
            )
        })
    }

    fn summary(&self) -> CopilotUsage {
        CopilotUsage {
            month: self.month.clone(),
            credits: self.credits(),
            premium_requests: self.premium_requests,
            answers: self.answers,
        }
    }
}

fn valid_month(month: &str) -> bool {
    let bytes = month.as_bytes();
    bytes.len() == 7
        && bytes[4] == b'-'
        && bytes.iter().enumerate().all(|(i, b)| i == 4 || b.is_ascii_digit())
}

fn ledger_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("copilot-usage.json"))
}

fn read_ledger(path: &Path, month: &str) -> UsageLedger {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<UsageLedger>(&text).ok())
        .unwrap_or_default()
        .for_month(month)
}

fn write_ledger(path: &Path, ledger: &UsageLedger) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(ledger).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("Couldn't save Copilot usage: {e}"))
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------- finding the CLI ----------

fn executable_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["copilot.exe", "copilot.cmd", "copilot.bat"]
    } else {
        &["copilot"]
    }
}

/// Folders a desktop app may not have on its PATH, where npm, Homebrew and
/// the Copilot installer put the CLI.
fn extra_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft").join("WinGet").join("Links"));
        }
    } else {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    if let Some(home) = home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".npm-global").join("bin"));
        dirs.push(home.join(".volta").join("bin"));
        // nvm keeps one folder per Node version; check the newest first.
        if let Ok(entries) = std::fs::read_dir(home.join(".nvm").join("versions").join("node")) {
            let mut versions: Vec<PathBuf> = entries.flatten().map(|e| e.path().join("bin")).collect();
            versions.sort();
            versions.reverse();
            dirs.extend(versions);
        }
    }
    dirs
}

fn find_cli(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(custom) = custom_path.map(str::trim).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(custom);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("No Copilot CLI at {custom}."))
        };
    }
    let path_dirs = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    for dir in path_dirs.into_iter().chain(extra_dirs()) {
        for name in executable_names() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("GitHub Copilot CLI isn't installed, or EchoIdeal can't find it. Install it with `npm install -g @github/copilot`, or set its path.".into())
}

fn command_for(cli: &Path) -> Command {
    let mut cmd = Command::new(cli);
    // An npm-installed CLI is a script that needs `node`, which usually sits
    // next to it but may not be on a desktop app's PATH.
    if let Some(dir) = cli.parent() {
        let mut paths = vec![dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Names of the user's own MCP servers, so each can be turned off for
/// EchoIdeal's runs: they add tools and slow startup.
fn user_mcp_servers() -> Vec<String> {
    let home = std::env::var_os("COPILOT_HOME").map(PathBuf::from).or_else(|| {
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(|h| PathBuf::from(h).join(".copilot"))
    });
    let Some(home) = home else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(home.join("mcp-config.json")) else {
        return Vec::new();
    };
    let Ok(config) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    config
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .keys()
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-_.@".contains(c))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn valid_model(model: &str) -> bool {
    model
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
}

/// Copilot also sends its own notices as answer text ("Info: Disabled tools:
/// …"), with no message id; the answer's own chunks carry one.
fn is_cli_notice(update: &Value) -> bool {
    let text = update
        .pointer("/content/text")
        .and_then(Value::as_str)
        .unwrap_or("");
    update.get("messageId").is_none() && (text.starts_with("Info: ") || text.starts_with("Warning: "))
}

/// Copilot's model list, one entry per id. It lists "auto" twice, once
/// without a cost; the entry with a cost wins.
fn parse_models(available: Option<&Value>) -> Vec<CopilotModel> {
    let mut models: Vec<CopilotModel> = Vec::new();
    for m in available.and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = m.get("modelId").and_then(Value::as_str) else { continue };
        let model = CopilotModel {
            id: id.to_string(),
            name: m.get("name").and_then(Value::as_str).unwrap_or(id).to_string(),
            description: m.get("description").and_then(Value::as_str).map(String::from),
            usage: m.pointer("/_meta/copilotUsage").and_then(Value::as_str).map(String::from),
        };
        match models.iter_mut().find(|existing| existing.id == model.id) {
            Some(existing) if existing.usage.is_none() => *existing = model,
            Some(_) => {}
            None => models.push(model),
        }
    }
    models
}

fn image_mime(base64: &str) -> &'static str {
    if base64.starts_with("/9j/") {
        "image/jpeg"
    } else if base64.starts_with("R0lG") {
        "image/gif"
    } else if base64.starts_with("UklG") {
        "image/webp"
    } else {
        "image/png"
    }
}

// ---------- the connection ----------

impl Connection {
    async fn start(cli: &Path, model: Option<&str>, key: String, workdir: PathBuf) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&workdir).map_err(|e| format!("Couldn't create Copilot's working folder: {e}"))?;

        let mut cmd = command_for(cli);
        // No --no-auto-update: it makes the CLI ignore versions `copilot update`
        // has fetched and run the one first installed, so EchoIdeal would lag
        // behind the user's terminal (and the version its settings show).
        cmd.args([
            "--acp",
            "--available-tools=",
            "--deny-tool=shell",
            "--deny-tool=write",
            "--disable-builtin-mcps",
            "--no-custom-instructions",
            "--no-ask-user",
            "--disallow-temp-dir",
        ]);
        for server in user_mcp_servers() {
            cmd.arg("--disable-mcp-server").arg(server);
        }
        if let Some(model) = model {
            cmd.arg("--model").arg(model);
        }
        cmd.env("COPILOT_PLUGIN_DIR_ONLY", "true")
            .current_dir(&workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Couldn't start the Copilot CLI ({}): {e}", cli.display()))?;
        let stdin = child.stdin.take().ok_or("Copilot CLI has no stdin")?;
        let stdout = child.stdout.take().ok_or("Copilot CLI has no stdout")?;
        let stderr = child.stderr.take().ok_or("Copilot CLI has no stderr")?;

        let pending: PendingMap = Default::default();
        let streams: StreamMap = Default::default();
        let usage: UsageMap = Default::default();
        let alive = Arc::new(AtomicBool::new(true));
        let stderr_tail: Arc<std::sync::Mutex<VecDeque<String>>> = Default::default();
        let (to_agent_tx, mut to_agent_rx) = mpsc::unbounded_channel::<Value>();

        // Keep the last few stderr lines to explain a failure.
        {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut tail = lock(&tail);
                    tail.push_back(line);
                    if tail.len() > 20 {
                        tail.pop_front();
                    }
                }
            });
        }

        // Read the agent's messages: replies, streamed text and its requests.
        {
            let pending = pending.clone();
            let streams = streams.clone();
            let usage = usage.clone();
            let alive = alive.clone();
            let to_agent = to_agent_tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                    let method = msg.get("method").and_then(Value::as_str);
                    let id = msg.get("id").cloned();
                    match (method, id) {
                        // A reply to one of our requests.
                        (None, Some(id)) => {
                            let Some(id) = id.as_u64() else { continue };
                            let reply = match msg.get("error") {
                                Some(err) => Err(err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Copilot returned an error")
                                    .to_string()
                                    + &err
                                        .get("data")
                                        .map(|d| format!(" ({d})"))
                                        .unwrap_or_default()),
                                None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            if let Some(tx) = lock(&pending).remove(&id) {
                                let _ = tx.send(reply);
                            }
                        }
                        // A request from the agent. The only one it should send
                        // with no tools is a permission request: refuse it.
                        (Some(method), Some(id)) => {
                            let response = if method == "session/request_permission" {
                                let reject = msg
                                    .pointer("/params/options")
                                    .and_then(Value::as_array)
                                    .and_then(|opts| {
                                        opts.iter().find(|o| {
                                            o.get("kind")
                                                .and_then(Value::as_str)
                                                .is_some_and(|k| k.starts_with("reject"))
                                        })
                                    })
                                    .and_then(|o| o.get("optionId").cloned());
                                let outcome = match reject {
                                    Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                                    None => json!({ "outcome": "cancelled" }),
                                };
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } })
                            } else {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": format!("EchoIdeal doesn't support {method}") }
                                })
                            };
                            let _ = to_agent.send(response);
                        }
                        // A notification: streamed answer text.
                        (Some("session/update"), None) => {
                            let update = msg.pointer("/params/update");
                            let kind = update.and_then(|u| u.get("sessionUpdate")).and_then(Value::as_str);
                            if kind != Some("agent_message_chunk") || update.is_some_and(is_cli_notice) {
                                continue;
                            }
                            let text = update
                                .and_then(|u| u.get("content"))
                                .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                                .and_then(|c| c.get("text"))
                                .and_then(Value::as_str);
                            let session = msg.pointer("/params/sessionId").and_then(Value::as_str);
                            if let (Some(text), Some(session)) = (text, session) {
                                if let Some(tx) = lock(&streams).get(session) {
                                    let _ = tx.send(text.to_string());
                                }
                            }
                        }
                        // Copilot's runtime events: only what a session has cost.
                        (Some("github.com/copilot/sessionEvent"), None) => {
                            let params = msg.get("params");
                            let kind = params.and_then(|p| p.get("type")).and_then(Value::as_str);
                            let session = params.and_then(|p| p.get("sessionId")).and_then(Value::as_str);
                            if let (Some("session.usage_checkpoint"), Some(session)) = (kind, session) {
                                let data = params.and_then(|p| p.get("data"));
                                let total = SessionUsage {
                                    nano_aiu: data
                                        .and_then(|d| d.get("totalNanoAiu"))
                                        .and_then(Value::as_f64)
                                        .map(|n| n.max(0.0) as u64)
                                        .unwrap_or(0),
                                    premium_requests: data
                                        .and_then(|d| d.get("totalPremiumRequests"))
                                        .and_then(Value::as_f64)
                                        .unwrap_or(0.0),
                                };
                                // Totals for the session so far: the latest one counts.
                                lock(&usage).insert(session.to_string(), total);
                            }
                        }
                        _ => {}
                    }
                }
                // The process has gone: fail whatever is still waiting.
                alive.store(false, Ordering::SeqCst);
                for (_, tx) in lock(&pending).drain() {
                    let _ = tx.send(Err("The Copilot CLI stopped".into()));
                }
                lock(&streams).clear();
            });
        }

        let conn_stdin = Mutex::new(stdin);
        let conn = Arc::new(Connection {
            child: Mutex::new(child),
            stdin: conn_stdin,
            pending,
            streams,
            next_id: AtomicU64::new(1),
            alive,
            stderr_tail,
            key,
            workdir,
            supports_images: AtomicBool::new(false),
            spare_session: Mutex::new(None),
            models: std::sync::Mutex::new(None),
            usage,
        });

        // Writes the replies to the agent's own requests.
        {
            let conn = Arc::downgrade(&conn);
            tokio::spawn(async move {
                while let Some(msg) = to_agent_rx.recv().await {
                    let Some(conn) = conn.upgrade() else { break };
                    let _ = conn.write(&msg).await;
                }
            });
        }

        let init = conn
            .request(
                "initialize",
                json!({
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                        // Copilot's opt-in runtime events: the usage checkpoints
                        // the credit cap counts.
                        "_meta": { "github.com/copilot": { "events": ["session.usage_checkpoint"] } }
                    },
                    "clientInfo": { "name": "echoideal", "version": env!("CARGO_PKG_VERSION") }
                }),
                STARTUP_TIMEOUT,
            )
            .await?;
        let version = init.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(ACP_PROTOCOL_VERSION) {
            conn.shutdown().await;
            return Err(format!(
                "This Copilot CLI speaks a different protocol version ({}). Update it with `copilot update`.",
                version.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into())
            ));
        }
        let supports_images = init
            .pointer("/agentCapabilities/promptCapabilities/image")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        conn.supports_images.store(supports_images, Ordering::SeqCst);
        Ok(conn)
    }

    async fn write(&self, msg: &Value) -> Result<(), String> {
        let mut line = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&line).await.map_err(|e| format!("Couldn't reach the Copilot CLI: {e}"))?;
        stdin.flush().await.map_err(|e| format!("Couldn't reach the Copilot CLI: {e}"))
    }

    fn explain(&self, error: String) -> String {
        let tail = lock(&self.stderr_tail);
        match tail.iter().rev().find(|l| !l.trim().is_empty()) {
            Some(last) if !self.alive.load(Ordering::SeqCst) => format!("{error}: {last}"),
            _ => error,
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(self.explain("The Copilot CLI stopped".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        if let Err(e) = self
            .write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await
        {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply.map_err(|e| self.explain(e)),
            Ok(Err(_)) => Err(self.explain("The Copilot CLI stopped".into())),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(format!("Copilot didn't answer {method} in {}s", timeout.as_secs()))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params })).await
    }

    async fn new_session(&self) -> Result<String, String> {
        let result = self
            .request(
                "session/new",
                json!({ "cwd": self.workdir.to_string_lossy(), "mcpServers": [] }),
                SESSION_TIMEOUT,
            )
            .await
            .map_err(|e| {
                let lower = e.to_lowercase();
                if lower.contains("auth") || lower.contains("login") || lower.contains("sign in") {
                    format!("Sign in to GitHub Copilot first: run `copilot login` in a terminal. ({e})")
                } else {
                    e
                }
            })?;
        if let Some(models) = result.get("models") {
            *lock(&self.models) = Some(CopilotModels {
                models: parse_models(models.get("availableModels")),
                current: models.get("currentModelId").and_then(Value::as_str).map(String::from),
            });
        }
        result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| "Copilot didn't return a session".into())
    }

    /// A fresh session: the spare one if it's ready, otherwise a new one.
    async fn take_session(&self) -> Result<String, String> {
        if let Some(id) = self.spare_session.lock().await.take() {
            return Ok(id);
        }
        self.new_session().await
    }

    fn prepare_spare(self: &Arc<Self>) {
        let conn = self.clone();
        tokio::spawn(async move {
            let mut spare = conn.spare_session.lock().await;
            if spare.is_none() {
                if let Ok(id) = conn.new_session().await {
                    *spare = Some(id);
                }
            }
        });
    }

    async fn close_session(&self, session_id: &str) {
        lock(&self.streams).remove(session_id);
        let _ = self
            .request("session/close", json!({ "sessionId": session_id }), Duration::from_secs(10))
            .await;
    }

    async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.child.lock().await.kill().await;
    }
}

/// The running connection, started (or restarted) to match the settings.
async fn connection(
    app: &AppHandle,
    state: &CopilotState,
    cli_path: Option<&str>,
    model: Option<&str>,
) -> Result<Arc<Connection>, String> {
    let model = model.map(str::trim).filter(|m| !m.is_empty() && *m != "auto");
    if let Some(m) = model {
        if !valid_model(m) {
            return Err(format!("\"{m}\" isn't a Copilot model id."));
        }
    }
    let cli = find_cli(cli_path)?;
    let key = format!("{}|{}", cli.display(), model.unwrap_or(""));

    let mut slot = state.conn.lock().await;
    if let Some(conn) = slot.as_ref() {
        if conn.alive.load(Ordering::SeqCst) && conn.key == key {
            return Ok(conn.clone());
        }
        conn.shutdown().await;
        *slot = None;
    }
    let workdir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| e.to_string())?
        .join("copilot-workdir");
    let conn = Connection::start(&cli, model, key, workdir).await?;
    *slot = Some(conn.clone());
    Ok(conn)
}

/// Runs one prompt on a fresh session, sending the answer's text to
/// `text_tx` as it streams. `on_session` learns the session id, so the
/// prompt can be cancelled. Resolves with Copilot's stop reason, alongside
/// what the answer cost (also when it failed or was cancelled part-way).
async fn ask(
    conn: &Arc<Connection>,
    prompt: Vec<Value>,
    text_tx: mpsc::UnboundedSender<String>,
    on_session: impl FnOnce(&str),
) -> (Result<String, String>, SessionUsage) {
    let session_id = match conn.take_session().await {
        Ok(id) => id,
        Err(e) => return (Err(e), SessionUsage::default()),
    };
    // Have the next request's session ready while this one runs.
    conn.prepare_spare();
    lock(&conn.streams).insert(session_id.clone(), text_tx);
    on_session(&session_id);

    // No real timeout: a long answer can take a while, and the user can cancel.
    let result = conn
        .request(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": prompt }),
            Duration::from_secs(60 * 30),
        )
        .await;
    // Also drops the text sender, which ends the caller's stream.
    conn.close_session(&session_id).await;
    let usage = lock(&conn.usage).remove(&session_id).unwrap_or_default();

    let result = result.and_then(|reply| {
        let stop = reply
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        match stop.as_str() {
            "refusal" => Err("Copilot declined to answer.".into()),
            _ => Ok(stop),
        }
    });
    (result, usage)
}

fn prompt_blocks(system_prompt: &str, history: &[HistoryMessage], user_message: &str, images: &[String]) -> Vec<Value> {
    let mut prompt = vec![json!({
        "type": "text",
        "text": build_prompt(system_prompt, history, user_message)
    })];
    for image in images {
        prompt.push(json!({ "type": "image", "mimeType": image_mime(image), "data": image }));
    }
    prompt
}

fn build_prompt(system_prompt: &str, history: &[HistoryMessage], user_message: &str) -> String {
    let mut text = String::from(
        "You are answering inside EchoIdeal, a desktop meeting and screen assistant, not working as a coding agent. \
         You have no tools and no files: reply directly with text, following the instructions below.\n\n",
    );
    if !system_prompt.trim().is_empty() {
        text.push_str("<instructions>\n");
        text.push_str(system_prompt.trim());
        text.push_str("\n</instructions>\n\n");
    }
    let turns: Vec<_> = history
        .iter()
        .filter(|m| !m.content.trim().is_empty() && (m.role == "user" || m.role == "assistant"))
        .collect();
    if !turns.is_empty() {
        text.push_str("<conversation_so_far>\n");
        for m in turns {
            text.push_str(if m.role == "user" { "User: " } else { "Assistant: " });
            text.push_str(m.content.trim());
            text.push_str("\n\n");
        }
        text.push_str("</conversation_so_far>\n\n");
    }
    text.push_str(user_message);
    text
}

// ---------- commands ----------

/// Whether the Copilot CLI is installed, where, and which version.
#[tauri::command]
pub async fn copilot_status(cli_path: Option<String>) -> CopilotStatus {
    let cli = match find_cli(cli_path.as_deref()) {
        Ok(cli) => cli,
        Err(error) => {
            return CopilotStatus { installed: false, path: None, version: None, error: Some(error) };
        }
    };
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        command_for(&cli).arg("--version").stdin(Stdio::null()).output(),
    )
    .await;
    let (version, error) = match output {
        Ok(Ok(out)) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let version = text
                .split_whitespace()
                .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
                .map(|v| v.trim_end_matches('.').to_string());
            (version, None)
        }
        Ok(Ok(out)) => (None, Some(String::from_utf8_lossy(&out.stderr).trim().to_string())),
        Ok(Err(e)) => (None, Some(format!("Couldn't run the Copilot CLI: {e}"))),
        Err(_) => (None, Some("The Copilot CLI didn't respond.".into())),
    };
    CopilotStatus {
        installed: error.is_none(),
        path: Some(cli.display().to_string()),
        version,
        error,
    }
}

/// The models this Copilot account can use, with their cost.
#[tauri::command]
pub async fn copilot_models(
    app: AppHandle,
    state: State<'_, CopilotState>,
    cli_path: Option<String>,
    model: Option<String>,
) -> Result<CopilotModels, String> {
    let conn = connection(&app, &state, cli_path.as_deref(), model.as_deref()).await?;
    if lock(&conn.models).is_none() {
        // Opening a session is what reports the models; keep it as the spare.
        let id = conn.new_session().await?;
        let mut spare = conn.spare_session.lock().await;
        if spare.is_none() {
            *spare = Some(id);
        } else {
            drop(spare);
            conn.close_session(&id).await;
        }
    }
    let models = lock(&conn.models);
    let models = models.as_ref().ok_or("Copilot didn't list any models")?;
    Ok(CopilotModels { models: models.models.clone(), current: models.current.clone() })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRequest {
    request_id: String,
    cli_path: Option<String>,
    model: Option<String>,
    /// Monthly cap in AI credits; none for no cap.
    credit_cap: Option<f64>,
    /// The user's local month, "2026-12", which the cap counts within.
    month: String,
    system_prompt: String,
    user_message: String,
    history: Vec<HistoryMessage>,
    images: Vec<String>,
}

/// Sends one prompt and streams the answer as `copilot_stream_chunk` events
/// tagged with its request id, ending with a `done` event. Resolves with
/// Copilot's stop reason.
#[tauri::command]
pub async fn copilot_prompt(
    app: AppHandle,
    state: State<'_, CopilotState>,
    request: PromptRequest,
) -> Result<String, String> {
    let request_id = request.request_id.clone();
    let result = run_prompt(&app, &state, request).await;
    let _ = app.emit(
        STREAM_EVENT,
        StreamChunk {
            request_id,
            text: None,
            done: true,
            error: result.as_ref().err().cloned(),
        },
    );
    result
}

async fn run_prompt(app: &AppHandle, state: &CopilotState, request: PromptRequest) -> Result<String, String> {
    let PromptRequest {
        request_id,
        cli_path,
        model,
        credit_cap,
        month,
        system_prompt,
        user_message,
        history,
        images,
    } = request;
    if !valid_month(&month) {
        return Err(format!("\"{month}\" isn't a month"));
    }
    let ledger_file = ledger_path(app)?;
    {
        let _guard = lock(&state.ledger);
        if let Some(reason) = read_ledger(&ledger_file, &month).over_cap(credit_cap) {
            return Err(reason);
        }
    }

    let conn = connection(app, state, cli_path.as_deref(), model.as_deref()).await?;
    if !images.is_empty() && !conn.supports_images.load(Ordering::SeqCst) {
        return Err("This Copilot CLI doesn't accept images.".into());
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let forward = {
        let app = app.clone();
        let request_id = request_id.clone();
        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                let chunk = StreamChunk { request_id: request_id.clone(), text: Some(text), done: false, error: None };
                let _ = app.emit(STREAM_EVENT, chunk);
            }
        })
    };

    let prompt = prompt_blocks(&system_prompt, &history, &user_message, &images);
    let (result, usage) = ask(&conn, prompt, tx, |session_id| {
        lock(&state.active).insert(request_id.clone(), (conn.clone(), session_id.to_string()));
    })
    .await;
    lock(&state.active).remove(&request_id);

    // Count what it cost, even if it failed or was cancelled part-way.
    if usage != SessionUsage::default() {
        let _guard = lock(&state.ledger);
        let mut ledger = read_ledger(&ledger_file, &month);
        ledger.add(usage);
        if let Err(e) = write_ledger(&ledger_file, &ledger) {
            eprintln!("{e}");
        }
    }

    // Every text event goes out before the caller's done event.
    let _ = forward.await;
    result
}

/// What Copilot has cost through EchoIdeal in `month` ("2026-12").
#[tauri::command]
pub fn copilot_usage(app: AppHandle, state: State<'_, CopilotState>, month: String) -> Result<CopilotUsage, String> {
    if !valid_month(&month) {
        return Err(format!("\"{month}\" isn't a month"));
    }
    let _guard = lock(&state.ledger);
    Ok(read_ledger(&ledger_path(&app)?, &month).summary())
}

/// Stops a prompt started by `copilot_prompt`.
#[tauri::command]
pub async fn copilot_cancel(state: State<'_, CopilotState>, request_id: String) -> Result<(), String> {
    let active = lock(&state.active).get(&request_id).cloned();
    if let Some((conn, session_id)) = active {
        conn.notify("session/cancel", json!({ "sessionId": session_id })).await?;
    }
    Ok(())
}

/// Stops the Copilot CLI, e.g. when another provider is chosen.
#[tauri::command]
pub async fn copilot_stop(state: State<'_, CopilotState>) -> Result<(), String> {
    if let Some(conn) = state.conn.lock().await.take() {
        conn.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_puts_instructions_and_history_before_the_message() {
        let history = vec![
            HistoryMessage { role: "user".into(), content: "What's our Q3 target?".into() },
            HistoryMessage { role: "assistant".into(), content: "$2M.".into() },
            HistoryMessage { role: "system".into(), content: "ignored".into() },
        ];
        let text = build_prompt("Be brief.", &history, "And Q4?");
        let instructions = text.find("<instructions>\nBe brief.\n</instructions>").unwrap();
        let conversation = text.find("User: What's our Q3 target?\n\nAssistant: $2M.").unwrap();
        assert!(instructions < conversation);
        assert!(text.ends_with("And Q4?"));
        assert!(!text.contains("ignored"));
    }

    #[test]
    fn prompt_without_history_or_instructions_is_just_the_message() {
        let text = build_prompt("  ", &[], "Hi");
        assert!(!text.contains("<instructions>"));
        assert!(!text.contains("<conversation_so_far>"));
        assert!(text.ends_with("Hi"));
    }

    #[test]
    fn model_ids_are_checked_before_reaching_the_command_line() {
        assert!(valid_model("claude-sonnet-5.5"));
        assert!(valid_model("gpt-6.1-sol"));
        assert!(!valid_model("x & del *"));
        assert!(!valid_model("a\"b"));
    }

    #[test]
    fn duplicate_models_keep_the_entry_with_a_cost() {
        let available = json!([
            { "modelId": "auto", "name": "Auto" },
            { "modelId": "auto", "name": "Auto", "_meta": { "copilotUsage": "1x" } },
            { "modelId": "claude-opus-5.5", "name": "Claude Opus 5.5", "_meta": { "copilotUsage": "15x" } }
        ]);
        let models = parse_models(Some(&available));
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].usage.as_deref(), Some("1x"));
        assert_eq!(models[1].usage.as_deref(), Some("15x"));
    }

    /// Sends one real prompt, with an image, through the installed and
    /// signed-in Copilot CLI. It costs Copilot credits, so it only runs on
    /// request: `cargo test --lib copilot::tests::live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "sends a real prompt on the signed-in Copilot account"]
    async fn live_prompt_streams_an_answer_about_an_image() {
        // A 64×64 red PNG.
        const RED_SQUARE: &str = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAe0lEQVR4nO3PQQ0AIBDAsBPBG/+iEIMIHg3Jkgno5qz9dcMFDWhBA1rQgBY0oAUNaEEDWtCAFjSgBQ1oQQNa0IAWNKAFDWhBA1rQgBY0oAUNaEEDWtCAFjSgBQ1oQQNa0IAWNKAFDWhBA1rQgBY0oAUNaEEDWtCAFjx2Aezx4PEh+S7MAAAAAElFTkSuQmCC";
        // COPILOT_TEST_MODEL picks a model; Copilot's own choice otherwise.
        let model = std::env::var("COPILOT_TEST_MODEL").ok();
        let cli = find_cli(None).expect("the Copilot CLI is installed");
        let workdir = std::env::temp_dir().join("echoideal-copilot-test");
        let started = std::time::Instant::now();
        let conn = Connection::start(&cli, model.as_deref(), "test".into(), workdir).await.expect("starts");
        eprintln!("started in {:?}; images: {}", started.elapsed(), conn.supports_images.load(Ordering::SeqCst));

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let prompt = prompt_blocks(
            "Answer in one short line.",
            &[],
            "What colour is the attached image? Then list the files in your current folder, if you can.",
            &[RED_SQUARE.to_string()],
        );
        let asked = std::time::Instant::now();
        let collect = tokio::spawn(async move {
            let mut first: Option<std::time::Duration> = None;
            let mut text = String::new();
            while let Some(chunk) = rx.recv().await {
                first.get_or_insert(asked.elapsed());
                text.push_str(&chunk);
            }
            (first, text)
        });
        let (result, usage) = ask(&conn, prompt, tx, |_| {}).await;
        let stop = result.expect("answers");
        let (first, text) = collect.await.unwrap();
        eprintln!("stop: {stop}; first text after {first:?}; done after {:?}\nanswer: {text}", asked.elapsed());
        eprintln!("cost: {:.4} AI credits, {} premium requests", usage.nano_aiu as f64 / NANO_AIU_PER_CREDIT, usage.premium_requests);
        assert!(usage.nano_aiu > 0 || usage.premium_requests > 0.0, "Copilot reported no usage");
        conn.shutdown().await;

        assert_eq!(stop, "end_turn");
        assert!(text.to_lowercase().contains("red"), "answer: {text}");
    }

    #[test]
    fn copilot_notices_are_not_part_of_the_answer() {
        let notice = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Info: Disabled tools: create, edit" }
        });
        let answer = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Info: the meeting starts at 3." },
            "messageId": "cebe308e"
        });
        assert!(is_cli_notice(&notice));
        assert!(!is_cli_notice(&answer), "answer text starting with Info: stays");
    }

    #[test]
    fn a_new_month_starts_from_zero() {
        let mut ledger = UsageLedger::default().for_month("2026-12");
        ledger.add(SessionUsage { nano_aiu: 2_500_000_000, premium_requests: 1.0 });
        assert_eq!(ledger.clone().for_month("2026-12").answers, 1);
        let january = ledger.for_month("2027-01");
        assert_eq!((january.credits(), january.answers), (0.0, 0));
    }

    #[test]
    fn the_cap_refuses_answers_once_it_is_used_up() {
        let mut ledger = UsageLedger::default().for_month("2026-12");
        ledger.add(SessionUsage { nano_aiu: 9_900_000_000, premium_requests: 0.0 });
        assert!(ledger.over_cap(Some(10.0)).is_none(), "9.9 of 10 leaves room");
        assert!(ledger.over_cap(None).is_none(), "no cap");
        assert!(ledger.over_cap(Some(0.0)).is_none(), "0 means no cap");
        // Soft cap: the answer that crosses it was allowed; the next isn't.
        ledger.add(SessionUsage { nano_aiu: 350_000_000, premium_requests: 0.0 });
        let reason = ledger.over_cap(Some(10.0)).expect("over");
        assert!(reason.contains("10.25 of the 10 AI credits"), "{reason}");
    }

    #[test]
    fn months_must_look_like_year_dash_month() {
        assert!(valid_month("2026-12"));
        assert!(!valid_month("2026/12"));
        assert!(!valid_month("../x.js"));
    }

    #[test]
    fn image_type_is_read_from_the_data() {
        assert_eq!(image_mime("iVBORw0KGgo"), "image/png");
        assert_eq!(image_mime("/9j/4AAQ"), "image/jpeg");
        assert_eq!(image_mime("UklGRh"), "image/webp");
    }
}
