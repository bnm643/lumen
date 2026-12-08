// SPDX-License-Identifier: Apache-2.0

//! Opt-in Unix socket at `$XDG_RUNTIME_DIR/lumen/control.sock`.
//!
//! A process on this machine sends one JSON object per line and reads one
//! JSON object back. The directory is mode 0700 and the socket is mode 0600.
//! A peer with a different uid is rejected. `control_socket` defaults to
//! false, so the socket stays closed until the config turns it on.

use crate::session::folder_path_ok;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot, Notify};

pub const NOT_RUNNING: &str = "Lumen is not running, or the control socket is disabled.";

const FOLDER_ERROR: &str = "folder must be an absolute path, not empty, relative, or home";

#[derive(Clone, Debug)]
pub struct Request {
    pub cmd: String,
    pub thread: Option<u64>,
    pub harness: String,
    pub machine: String,
    pub folder: String,
    pub title: String,
    pub prompt: String,
    pub model: String,
    pub endpoint: String,
    pub since: u64,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            cmd: String::new(),
            thread: None,
            harness: String::new(),
            machine: String::new(),
            folder: String::new(),
            title: String::new(),
            prompt: String::new(),
            model: String::new(),
            endpoint: String::new(),
            since: 0,
        }
    }
}

#[derive(Clone)]
pub struct Reply {
    slot: Arc<std::sync::Mutex<Option<oneshot::Sender<Value>>>>,
    flushed: Arc<std::sync::Mutex<Option<oneshot::Receiver<()>>>>,
}

impl Reply {
    pub fn send(self, value: Value) {
        if let Ok(mut slot) = self.slot.lock() {
            if let Some(tx) = slot.take() {
                let _ = tx.send(value);
            }
        }
    }

    /// Receiver that completes after the socket write for this reply.
    pub fn take_flushed(&self) -> Option<oneshot::Receiver<()>> {
        self.flushed.lock().ok().and_then(|mut slot| slot.take())
    }
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Reply")
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub request: Request,
    pub reply: Reply,
}

pub struct Guard {
    path: PathBuf,
    shutdown: Arc<Notify>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        let _ = fs::remove_file(&self.path);
    }
}

pub fn socket_path() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())?;
    Ok(PathBuf::from(runtime).join("lumen").join("control.sock"))
}

/// Empty, relative, `$HOME`, the home directory itself, and `..` are rejected.
pub fn reject_folder(path: &str, home: &str) -> Option<&'static str> {
    if !folder_path_ok(path) {
        return Some(FOLDER_ERROR);
    }
    let home = home.trim().trim_end_matches('/');
    let trimmed = path.trim().trim_end_matches('/');
    if !home.is_empty() && trimmed == home {
        return Some(FOLDER_ERROR);
    }
    None
}

fn home_dir() -> String {
    std::env::var("HOME").unwrap_or_default()
}

pub fn failure(error: impl Into<String>) -> Value {
    json!({ "ok": false, "error": error.into() })
}

pub fn success(mut fields: Value) -> Value {
    if let Some(map) = fields.as_object_mut() {
        map.insert("ok".into(), json!(true));
        fields
    } else {
        json!({ "ok": true })
    }
}

#[derive(Debug, Deserialize)]
struct RawRequest {
    cmd: String,
    #[serde(default)]
    thread: Option<u64>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    since: Option<u64>,
}

pub fn parse_request(line: &str) -> Result<Request, String> {
    let raw: RawRequest = serde_json::from_str(line.trim())
        .map_err(|_| "request must be one JSON object".to_string())?;
    let cmd = raw.cmd.trim().to_string();
    let harness = raw.harness.unwrap_or_default().trim().to_string();
    let machine = raw.machine.unwrap_or_default().trim().to_string();
    let folder = raw.folder.unwrap_or_default().trim().to_string();
    let title = raw.title.unwrap_or_default().trim().to_string();
    let prompt = raw.prompt.unwrap_or_default();
    let model = raw.model.unwrap_or_default().trim().to_string();
    let endpoint = raw.endpoint.unwrap_or_default().trim().to_string();
    let request = Request {
        cmd: cmd.clone(),
        thread: raw.thread,
        harness,
        machine,
        folder,
        title,
        prompt,
        model,
        endpoint,
        since: raw.since.unwrap_or(0),
    };
    match cmd.as_str() {
        "list" | "list-models" | "status" | "quit" | "focus" => Ok(request),
        "new" => {
            if request.harness.is_empty() {
                return Err("harness is required".into());
            }
            if request.machine.is_empty() {
                return Err("machine is required".into());
            }
            if request.folder.is_empty() {
                return Err("folder is required".into());
            }
            if let Some(error) = reject_folder(&request.folder, &home_dir()) {
                return Err(error.into());
            }
            Ok(request)
        }
        "send" => {
            if request.thread.is_none() {
                return Err("thread is required".into());
            }
            if request.prompt.trim().is_empty() {
                return Err("prompt is required".into());
            }
            Ok(request)
        }
        "tail" | "stop" | "close" => {
            if request.thread.is_none() {
                return Err("thread is required".into());
            }
            Ok(request)
        }
        _ => Err(format!("unknown command {cmd}")),
    }
}

pub fn allow_peer(peer: u32, mine: u32) -> bool {
    peer == mine
}

fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn peer_uid(fd: std::os::unix::io::RawFd) -> std::io::Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}

fn peer_allowed(stream: &tokio::net::UnixStream) -> bool {
    use std::os::unix::io::AsRawFd;
    match peer_uid(stream.as_raw_fd()) {
        Ok(uid) => allow_peer(uid, current_uid()),
        Err(_) => false,
    }
}

pub fn prepare(path: &Path) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| "control socket path has no directory".to_string())?;
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let mut perms = fs::metadata(dir)
        .map_err(|err| err.to_string())?
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o700);
    fs::set_permissions(dir, perms).map_err(|err| err.to_string())?;
    if path.exists() {
        fs::remove_file(path)
            .map_err(|err| format!("could not remove stale control socket: {err}"))?;
    }
    Ok(())
}

fn restrict(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|err| err.to_string())?
        .permissions();
    perms.set_mode(0o600);
    fs::set_permissions(path, perms).map_err(|err| err.to_string())
}

pub fn mode_bits(path: &Path) -> Result<u32, String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)
        .map_err(|err| err.to_string())?
        .permissions()
        .mode();
    Ok(mode & 0o777)
}

/// Bind `path`, replacing a stale socket file. The returned guard removes it.
pub fn listen(path: PathBuf, incoming: mpsc::UnboundedSender<Job>) -> Result<Guard, String> {
    prepare(&path)?;
    let listener = UnixListener::bind(&path).map_err(|err| format!("control socket: {err}"))?;
    restrict(&path)?;
    let shutdown = Arc::new(Notify::new());
    let flag = shutdown.clone();
    let cleanup = path.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = flag.notified() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    if !peer_allowed(&stream) {
                        let _ = refuse(stream).await;
                        continue;
                    }
                    let incoming = incoming.clone();
                    tokio::spawn(async move {
                        let _ = talk(stream, incoming).await;
                    });
                }
            }
        }
        let _ = fs::remove_file(&cleanup);
    });
    Ok(Guard { path, shutdown })
}

async fn refuse(stream: tokio::net::UnixStream) {
    let mut stream = stream;
    let line = serde_json::to_string(&failure("control socket refused this user"))
        .unwrap_or_else(|_| "{\"ok\":false}".into());
    let _ = stream.write_all(format!("{line}\n").as_bytes()).await;
}

async fn talk(stream: tokio::net::UnixStream, incoming: mpsc::UnboundedSender<Job>) {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = tokio::io::BufReader::new(read).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            _ => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        if line.len() > 256 * 1024 {
            let _ = write_value(&mut write, &failure("request is too large")).await;
            continue;
        }
        let request = match parse_request(&line) {
            Ok(request) => request,
            Err(error) => {
                let _ = write_value(&mut write, &failure(error)).await;
                continue;
            }
        };
        let (tx, rx) = oneshot::channel();
        let (flushed_tx, flushed_rx) = oneshot::channel();
        let job = Job {
            request,
            reply: Reply {
                slot: Arc::new(std::sync::Mutex::new(Some(tx))),
                flushed: Arc::new(std::sync::Mutex::new(Some(flushed_rx))),
            },
        };
        if incoming.send(job).is_err() {
            let _ = write_value(&mut write, &failure(NOT_RUNNING)).await;
            break;
        }
        let value = match rx.await {
            Ok(value) => value,
            Err(_) => failure(NOT_RUNNING),
        };
        let wrote = write_value(&mut write, &value).await.is_ok();
        let _ = flushed_tx.send(());
        if !wrote {
            break;
        }
    }
}

async fn write_value<W>(write: &mut W, value: &Value) -> std::io::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let line = serde_json::to_string(value).unwrap_or_else(|_| "{\"ok\":false}".into());
    write.write_all(format!("{line}\n").as_bytes()).await?;
    write.flush().await
}

#[derive(Clone, Debug)]
pub struct Cli {
    pub request: Request,
    pub follow: bool,
    pub help: bool,
    pub dry_run: bool,
    pub force: bool,
}

pub fn parse_cli(args: &[String]) -> Result<Cli, String> {
    if args.is_empty() {
        return Err(usage());
    }
    if args.first().map(String::as_str) == Some("help")
        || args.iter().any(|arg| arg == "--help" || arg == "-h")
    {
        return Ok(Cli {
            request: Request::default(),
            follow: false,
            help: true,
            dry_run: false,
            force: false,
        });
    }
    let mut args = args.iter().map(String::as_str).peekable();
    let Some(cmd) = args.next() else {
        return Err(usage());
    };
    let mut follow = false;
    let mut dry_run = false;
    let mut force = false;
    let mut since = 0_u64;
    let mut harness = String::new();
    let mut machine = String::new();
    let mut folder = String::new();
    let mut title = String::new();
    let mut prompt = String::new();
    let mut model = String::new();
    let mut endpoint = String::new();
    let mut words = Vec::new();
    while let Some(arg) = args.next() {
        match arg {
            "--follow" => follow = true,
            "--dry-run" => dry_run = true,
            "--force" => force = true,
            "--since" => {
                let value = args
                    .next()
                    .ok_or_else(|| "missing value for --since".to_string())?;
                since = value
                    .parse()
                    .map_err(|_| "since must be a number".to_string())?;
            }
            "--harness" => {
                harness = args
                    .next()
                    .ok_or_else(|| "missing value for --harness".to_string())?
                    .to_string();
            }
            "--machine" => {
                machine = args
                    .next()
                    .ok_or_else(|| "missing value for --machine".to_string())?
                    .to_string();
            }
            "--folder" => {
                folder = args
                    .next()
                    .ok_or_else(|| "missing value for --folder".to_string())?
                    .to_string();
            }
            "--title" => {
                title = args
                    .next()
                    .ok_or_else(|| "missing value for --title".to_string())?
                    .to_string();
            }
            "--prompt" => {
                prompt = args
                    .next()
                    .ok_or_else(|| "missing value for --prompt".to_string())?
                    .to_string();
            }
            "--model" => {
                model = args
                    .next()
                    .ok_or_else(|| "missing value for --model".to_string())?
                    .to_string();
            }
            "--endpoint" => {
                endpoint = args
                    .next()
                    .ok_or_else(|| "missing value for --endpoint".to_string())?
                    .to_string();
            }
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            other => words.push(other.to_string()),
        }
    }
    if follow && cmd != "tail" {
        return Err("--follow is only valid for tail".into());
    }
    if dry_run && !matches!(cmd, "open" | "restart") {
        return Err("--dry-run is only valid for open and restart".into());
    }
    if force && cmd != "quit" {
        return Err("--force is only valid for quit".into());
    }
    let mut thread = None;
    match cmd {
        "list" | "list-models" | "open" | "quit" | "restart" => {
            if !words.is_empty() {
                return Err(usage());
            }
        }
        "status" => {
            if words.len() > 1 {
                return Err(usage());
            }
            thread = words.first().map(|text| parse_id(text)).transpose()?;
        }
        "new" => {
            if !words.is_empty() {
                return Err(usage());
            }
        }
        "send" => {
            if words.is_empty() {
                return Err("thread is required".into());
            }
            thread = Some(parse_id(&words[0])?);
            if prompt.is_empty() {
                prompt = words[1..].join(" ");
            }
        }
        "tail" | "stop" | "close" => {
            if words.len() != 1 {
                return Err("thread is required".into());
            }
            thread = Some(parse_id(&words[0])?);
        }
        other => return Err(format!("unknown command {other}")),
    }
    Ok(Cli {
        request: Request {
            cmd: cmd.into(),
            thread,
            harness,
            machine,
            folder,
            title,
            prompt,
            model,
            endpoint,
            since,
        },
        follow,
        help: false,
        dry_run,
        force,
    })
}

fn parse_id(text: &str) -> Result<u64, String> {
    text.parse()
        .map_err(|_| format!("thread must be a number, got {text}"))
}

fn usage() -> String {
    "\
Usage:
  lumen ctl help
  lumen ctl list
  lumen ctl list-models
  lumen ctl new --harness NAME --machine local --folder PATH [--model ID] [--endpoint ID] [--title TEXT] [--prompt TEXT]
  lumen ctl send THREAD PROMPT
  lumen ctl status [THREAD]
  lumen ctl tail THREAD [--since N] [--follow]
  lumen ctl stop THREAD
  lumen ctl close THREAD
  lumen ctl open [--dry-run]
  lumen ctl quit [--force]
  lumen ctl restart [--dry-run]"
        .into()
}

pub fn ctl(args: &[String]) -> i32 {
    let cli = match parse_cli(args) {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    if cli.help {
        println!("{}", usage());
        return 0;
    }
    match cli.request.cmd.as_str() {
        "open" => return open_command(cli.dry_run),
        "quit" => return quit_command(cli.force),
        "restart" => return restart_command(cli.dry_run),
        _ => {}
    }
    talk_socket(&cli)
}

fn talk_socket(cli: &Cli) -> i32 {
    let path = match socket_path() {
        Ok(path) => path,
        Err(_) => {
            eprintln!("{NOT_RUNNING}");
            return 1;
        }
    };
    let stream = match std::os::unix::net::UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(_) => {
            eprintln!("{NOT_RUNNING}");
            return 1;
        }
    };
    if let Err(error) = stream.set_read_timeout(Some(Duration::from_secs(30))) {
        eprintln!("{error}");
        return 1;
    }
    let mut reader = std::io::BufReader::new(stream);
    let mut since = cli.request.since;
    loop {
        let mut request = cli.request.clone();
        request.since = since;
        let line = match serde_json::to_string(&request_json(&request)) {
            Ok(line) => line,
            Err(error) => {
                eprintln!("{error}");
                return 1;
            }
        };
        if let Err(error) = write_line(reader.get_mut(), &line) {
            eprintln!("{error}");
            return 1;
        }
        let mut response = String::new();
        match reader.read_line(&mut response) {
            Ok(0) => {
                eprintln!("{NOT_RUNNING}");
                return 1;
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("{error}");
                return 1;
            }
        }
        let value: Value = match serde_json::from_str(response.trim()) {
            Ok(value) => value,
            Err(_) => {
                eprintln!("control socket returned malformed JSON");
                return 1;
            }
        };
        let ok = value
            .get("ok")
            .and_then(|item| item.as_bool())
            .unwrap_or(false);
        if !ok || !cli.follow {
            println!(
                "{}",
                serde_json::to_string(&value).unwrap_or_else(|_| response.trim().into())
            );
            return if ok { 0 } else { 1 };
        }
        let events = value
            .get("events")
            .and_then(|item| item.as_array())
            .map(|items| items.len())
            .unwrap_or(0);
        if events > 0 {
            println!("{}", serde_json::to_string(&value).unwrap_or_default());
        }
        if let Some(cursor) = value.get("cursor").and_then(|item| item.as_u64()) {
            since = cursor;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn request_json(request: &Request) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("cmd".into(), json!(request.cmd));
    if let Some(thread) = request.thread {
        map.insert("thread".into(), json!(thread));
    }
    if !request.harness.is_empty() {
        map.insert("harness".into(), json!(request.harness));
    }
    if !request.machine.is_empty() {
        map.insert("machine".into(), json!(request.machine));
    }
    if !request.folder.is_empty() {
        map.insert("folder".into(), json!(request.folder));
    }
    if !request.title.is_empty() {
        map.insert("title".into(), json!(request.title));
    }
    if !request.prompt.is_empty() {
        map.insert("prompt".into(), json!(request.prompt));
    }
    if !request.model.is_empty() {
        map.insert("model".into(), json!(request.model));
    }
    if !request.endpoint.is_empty() {
        map.insert("endpoint".into(), json!(request.endpoint));
    }
    if request.since != 0 {
        map.insert("since".into(), json!(request.since));
    }
    Value::Object(map)
}

fn write_line(stream: &mut std::os::unix::net::UnixStream, line: &str) -> std::io::Result<()> {
    stream.write_all(format!("{line}\n").as_bytes())?;
    stream.flush()
}

const SESSION_KEYS: &[&str] = &[
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_SESSION_TYPE",
];

/// One harness the controller may name, with the models already known for it.
#[derive(Clone, Debug)]
pub struct HarnessChoice {
    pub id: String,
    pub label: String,
    pub accepts_endpoints: bool,
    pub accepts_native: bool,
    pub native: Vec<String>,
}

/// One configured endpoint and the model ids known for it.
#[derive(Clone, Debug)]
pub struct EndpointChoice {
    pub id: String,
    pub label: String,
    pub base_url: String,
    pub models: Vec<String>,
}

/// Harnesses and endpoints a `new` request is checked against.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub harnesses: Vec<HarnessChoice>,
    pub endpoints: Vec<EndpointChoice>,
}

/// The model and endpoint stored on a thread. Empty means the harness default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSelection {
    pub harness_id: String,
    pub harness_label: String,
    pub model: String,
    pub endpoint_id: String,
    pub base_url: String,
}

/// Resolve `harness`, `endpoint`, and `model` against the catalog.
///
/// An empty catalog accepts a harness name with no model and no endpoint, so
/// the headless test double can start without a window. A non-empty catalog
/// rejects unknown names. Neither field is filled from a window picker.
pub fn resolve_selection(
    catalog: &Catalog,
    harness: &str,
    endpoint: &str,
    model: &str,
) -> Result<ResolvedSelection, String> {
    let harness = harness.trim();
    let endpoint = endpoint.trim();
    let model = model.trim();
    if catalog.harnesses.is_empty() {
        if !endpoint.is_empty() {
            return Err("unknown endpoint".into());
        }
        if !model.is_empty() {
            return Err("unknown model".into());
        }
        return Ok(ResolvedSelection {
            harness_id: harness.into(),
            harness_label: harness.into(),
            model: String::new(),
            endpoint_id: String::new(),
            base_url: String::new(),
        });
    }
    let choice = catalog
        .harnesses
        .iter()
        .find(|item| item.id == harness || item.label == harness)
        .ok_or_else(|| "unknown harness".to_string())?;
    if endpoint.is_empty() && model.is_empty() {
        return Ok(ResolvedSelection {
            harness_id: choice.id.clone(),
            harness_label: choice.label.clone(),
            model: String::new(),
            endpoint_id: String::new(),
            base_url: String::new(),
        });
    }
    if !endpoint.is_empty() {
        if !choice.accepts_endpoints {
            return Err("harness does not use endpoints".into());
        }
        let found = catalog
            .endpoints
            .iter()
            .find(|item| item.id == endpoint || item.label == endpoint)
            .ok_or_else(|| "unknown endpoint".to_string())?;
        if !model.is_empty() && !found.models.iter().any(|item| item == model) {
            return Err("unknown model".into());
        }
        return Ok(ResolvedSelection {
            harness_id: choice.id.clone(),
            harness_label: choice.label.clone(),
            model: model.into(),
            endpoint_id: found.id.clone(),
            base_url: found.base_url.clone(),
        });
    }
    if choice.accepts_native && choice.native.iter().any(|item| item == model) {
        return Ok(ResolvedSelection {
            harness_id: choice.id.clone(),
            harness_label: choice.label.clone(),
            model: model.into(),
            endpoint_id: String::new(),
            base_url: String::new(),
        });
    }
    if choice.accepts_endpoints {
        let hits: Vec<&EndpointChoice> = catalog
            .endpoints
            .iter()
            .filter(|item| item.models.iter().any(|known| known == model))
            .collect();
        if hits.len() == 1 {
            return Ok(ResolvedSelection {
                harness_id: choice.id.clone(),
                harness_label: choice.label.clone(),
                model: model.into(),
                endpoint_id: hits[0].id.clone(),
                base_url: hits[0].base_url.clone(),
            });
        }
        if hits.len() > 1 {
            return Err("endpoint is required".into());
        }
    }
    Err("unknown model".into())
}

/// Rows a controller can pass back to `new`.
pub fn list_model_rows(catalog: &Catalog) -> Vec<Value> {
    let mut rows = Vec::new();
    for harness in &catalog.harnesses {
        if harness.accepts_endpoints {
            for endpoint in &catalog.endpoints {
                if endpoint.models.is_empty() {
                    rows.push(json!({
                        "harness": harness.id,
                        "endpoint": endpoint.id,
                        "model": "",
                    }));
                } else {
                    for model in &endpoint.models {
                        rows.push(json!({
                            "harness": harness.id,
                            "endpoint": endpoint.id,
                            "model": model,
                        }));
                    }
                }
            }
        }
        if harness.accepts_native {
            if harness.native.is_empty() {
                rows.push(json!({
                    "harness": harness.id,
                    "endpoint": "",
                    "model": "",
                }));
            } else {
                for model in &harness.native {
                    rows.push(json!({
                        "harness": harness.id,
                        "endpoint": "",
                        "model": model,
                    }));
                }
            }
        }
    }
    rows
}

/// Result of probing one harness the way the model menu does.
#[derive(Clone, Debug)]
pub struct NativeProbe {
    pub harness_id: String,
    pub models: Vec<String>,
    pub error: Option<String>,
}

/// Native or both harnesses whose model list is still empty.
pub fn harnesses_needing_native(catalog: &Catalog) -> Vec<String> {
    catalog
        .harnesses
        .iter()
        .filter(|harness| harness.accepts_native && harness.native.is_empty())
        .map(|harness| harness.id.clone())
        .collect()
}

/// The harness id to probe when `name` is a native harness with no list yet.
pub fn harness_needs_native(catalog: &Catalog, name: &str) -> Option<String> {
    let name = name.trim();
    catalog
        .harnesses
        .iter()
        .find(|harness| harness.id == name || harness.label == name)
        .filter(|harness| harness.accepts_native && harness.native.is_empty())
        .map(|harness| harness.id.clone())
}

fn cache_native_ids(catalog: &mut Catalog, harness_id: &str, models: &[String]) {
    if models.is_empty() {
        return;
    }
    if let Some(choice) = catalog
        .harnesses
        .iter_mut()
        .find(|harness| harness.id == harness_id)
    {
        if choice.native.is_empty() {
            choice.native = models.to_vec();
        }
    }
}

fn apply_probes(catalog: &mut Catalog, probes: &[NativeProbe]) -> Vec<String> {
    let mut failed = Vec::new();
    for probe in probes {
        if probe.models.is_empty() {
            failed.push(probe.harness_id.clone());
        } else {
            cache_native_ids(catalog, &probe.harness_id, &probe.models);
        }
    }
    failed
}

/// Validate after any on-demand probes. A failed probe accepts the model name
/// and returns a warning. A probe that returned a list still rejects names
/// that are not in it.
pub fn resolve_after_probes(
    catalog: &mut Catalog,
    harness: &str,
    endpoint: &str,
    model: &str,
    probes: &[NativeProbe],
) -> Result<(ResolvedSelection, Option<String>), String> {
    let failed = apply_probes(catalog, probes);
    match resolve_selection(catalog, harness, endpoint, model) {
        Ok(resolved) => Ok((resolved, None)),
        Err(error) if accept_unverified(&error, catalog, harness, endpoint, model, &failed) => {
            accept_unverified_model(catalog, harness, endpoint, model)
        }
        Err(error) => Err(error),
    }
}

fn accept_unverified(
    error: &str,
    catalog: &Catalog,
    harness: &str,
    endpoint: &str,
    model: &str,
    failed: &[String],
) -> bool {
    if error != "unknown model" || model.trim().is_empty() {
        return false;
    }
    let Some(choice) = catalog
        .harnesses
        .iter()
        .find(|item| item.id == harness || item.label == harness)
    else {
        return false;
    };
    choice.accepts_native && failed.iter().any(|id| id == &choice.id) && {
        endpoint.trim().is_empty()
            || !choice.accepts_endpoints
            || catalog
                .endpoints
                .iter()
                .any(|item| item.id == endpoint.trim() || item.label == endpoint.trim())
    }
}

fn accept_unverified_model(
    catalog: &Catalog,
    harness: &str,
    endpoint: &str,
    model: &str,
) -> Result<(ResolvedSelection, Option<String>), String> {
    let choice = catalog
        .harnesses
        .iter()
        .find(|item| item.id == harness || item.label == harness)
        .ok_or_else(|| "unknown harness".to_string())?;
    let endpoint = endpoint.trim();
    let model = model.trim();
    let (endpoint_id, base_url) = if endpoint.is_empty() {
        (String::new(), String::new())
    } else if !choice.accepts_endpoints {
        return Err("harness does not use endpoints".into());
    } else {
        let found = catalog
            .endpoints
            .iter()
            .find(|item| item.id == endpoint || item.label == endpoint)
            .ok_or_else(|| "unknown endpoint".to_string())?;
        (found.id.clone(), found.base_url.clone())
    };
    let warning = format!("could not load models for {}; accepted {model}", choice.id);
    Ok((
        ResolvedSelection {
            harness_id: choice.id.clone(),
            harness_label: choice.label.clone(),
            model: model.into(),
            endpoint_id,
            base_url,
        },
        Some(warning),
    ))
}

pub fn list_models_after_probes(
    catalog: &mut Catalog,
    probes: &[NativeProbe],
) -> (Vec<Value>, Option<String>) {
    let failed = apply_probes(catalog, probes);
    let warning = if failed.is_empty() {
        None
    } else {
        Some(format!("could not load models for {}", failed.join(", ")))
    };
    (list_model_rows(catalog), warning)
}

pub fn attach_warning(mut value: Value, warning: Option<String>) -> Value {
    if let Some(warning) = warning {
        if let Some(map) = value.as_object_mut() {
            if map.get("ok").and_then(|item| item.as_bool()) == Some(true) {
                map.insert("warning".into(), json!(warning));
            }
        }
    }
    value
}

/// `KEY=VALUE` lines, as printed by `systemctl --user show-environment`.
pub fn parse_environment(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.is_empty()
            || !key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            continue;
        }
        pairs.push((key.to_string(), value.to_string()));
    }
    pairs
}

/// Fill the graphical session keys from `systemd` when `current` lacks them.
/// A non-empty value already in `current` is kept. Other variables are ignored.
pub fn merge_session_env(
    current: &[(String, String)],
    systemd: &[(String, String)],
) -> Vec<(String, String)> {
    let mut merged = Vec::new();
    for key in SESSION_KEYS {
        let current_value = current
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        let systemd_value = systemd
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        let value = if !current_value.is_empty() {
            current_value
        } else {
            systemd_value
        };
        if !value.is_empty() {
            merged.push(((*key).to_string(), value.to_string()));
        }
    }
    merged
}

/// `Environment=` entries from a desktop file. Values may be quoted.
pub fn desktop_environment(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Environment=") else {
            continue;
        };
        pairs.extend(split_desktop_env(rest));
    }
    pairs
}

fn split_desktop_env(rest: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    for ch in rest.chars() {
        match ch {
            '"' => quoted = !quoted,
            ' ' | '\t' if !quoted => {
                if let Some(pair) = split_env_pair(&token) {
                    pairs.push(pair);
                }
                token.clear();
            }
            _ => token.push(ch),
        }
    }
    if let Some(pair) = split_env_pair(&token) {
        pairs.push(pair);
    }
    pairs
}

fn split_env_pair(token: &str) -> Option<(String, String)> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let (key, value) = token.split_once('=')?;
    if key.is_empty()
        || !key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some((key.to_string(), value.to_string()))
}

/// What `open` would launch. `env` is only the session keys and desktop entries.
pub struct OpenRequest<'a> {
    pub exe: &'a str,
    pub current: &'a [(String, String)],
    pub systemd: &'a [(String, String)],
    pub desktop: &'a [(String, String)],
    pub prefer_systemd: bool,
    pub unit: &'a str,
}

#[derive(Clone, Debug)]
pub struct OpenPlan {
    pub argv: Vec<String>,
    pub fallback_argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub systemd: bool,
}

pub fn plan_open(request: &OpenRequest<'_>) -> OpenPlan {
    let mut env = merge_session_env(request.current, request.systemd);
    for (key, value) in request.desktop {
        if env.iter().any(|(name, _)| name == key) {
            continue;
        }
        env.push((key.clone(), value.clone()));
    }
    let fallback_argv = vec![
        "setsid".into(),
        "nohup".into(),
        request.exe.into(),
        "--control-socket".into(),
    ];
    let mut argv = vec![
        "systemd-run".into(),
        "--user".into(),
        "--collect".into(),
        format!("--unit={}", request.unit),
    ];
    for (key, value) in &env {
        argv.push(format!("--setenv={key}={value}"));
    }
    argv.push("--".into());
    argv.push(request.exe.into());
    argv.push("--control-socket".into());
    OpenPlan {
        argv: if request.prefer_systemd {
            argv
        } else {
            fallback_argv.clone()
        },
        fallback_argv,
        env,
        systemd: request.prefer_systemd,
    }
}

/// True when `argv0` of `bytes` (NUL-separated) is the `lumen` binary.
pub fn cmdline_names_lumen(bytes: &[u8]) -> bool {
    bytes.split(|byte| *byte == 0).any(|part| {
        if part.is_empty() {
            return false;
        }
        let text = String::from_utf8_lossy(part);
        Path::new(text.as_ref())
            .file_name()
            .and_then(|name| name.to_str())
            == Some("lumen")
    })
}

/// Holds `$XDG_RUNTIME_DIR/lumen/lumen.pid` until this process exits.
pub struct InstanceLock {
    path: Option<PathBuf>,
    pid: u32,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            if read_pid(path) == Some(self.pid) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Take the single-instance pid file. `Err` means another Lumen still owns it.
pub fn claim_instance() -> Result<InstanceLock, ()> {
    let Ok(socket) = socket_path() else {
        return Ok(InstanceLock {
            path: None,
            pid: std::process::id(),
        });
    };
    let Some(dir) = socket.parent() else {
        return Ok(InstanceLock {
            path: None,
            pid: std::process::id(),
        });
    };
    if ensure_runtime_dir(dir).is_err() {
        return Ok(InstanceLock {
            path: None,
            pid: std::process::id(),
        });
    }
    let path = dir.join("lumen.pid");
    for _ in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                let pid = std::process::id();
                let _ = writeln!(file, "{pid}");
                let _ = file.flush();
                return Ok(InstanceLock {
                    path: Some(path),
                    pid,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !pid_file_is_stale(&path) {
                    return Err(());
                }
                let _ = fs::remove_file(&path);
            }
            Err(_) => {
                return Ok(InstanceLock {
                    path: None,
                    pid: std::process::id(),
                });
            }
        }
    }
    Err(())
}

fn pid_file_is_stale(path: &Path) -> bool {
    for _ in 0..10 {
        match read_pid(path) {
            Some(pid) => return !lumen_process(pid),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    false
}

fn lumen_process(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    process_alive(pid) && read_cmdline(pid).is_some_and(|bytes| cmdline_names_lumen(&bytes))
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn read_cmdline(pid: u32) -> Option<Vec<u8>> {
    fs::read(format!("/proc/{pid}/cmdline")).ok()
}

fn read_pid(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    text.parse().ok()
}

fn ensure_runtime_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(dir)
        .map_err(|err| err.to_string())?
        .permissions();
    perms.set_mode(0o700);
    fs::set_permissions(dir, perms).map_err(|err| err.to_string())
}

/// Ask the running instance to raise its window. Failure is a no-op.
pub fn request_focus() -> bool {
    let request = Request {
        cmd: "focus".into(),
        ..Request::default()
    };
    socket_roundtrip(&request, Duration::from_millis(800))
        .is_ok_and(|value| value.get("ok").and_then(|item| item.as_bool()) == Some(true))
}

fn open_command(dry_run: bool) -> i32 {
    let plan = match session_plan() {
        Ok(plan) => plan,
        Err(error) => {
            println!("{}", json!({ "ok": false, "error": error }));
            return 1;
        }
    };
    if dry_run {
        println!(
            "{}",
            serde_json::to_string(&plan_value(&plan)).unwrap_or_else(|_| "{}".into())
        );
        return 0;
    }
    let Some(runtime) = plan
        .env
        .iter()
        .find(|(key, _)| key == "XDG_RUNTIME_DIR")
        .map(|(_, value)| value.clone())
    else {
        println!(
            "{}",
            json!({ "ok": false, "error": "graphical session runtime directory was not found" })
        );
        return 1;
    };
    let socket = PathBuf::from(runtime).join("lumen").join("control.sock");
    if let Some(value) = already_running(&socket) {
        println!("{}", serde_json::to_string(&value).unwrap_or_default());
        return 0;
    }
    let current: Vec<(String, String)> = std::env::vars().collect();
    if let Err(error) = launch_plan(&plan, &current) {
        println!("{}", json!({ "ok": false, "error": error }));
        return 1;
    }
    match wait_for_socket(&socket, Duration::from_secs(15)) {
        Ok(value) => {
            println!("{}", serde_json::to_string(&value).unwrap_or_default());
            0
        }
        Err(error) => {
            println!("{}", json!({ "ok": false, "error": error }));
            1
        }
    }
}

fn quit_command(force: bool) -> i32 {
    let request = Request {
        cmd: "quit".into(),
        ..Request::default()
    };
    match socket_roundtrip(&request, Duration::from_secs(8)) {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string(&value).unwrap_or_else(|_| "{}".into())
            );
            if value.get("ok").and_then(|item| item.as_bool()) == Some(true) {
                0
            } else {
                1
            }
        }
        Err(error) if force => force_quit(&error),
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn restart_command(dry_run: bool) -> i32 {
    if dry_run {
        return open_command(true);
    }
    let socket = match session_socket() {
        Ok(path) => path,
        Err(error) => {
            println!("{}", json!({ "ok": false, "error": error }));
            return 1;
        }
    };
    if already_running(&socket).is_some() {
        if quit_command(false) != 0 {
            return 1;
        }
        if !wait_until_stopped(&socket, Duration::from_secs(8)) {
            println!(
                "{}",
                json!({ "ok": false, "error": "the running instance did not exit" })
            );
            return 1;
        }
    }
    open_command(false)
}

fn session_plan() -> Result<OpenPlan, String> {
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let current: Vec<(String, String)> = std::env::vars().collect();
    let systemd = parse_environment(&systemd_environment());
    let desktop = desktop_environment(include_str!("../data/app.lumen.AgentViewer.desktop"));
    let unit = unit_name();
    Ok(plan_open(&OpenRequest {
        exe: &exe.to_string_lossy(),
        current: &current,
        systemd: &systemd,
        desktop: &desktop,
        prefer_systemd: systemd_run_available(),
        unit: &unit,
    }))
}

fn session_socket() -> Result<PathBuf, String> {
    let plan = session_plan()?;
    let runtime = plan
        .env
        .iter()
        .find(|(key, _)| key == "XDG_RUNTIME_DIR")
        .map(|(_, value)| value.clone())
        .ok_or_else(|| "graphical session runtime directory was not found".to_string())?;
    Ok(PathBuf::from(runtime).join("lumen").join("control.sock"))
}

fn unit_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("lumen-gui-{}-{nanos}", std::process::id())
}

fn systemd_environment() -> String {
    match std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => String::new(),
    }
}

fn systemd_run_available() -> bool {
    std::process::Command::new("systemd-run")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn plan_value(plan: &OpenPlan) -> Value {
    let mut env = serde_json::Map::new();
    for (key, value) in &plan.env {
        env.insert(key.clone(), json!(value));
    }
    json!({
        "ok": true,
        "dry_run": true,
        "systemd": plan.systemd,
        "argv": plan.argv,
        "env": Value::Object(env),
    })
}

fn launch_plan(plan: &OpenPlan, current: &[(String, String)]) -> Result<(), String> {
    if plan.systemd && spawn_argv(&plan.argv, None).is_ok() {
        return Ok(());
    }
    let env = overlay_env(current, &plan.env);
    spawn_argv(&plan.fallback_argv, Some(env))
}

fn overlay_env(
    current: &[(String, String)],
    overlay: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env = current.to_vec();
    for (key, value) in overlay {
        if let Some(slot) = env.iter_mut().find(|(name, _)| name == key) {
            slot.1.clone_from(value);
        } else {
            env.push((key.clone(), value.clone()));
        }
    }
    env
}

fn spawn_argv(argv: &[String], env: Option<Vec<(String, String)>>) -> Result<(), String> {
    if argv.is_empty() {
        return Err("empty command".into());
    }
    let mut command = std::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(env) = env {
        command.env_clear();
        for (key, value) in env {
            command.env(key, value);
        }
        command.spawn().map(|_| ()).map_err(|err| err.to_string())
    } else {
        let status = command.status().map_err(|err| err.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("systemd-run exited {status}"))
        }
    }
}

fn already_running(socket: &Path) -> Option<Value> {
    if let Some(status) = socket_status(socket, Duration::from_millis(400)) {
        if status.get("ok").and_then(|item| item.as_bool()) == Some(true) {
            return Some(json!({
                "ok": true,
                "already_running": true,
                "pid": status.get("pid").cloned().unwrap_or(Value::Null),
                "socket": socket,
            }));
        }
    }
    let pid_file = socket
        .parent()
        .map(|dir| dir.join("lumen.pid"))
        .unwrap_or_else(|| PathBuf::from("lumen.pid"));
    let pid = read_pid(&pid_file)?;
    if lumen_process(pid) {
        Some(json!({
            "ok": true,
            "already_running": true,
            "pid": pid,
            "socket": socket,
        }))
    } else {
        None
    }
}

fn wait_for_socket(path: &Path, timeout: Duration) -> Result<Value, String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = socket_status(path, Duration::from_millis(500)) {
            if status.get("ok").and_then(|item| item.as_bool()) == Some(true) {
                return Ok(json!({
                    "ok": true,
                    "pid": status.get("pid").cloned().unwrap_or(Value::Null),
                    "socket": path,
                }));
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err("timed out waiting for the control socket".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_until_stopped(path: &Path, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    let pid_file = path
        .parent()
        .map(|dir| dir.join("lumen.pid"))
        .unwrap_or_else(|| PathBuf::from("lumen.pid"));
    loop {
        let socket_up = socket_status(path, Duration::from_millis(200))
            .is_some_and(|value| value.get("ok").and_then(|item| item.as_bool()) == Some(true));
        let pid_alive = read_pid(&pid_file).is_some_and(lumen_process);
        if !socket_up && !pid_alive {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn force_quit(socket_error: &str) -> i32 {
    let path = match socket_path() {
        Ok(path) => path
            .parent()
            .map(|dir| dir.join("lumen.pid"))
            .unwrap_or_else(|| PathBuf::from("lumen.pid")),
        Err(_) => {
            eprintln!("{socket_error}");
            return 1;
        }
    };
    let Some(pid) = read_pid(&path) else {
        eprintln!("{NOT_RUNNING}");
        return 1;
    };
    if !signal_lumen(pid, libc::SIGTERM) {
        eprintln!("refusing to signal a process that is not Lumen");
        return 1;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if !process_alive(pid) {
            let _ = fs::remove_file(&path);
            println!("{}", json!({ "ok": true, "forced": true, "pid": pid }));
            return 0;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if process_alive(pid) && !signal_lumen(pid, libc::SIGKILL) {
        eprintln!("refusing to signal a process that is not Lumen");
        return 1;
    }
    let _ = fs::remove_file(&path);
    println!("{}", json!({ "ok": true, "forced": true, "pid": pid }));
    0
}

fn signal_lumen(pid: u32, signal: i32) -> bool {
    if !lumen_process(pid) {
        return false;
    }
    unsafe { libc::kill(pid as i32, signal) == 0 }
}

fn socket_roundtrip(request: &Request, timeout: Duration) -> Result<Value, String> {
    let path = socket_path().map_err(|_| NOT_RUNNING.to_string())?;
    roundtrip_at(&path, &request_json(request), timeout)
}

fn socket_status(path: &Path, timeout: Duration) -> Option<Value> {
    roundtrip_at(path, &json!({ "cmd": "status" }), timeout).ok()
}

fn roundtrip_at(path: &Path, body: &Value, timeout: Duration) -> Result<Value, String> {
    let stream =
        std::os::unix::net::UnixStream::connect(path).map_err(|_| NOT_RUNNING.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| err.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| err.to_string())?;
    let line = serde_json::to_string(body).map_err(|err| err.to_string())?;
    let mut reader = std::io::BufReader::new(stream);
    write_line(reader.get_mut(), &line).map_err(|err| err.to_string())?;
    let mut response = String::new();
    reader
        .read_line(&mut response)
        .map_err(|err| err.to_string())?;
    if response.trim().is_empty() {
        return Err(NOT_RUNNING.into());
    }
    serde_json::from_str(response.trim())
        .map_err(|_| "control socket returned malformed JSON".into())
}

/// Headless stand-in used by the socket test. It speaks the same commands and
/// runs one local ACP harness. The window applies the same commands to live
/// threads, including a remote machine's `ssh test -d` check.
pub type NativeFetcher = std::sync::Arc<dyn Fn(&str) -> Result<Vec<String>, String> + Send + Sync>;

pub struct Engine {
    command: Vec<String>,
    catalog: Catalog,
    fetcher: Option<NativeFetcher>,
    next: u64,
    threads: Vec<Slot>,
}

struct Slot {
    id: u64,
    title: String,
    harness: String,
    machine: String,
    folder: String,
    model: String,
    endpoint: String,
    base_url: String,
    origin: String,
    status: String,
    cmd: Option<mpsc::UnboundedSender<crate::events::PromptCmd>>,
    events: Option<mpsc::UnboundedReceiver<crate::events::AgentEvent>>,
    turn: bool,
    pending: Option<String>,
    queue: std::collections::VecDeque<String>,
    log: Vec<Value>,
    cursor: u64,
    alive: bool,
    exited: bool,
}

impl Engine {
    pub fn new(command: Vec<String>) -> Self {
        Self::with_catalog(command, Catalog::default())
    }

    pub fn with_catalog(command: Vec<String>, catalog: Catalog) -> Self {
        Self {
            command,
            catalog,
            fetcher: None,
            next: 1,
            threads: Vec::new(),
        }
    }

    /// `fetcher` stands in for the model menu's probe. It runs only for a
    /// native harness whose list is still empty.
    pub fn with_native_fetcher(
        command: Vec<String>,
        catalog: Catalog,
        fetcher: NativeFetcher,
    ) -> Self {
        Self {
            command,
            catalog,
            fetcher: Some(fetcher),
            next: 1,
            threads: Vec::new(),
        }
    }

    /// The launch a background start would use for this thread.
    pub fn planned_launch(&self, id: u64) -> Option<crate::events::SessionLaunch> {
        self.threads
            .iter()
            .find(|slot| slot.id == id)
            .map(|slot| self.launch_for(slot))
    }

    pub fn harness_running(&self, id: u64) -> bool {
        self.threads
            .iter()
            .find(|slot| slot.id == id)
            .is_some_and(|slot| slot.alive && slot.cmd.is_some())
    }

    pub fn handle(&mut self, request: Request) -> Value {
        self.drain_all();
        match request.cmd.as_str() {
            "list" => success(json!({ "threads": self.snapshots() })),
            "list-models" => self.list_models(),
            "status" => match request.thread {
                None => success(json!({
                    "running": true,
                    "pid": std::process::id(),
                    "threads": self.threads.len(),
                })),
                Some(id) => match self
                    .snapshots()
                    .into_iter()
                    .find(|item| item.get("id").and_then(|value| value.as_u64()) == Some(id))
                {
                    Some(thread) => success(json!({ "thread": thread })),
                    None => failure("unknown thread"),
                },
            },
            "new" => self.create(request),
            "send" => self.send(request),
            "tail" => self.tail(request),
            "stop" => self.stop(request),
            "close" => self.close(request),
            "quit" => self.quit(),
            "focus" => success(json!({ "focused": true })),
            other => failure(format!("unknown command {other}")),
        }
    }

    fn create(&mut self, request: Request) -> Value {
        if request.machine != "local" {
            return failure("this harness only accepts machine local");
        }
        if !Path::new(&request.folder).is_dir() {
            return failure("folder does not exist");
        }
        if self.command.is_empty() {
            return failure("harness command is empty");
        }
        let ids = harness_needs_native(&self.catalog, &request.harness)
            .into_iter()
            .collect::<Vec<_>>();
        let probes = self.collect_probes(&ids);
        let (resolved, warning) = match resolve_after_probes(
            &mut self.catalog,
            &request.harness,
            &request.endpoint,
            &request.model,
            &probes,
        ) {
            Ok(resolved) => resolved,
            Err(error) => return failure(error),
        };
        let id = self.next;
        self.next += 1;
        let prompt = request.prompt.clone();
        self.threads.push(Slot {
            id,
            title: if request.title.is_empty() {
                "New thread".into()
            } else {
                request.title
            },
            harness: resolved.harness_label,
            machine: request.machine,
            folder: request.folder,
            model: resolved.model,
            endpoint: resolved.endpoint_id,
            base_url: resolved.base_url,
            origin: "remote".into(),
            status: "idle".into(),
            cmd: None,
            events: None,
            turn: false,
            pending: None,
            queue: std::collections::VecDeque::new(),
            log: Vec::new(),
            cursor: 0,
            alive: false,
            exited: false,
        });
        if !prompt.trim().is_empty() {
            let sent = self.send(Request {
                cmd: "send".into(),
                thread: Some(id),
                prompt,
                ..Request::default()
            });
            if sent.get("ok") != Some(&json!(true)) {
                return sent;
            }
        }
        attach_warning(success(json!({ "thread": id })), warning)
    }

    fn list_models(&mut self) -> Value {
        let ids = harnesses_needing_native(&self.catalog);
        let probes = self.collect_probes(&ids);
        let (rows, warning) = list_models_after_probes(&mut self.catalog, &probes);
        attach_warning(success(json!({ "models": rows })), warning)
    }

    fn collect_probes(&self, ids: &[String]) -> Vec<NativeProbe> {
        let Some(fetcher) = &self.fetcher else {
            return Vec::new();
        };
        ids.iter()
            .map(|id| match fetcher(id) {
                Ok(models) if !models.is_empty() => NativeProbe {
                    harness_id: id.clone(),
                    models,
                    error: None,
                },
                Ok(_) => NativeProbe {
                    harness_id: id.clone(),
                    models: Vec::new(),
                    error: Some("model probe returned no models".into()),
                },
                Err(error) => NativeProbe {
                    harness_id: id.clone(),
                    models: Vec::new(),
                    error: Some(error),
                },
            })
            .collect()
    }

    fn send(&mut self, request: Request) -> Value {
        let id = request.thread.unwrap_or(0);
        let text = request.prompt.trim().to_string();
        let Some(index) = self.threads.iter().position(|slot| slot.id == id) else {
            return failure("unknown thread");
        };
        if self.threads[index].exited {
            return failure("thread has exited");
        }
        if self.threads[index].turn || self.threads[index].pending.is_some() {
            if self.threads[index].queue.len() >= 32 {
                return failure("thread is busy");
            }
            self.threads[index].queue.push_back(text);
            return success(json!({ "thread": id, "queued": true }));
        }
        if !self.threads[index].alive {
            if let Err(error) = self.spawn(index) {
                return failure(error);
            }
            self.threads[index].pending = Some(text.clone());
            note(
                &mut self.threads[index],
                json!({
                    "kind": "message",
                    "role": "user",
                    "origin": "remote",
                    "text": text,
                }),
            );
            return success(json!({ "thread": id, "queued": false }));
        }
        if let Err(error) = dispatch(&self.threads[index], &text) {
            return failure(error);
        }
        self.threads[index].turn = true;
        self.threads[index].status = "running".into();
        note(
            &mut self.threads[index],
            json!({
                "kind": "message",
                "role": "user",
                "origin": "remote",
                "text": text,
            }),
        );
        note(
            &mut self.threads[index],
            json!({ "kind": "status", "status": "running" }),
        );
        success(json!({ "thread": id, "queued": false }))
    }

    fn tail(&self, request: Request) -> Value {
        let id = request.thread.unwrap_or(0);
        let Some(slot) = self.threads.iter().find(|slot| slot.id == id) else {
            return failure("unknown thread");
        };
        let events: Vec<Value> = slot
            .log
            .iter()
            .filter(|event| {
                event
                    .get("cursor")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0)
                    > request.since
            })
            .cloned()
            .collect();
        success(json!({
            "thread": id,
            "cursor": slot.cursor,
            "events": events,
        }))
    }

    fn stop(&mut self, request: Request) -> Value {
        let id = request.thread.unwrap_or(0);
        let Some(slot) = self.threads.iter_mut().find(|slot| slot.id == id) else {
            return failure("unknown thread");
        };
        let Some(tx) = &slot.cmd else {
            return failure("thread is not running");
        };
        if tx.send(crate::events::PromptCmd::Cancel).is_err() {
            return failure("thread is not running");
        }
        success(json!({ "thread": id }))
    }

    fn close(&mut self, request: Request) -> Value {
        let id = request.thread.unwrap_or(0);
        let Some(slot) = self.threads.iter_mut().find(|slot| slot.id == id) else {
            return failure("unknown thread");
        };
        shutdown_slot(slot);
        success(json!({ "thread": id, "closed": true }))
    }

    fn quit(&mut self) -> Value {
        for slot in &mut self.threads {
            shutdown_slot(slot);
        }
        success(json!({ "quitting": true }))
    }

    fn launch_for(&self, slot: &Slot) -> crate::events::SessionLaunch {
        crate::events::SessionLaunch {
            command: self.command.clone(),
            work_dir: PathBuf::from(&slot.folder),
            always_approve: true,
            model: slot.model.clone(),
            endpoint_id: slot.endpoint.clone(),
            base_url: slot.base_url.clone(),
            ..crate::events::SessionLaunch::default()
        }
    }

    fn spawn(&mut self, index: usize) -> Result<(), String> {
        let launch = self.launch_for(&self.threads[index]);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let driver = crate::harness::load("acp")?;
        driver.start(launch, cmd_rx, ev_tx);
        let slot = &mut self.threads[index];
        slot.cmd = Some(cmd_tx);
        slot.events = Some(ev_rx);
        slot.alive = true;
        slot.exited = false;
        slot.status = "running".into();
        note(slot, json!({ "kind": "status", "status": "running" }));
        Ok(())
    }

    fn drain_all(&mut self) {
        for slot in &mut self.threads {
            drain_slot(slot);
        }
    }

    fn snapshots(&self) -> Vec<Value> {
        self.threads
            .iter()
            .map(|slot| {
                json!({
                    "id": slot.id,
                    "title": slot.title,
                    "harness": slot.harness,
                    "machine": slot.machine,
                    "folder": slot.folder,
                    "model": slot.model,
                    "endpoint": slot.endpoint,
                    "status": slot.status,
                    "origin": slot.origin,
                })
            })
            .collect()
    }
}

fn shutdown_slot(slot: &mut Slot) {
    slot.pending = None;
    slot.queue.clear();
    slot.turn = false;
    slot.alive = false;
    slot.status = "idle".into();
    if let Some(tx) = slot.cmd.take() {
        let _ = tx.send(crate::events::PromptCmd::Cancel);
        let _ = tx.send(crate::events::PromptCmd::Shutdown);
    }
    note(slot, json!({ "kind": "status", "status": "idle" }));
}

fn dispatch(slot: &Slot, text: &str) -> Result<(), String> {
    let Some(tx) = &slot.cmd else {
        return Err("thread is not running".into());
    };
    let mut endpoint = crate::config::EndpointConfig::fallback();
    if !slot.endpoint.is_empty() {
        endpoint.id.clone_from(&slot.endpoint);
        endpoint.label.clone_from(&slot.endpoint);
        if !slot.base_url.is_empty() {
            endpoint.base_url.clone_from(&slot.base_url);
        }
    }
    tx.send(crate::events::PromptCmd::User {
        text: text.to_string(),
        model: slot.model.clone(),
        endpoint,
        request: crate::launch::RequestParams::default(),
    })
    .map_err(|_| "thread is not running".to_string())
}

fn note(slot: &mut Slot, mut body: Value) {
    slot.cursor += 1;
    if let Some(map) = body.as_object_mut() {
        map.insert("cursor".into(), json!(slot.cursor));
    }
    slot.log.push(body);
    if slot.log.len() > 400 {
        slot.log.remove(0);
    }
}

fn drain_slot(slot: &mut Slot) {
    let mut batch = Vec::new();
    if let Some(events) = slot.events.as_mut() {
        while let Ok(event) = events.try_recv() {
            batch.push(event);
        }
    }
    for event in batch {
        match event {
            crate::events::AgentEvent::Ready => {
                slot.status = "running".into();
                note(slot, json!({ "kind": "status", "status": "running" }));
                if let Some(text) = slot.pending.take() {
                    if dispatch(slot, &text).is_ok() {
                        slot.turn = true;
                    }
                }
            }
            crate::events::AgentEvent::MessageDelta(text) => {
                note(
                    slot,
                    json!({
                        "kind": "message",
                        "role": "assistant",
                        "text": text,
                    }),
                );
            }
            crate::events::AgentEvent::ToolUpsert {
                name,
                status,
                result_summary,
                ..
            } => {
                note(
                    slot,
                    json!({
                        "kind": "tool",
                        "name": name.unwrap_or_else(|| "tool".into()),
                        "status": status.unwrap_or_default(),
                        "result": result_summary.unwrap_or_default(),
                    }),
                );
            }
            crate::events::AgentEvent::Permission { .. } => {
                slot.status = "waiting".into();
                note(slot, json!({ "kind": "status", "status": "waiting" }));
            }
            crate::events::AgentEvent::TurnFinished { .. } => {
                slot.turn = false;
                slot.status = "idle".into();
                note(slot, json!({ "kind": "status", "status": "idle" }));
                if let Some(text) = slot.queue.pop_front() {
                    if dispatch(slot, &text).is_ok() {
                        slot.turn = true;
                        slot.status = "running".into();
                        note(
                            slot,
                            json!({
                                "kind": "message",
                                "role": "user",
                                "origin": "remote",
                                "text": text,
                            }),
                        );
                        note(slot, json!({ "kind": "status", "status": "running" }));
                    }
                }
            }
            crate::events::AgentEvent::Error(_) => {
                slot.status = "error".into();
                note(slot, json!({ "kind": "status", "status": "error" }));
            }
            crate::events::AgentEvent::Exited { code } => {
                slot.alive = false;
                slot.turn = false;
                slot.cmd = None;
                if slot.status == "idle" {
                    note(slot, json!({ "kind": "status", "status": "idle" }));
                } else {
                    let status = match code {
                        Some(0) => "exited",
                        _ => "error",
                    };
                    slot.exited = true;
                    slot.status = status.into();
                    note(slot, json!({ "kind": "status", "status": status }));
                }
            }
            crate::events::AgentEvent::Status(text) => {
                if !text.is_empty() {
                    note(slot, json!({ "kind": "status", "status": text }));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        allow_peer, cmdline_names_lumen, desktop_environment, merge_session_env, mode_bits,
        parse_cli, parse_environment, parse_request, plan_open, prepare, reject_folder,
        resolve_selection, Catalog, EndpointChoice, HarnessChoice, OpenRequest,
    };
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(name: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("lumen-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn parses_commands_and_rejects_a_bad_request() {
        let list = parse_request(r#"{"cmd":"list"}"#).unwrap();
        assert_eq!(list.cmd, "list");
        let tail = parse_request(r#"{"cmd":"tail","thread":4,"since":2}"#).unwrap();
        assert_eq!(tail.thread, Some(4));
        assert_eq!(tail.since, 2);
        let created = parse_request(
            r#"{"cmd":"new","harness":"agent","machine":"local","folder":"/home/user/project","title":"Notes","prompt":"Read the notes."}"#,
        )
        .unwrap();
        assert_eq!(created.folder, "/home/user/project");
        assert_eq!(created.prompt, "Read the notes.");
        assert!(parse_request("not json").is_err());
        assert!(parse_request(r#"{"cmd":"drop"}"#).is_err());
        assert!(parse_request(r#"{"cmd":"send","prompt":"hi"}"#).is_err());
        assert!(parse_request(r#"{"cmd":"send","thread":1,"prompt":"  "}"#).is_err());
        assert!(parse_request(r#"{"cmd":"new","harness":"agent","machine":"local"}"#).is_err());
    }

    #[test]
    fn rejects_home_empty_and_relative_folders() {
        assert!(reject_folder("", "/home/user").is_some());
        assert!(reject_folder("notes", "/home/user").is_some());
        assert!(reject_folder("$HOME/project", "/home/user").is_some());
        assert!(reject_folder("/home/user", "/home/user").is_some());
        assert!(reject_folder("/home/user/", "/home/user").is_some());
        assert!(reject_folder("/tmp/../etc", "/home/user").is_some());
        assert!(reject_folder("/", "/home/user").is_some());
        assert!(reject_folder("/home/user/project", "/home/user").is_none());
        assert!(parse_request(
            r#"{"cmd":"new","harness":"agent","machine":"local","folder":"notes"}"#
        )
        .is_err());
        assert!(parse_request(
            r#"{"cmd":"new","harness":"agent","machine":"local","folder":"$HOME/project"}"#
        )
        .is_err());
        let argv = crate::launch::ssh_test_dir("user@gpu-box.example", "/home/user/project")
            .expect("ssh argv");
        assert!(argv.iter().any(|part| part == "test"));
        assert!(argv.iter().any(|part| part == "-d"));
        assert!(crate::launch::ssh_test_dir("user@gpu-box.example", "notes").is_err());
        assert!(crate::launch::ssh_test_dir("user@gpu-box.example", "$HOME/project").is_err());
    }

    #[test]
    fn other_uids_are_rejected_and_the_socket_is_private() {
        assert!(allow_peer(1000, 1000));
        assert!(!allow_peer(1000, 1001));
        let root = scratch("mode");
        let path = root.join("lumen").join("control.sock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let mut stale = std::fs::File::create(&path).unwrap();
            stale.write_all(b"stale").unwrap();
        }
        prepare(&path).unwrap();
        assert!(!path.exists());
        assert_eq!(mode_bits(path.parent().unwrap()).unwrap(), 0o700);
        let listener = UnixListener::bind(&path).unwrap();
        super::restrict(&path).unwrap();
        assert_eq!(mode_bits(&path).unwrap(), 0o600);
        let client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let (server, _) = listener.accept().unwrap();
        use std::os::unix::io::AsRawFd;
        let uid = super::peer_uid(server.as_raw_fd()).unwrap();
        assert_eq!(uid, super::current_uid());
        assert!(allow_peer(uid, super::current_uid()));
        assert!(!allow_peer(uid.wrapping_add(1), super::current_uid()));
        drop(client);
        drop(server);
        drop(listener);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_parses_tail_follow_and_send() {
        let tail = parse_cli(&[
            "tail".into(),
            "4".into(),
            "--since".into(),
            "2".into(),
            "--follow".into(),
        ])
        .unwrap();
        assert!(tail.follow);
        assert_eq!(tail.request.thread, Some(4));
        assert_eq!(tail.request.since, 2);
        let send = parse_cli(&[
            "send".into(),
            "3".into(),
            "Read".into(),
            "the".into(),
            "notes.".into(),
        ])
        .unwrap();
        assert_eq!(send.request.thread, Some(3));
        assert_eq!(send.request.prompt, "Read the notes.");
        assert!(parse_cli(&["tail".into(), "--follow".into()]).is_err());
        assert!(parse_cli(&["list".into(), "--follow".into()]).is_err());
        let created = parse_cli(&[
            "new".into(),
            "--harness".into(),
            "agent".into(),
            "--machine".into(),
            "local".into(),
            "--folder".into(),
            "/home/user/project".into(),
            "--model".into(),
            "model-a".into(),
            "--endpoint".into(),
            "endpoint-a".into(),
        ])
        .unwrap();
        assert_eq!(created.request.model, "model-a");
        assert_eq!(created.request.endpoint, "endpoint-a");
        assert!(parse_cli(&["help".into()]).unwrap().help);
        assert!(parse_cli(&["--help".into()]).unwrap().help);
        assert!(parse_cli(&["-h".into()]).unwrap().help);
        let open = parse_cli(&["open".into(), "--dry-run".into()]).unwrap();
        assert!(open.dry_run);
        assert_eq!(open.request.cmd, "open");
        let quit = parse_cli(&["quit".into(), "--force".into()]).unwrap();
        assert!(quit.force);
        assert_eq!(quit.request.cmd, "quit");
        assert_eq!(
            parse_cli(&["restart".into()]).unwrap().request.cmd,
            "restart"
        );
        assert_eq!(
            parse_cli(&["list-models".into()]).unwrap().request.cmd,
            "list-models"
        );
        assert!(parse_cli(&["list".into(), "--dry-run".into()]).is_err());
        assert!(parse_cli(&["open".into(), "--force".into()]).is_err());
        assert_eq!(super::ctl(&["help".into()]), 0);
        assert_eq!(super::ctl(&["--help".into()]), 0);
        let body = parse_request(
            r#"{"cmd":"new","harness":"agent","machine":"local","folder":"/home/user/project","model":"model-a","endpoint":"endpoint-a"}"#,
        )
        .unwrap();
        assert_eq!(body.model, "model-a");
        assert_eq!(body.endpoint, "endpoint-a");
    }

    fn sample_catalog() -> Catalog {
        Catalog {
            harnesses: vec![HarnessChoice {
                id: "agent".into(),
                label: "Agent".into(),
                accepts_endpoints: true,
                accepts_native: true,
                native: vec!["native-a".into()],
            }],
            endpoints: vec![
                EndpointChoice {
                    id: "endpoint-a".into(),
                    label: "Endpoint A".into(),
                    base_url: "http://127.0.0.1:1/v1".into(),
                    models: vec!["model-a".into()],
                },
                EndpointChoice {
                    id: "endpoint-b".into(),
                    label: "Endpoint B".into(),
                    base_url: "http://127.0.0.1:2/v1".into(),
                    models: vec!["model-b".into()],
                },
            ],
        }
    }

    fn new_request(folder: &str, model: &str, endpoint: &str) -> super::Request {
        super::Request {
            cmd: "new".into(),
            harness: "agent".into(),
            machine: "local".into(),
            folder: folder.into(),
            model: model.into(),
            endpoint: endpoint.into(),
            ..super::Request::default()
        }
    }

    #[test]
    fn two_threads_keep_their_own_models() {
        let root = scratch("models");
        let first_dir = root.join("a");
        let second_dir = root.join("b");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();
        let mut engine = super::Engine::with_catalog(vec!["agent".into()], sample_catalog());
        let first = engine.handle(new_request(
            &first_dir.display().to_string(),
            "model-a",
            "endpoint-a",
        ));
        let second = engine.handle(new_request(
            &second_dir.display().to_string(),
            "model-b",
            "endpoint-b",
        ));
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(second["ok"], true, "{second}");
        let launch_a = engine
            .planned_launch(first["thread"].as_u64().unwrap())
            .unwrap();
        let launch_b = engine
            .planned_launch(second["thread"].as_u64().unwrap())
            .unwrap();
        assert_eq!(launch_a.model, "model-a");
        assert_eq!(launch_a.endpoint_id, "endpoint-a");
        assert_eq!(launch_a.base_url, "http://127.0.0.1:1/v1");
        assert_eq!(launch_b.model, "model-b");
        assert_eq!(launch_b.endpoint_id, "endpoint-b");
        assert_eq!(launch_b.base_url, "http://127.0.0.1:2/v1");
        assert_ne!(launch_a.model, launch_b.model);
        assert_ne!(launch_a.endpoint_id, launch_b.endpoint_id);
        let unknown = engine.handle(new_request(
            &first_dir.display().to_string(),
            "missing",
            "endpoint-a",
        ));
        assert_eq!(unknown["ok"], false);
        assert_eq!(unknown["error"], "unknown model");
        let unknown_endpoint = engine.handle(new_request(
            &first_dir.display().to_string(),
            "model-a",
            "missing",
        ));
        assert_eq!(unknown_endpoint["error"], "unknown endpoint");
        let mut other = new_request(&first_dir.display().to_string(), "", "");
        other.harness = "missing".into();
        assert_eq!(engine.handle(other)["error"], "unknown harness");
        let listed = engine.handle(super::Request {
            cmd: "list".into(),
            ..super::Request::default()
        });
        assert_eq!(listed["threads"].as_array().unwrap().len(), 2);
        let rows = engine.handle(super::Request {
            cmd: "list-models".into(),
            ..super::Request::default()
        });
        let models = rows["models"].as_array().unwrap();
        assert!(models.iter().any(|row| {
            row["harness"] == "agent"
                && row["endpoint"] == "endpoint-a"
                && row["model"] == "model-a"
        }));
        assert!(models
            .iter()
            .any(|row| row["endpoint"] == "" && row["model"] == "native-a"));
        let native = resolve_selection(&sample_catalog(), "agent", "", "native-a").unwrap();
        assert_eq!(native.model, "native-a");
        assert!(native.endpoint_id.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_env_merge_keeps_caller_values_and_desktop_entries() {
        let current = vec![
            ("DISPLAY".into(), ":1".into()),
            ("WAYLAND_DISPLAY".into(), String::new()),
            ("SECRET".into(), "token".into()),
        ];
        let systemd = parse_environment(
            "WAYLAND_DISPLAY=wayland-1\nDISPLAY=:2\nXDG_RUNTIME_DIR=/run/user/1000\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nXDG_SESSION_TYPE=wayland\n",
        );
        let merged = merge_session_env(&current, &systemd);
        assert_eq!(
            merged
                .iter()
                .find(|(key, _)| key == "DISPLAY")
                .map(|(_, value)| value.as_str()),
            Some(":1")
        );
        assert_eq!(
            merged
                .iter()
                .find(|(key, _)| key == "WAYLAND_DISPLAY")
                .map(|(_, value)| value.as_str()),
            Some("wayland-1")
        );
        assert_eq!(
            merged
                .iter()
                .find(|(key, _)| key == "XDG_RUNTIME_DIR")
                .map(|(_, value)| value.as_str()),
            Some("/run/user/1000")
        );
        assert!(!merged.iter().any(|(key, _)| key == "SECRET"));
        let desktop = desktop_environment(
            "[Desktop Entry]\nExec=lumen\nEnvironment=GPU_DEVICE=card0\nEnvironment=\"EXTRA_DEVICE=card 1\"\n",
        );
        assert_eq!(
            desktop,
            vec![
                ("GPU_DEVICE".into(), "card0".into()),
                ("EXTRA_DEVICE".into(), "card 1".into()),
            ]
        );
        let plan = plan_open(&OpenRequest {
            exe: "/home/user/bin/lumen",
            current: &current,
            systemd: &systemd,
            desktop: &desktop,
            prefer_systemd: true,
            unit: "lumen-gui-test",
        });
        assert!(plan.systemd);
        assert_eq!(plan.argv[0], "systemd-run");
        assert!(plan.argv.iter().any(|arg| arg == "--user"));
        assert!(plan.argv.iter().any(|arg| arg == "--collect"));
        assert!(plan.argv.iter().any(|arg| arg == "--unit=lumen-gui-test"));
        assert!(plan
            .argv
            .iter()
            .any(|arg| arg == "--setenv=WAYLAND_DISPLAY=wayland-1"));
        assert!(plan.argv.iter().any(|arg| arg == "--setenv=DISPLAY=:1"));
        assert!(plan
            .argv
            .iter()
            .any(|arg| arg == "--setenv=GPU_DEVICE=card0"));
        assert!(plan.argv.iter().any(|arg| arg == "--"));
        assert!(plan.argv.iter().any(|arg| arg == "/home/user/bin/lumen"));
        assert!(plan.argv.iter().any(|arg| arg == "--control-socket"));
        assert!(!plan.argv.iter().any(|arg| arg.contains("SECRET")));
        assert_eq!(
            plan.fallback_argv,
            vec![
                "setsid".to_string(),
                "nohup".to_string(),
                "/home/user/bin/lumen".to_string(),
                "--control-socket".to_string(),
            ]
        );
        let fallback = plan_open(&OpenRequest {
            exe: "/home/user/bin/lumen",
            current: &current,
            systemd: &systemd,
            desktop: &desktop,
            prefer_systemd: false,
            unit: "lumen-gui-test",
        });
        assert!(!fallback.systemd);
        assert_eq!(fallback.argv, fallback.fallback_argv);
        assert!(cmdline_names_lumen(b"/usr/bin/lumen\0--control-socket\0"));
        assert!(!cmdline_names_lumen(b"/usr/bin/lumen-other\0"));
        assert!(!cmdline_names_lumen(b"not-lumen\0"));
    }

    fn native_catalog() -> Catalog {
        Catalog {
            harnesses: vec![
                HarnessChoice {
                    id: "agent".into(),
                    label: "Agent".into(),
                    accepts_endpoints: false,
                    accepts_native: true,
                    native: Vec::new(),
                },
                HarnessChoice {
                    id: "other".into(),
                    label: "Other".into(),
                    accepts_endpoints: false,
                    accepts_native: true,
                    native: Vec::new(),
                },
                HarnessChoice {
                    id: "plain".into(),
                    label: "Plain".into(),
                    accepts_endpoints: true,
                    accepts_native: false,
                    native: Vec::new(),
                },
            ],
            endpoints: Vec::new(),
        }
    }

    #[test]
    fn an_unloaded_native_list_is_fetched_on_demand() {
        let root = scratch("native");
        let folder = root.join("project");
        std::fs::create_dir_all(&folder).unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_probe = calls.clone();
        let seen_probe = seen.clone();
        let fetcher: super::NativeFetcher = std::sync::Arc::new(move |id: &str| {
            calls_probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            seen_probe.lock().unwrap().push(id.to_string());
            match id {
                "agent" => Ok(vec!["opencode/deepseek-v4.1-flash-free".into()]),
                "other" => Err("probe failed".into()),
                _ => Err("missing".into()),
            }
        });
        let mut engine =
            super::Engine::with_native_fetcher(vec!["agent".into()], native_catalog(), fetcher);
        let listed = engine.handle(super::Request {
            cmd: "list-models".into(),
            ..super::Request::default()
        });
        assert_eq!(listed["ok"], true, "{listed}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let names = seen.lock().unwrap().clone();
        assert_eq!(names, vec!["agent".to_string(), "other".to_string()]);
        assert!(listed["models"].as_array().unwrap().iter().any(|row| {
            row["harness"] == "agent"
                && row["model"] == "opencode/deepseek-v4.1-flash-free"
                && row["endpoint"] == ""
        }));
        assert_eq!(listed["warning"], "could not load models for other");
        let created = engine.handle(new_request(
            &folder.display().to_string(),
            "opencode/deepseek-v4.1-flash-free",
            "",
        ));
        assert_eq!(created["ok"], true, "{created}");
        assert!(created.get("warning").is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let launch = engine
            .planned_launch(created["thread"].as_u64().unwrap())
            .unwrap();
        assert_eq!(launch.model, "opencode/deepseek-v4.1-flash-free");
        assert!(launch.endpoint_id.is_empty());
        let rejected = engine.handle(new_request(
            &folder.display().to_string(),
            "not-in-the-list",
            "",
        ));
        assert_eq!(rejected["error"], "unknown model");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        let failing: super::NativeFetcher =
            std::sync::Arc::new(|_id: &str| Err("probe failed".into()));
        let mut unverified =
            super::Engine::with_native_fetcher(vec!["agent".into()], native_catalog(), failing);
        let accepted = unverified.handle(new_request(
            &folder.display().to_string(),
            "opencode/deepseek-v4.1-flash-free",
            "",
        ));
        assert_eq!(accepted["ok"], true, "{accepted}");
        assert_eq!(
            accepted["warning"],
            "could not load models for agent; accepted opencode/deepseek-v4.1-flash-free"
        );
        let launch = unverified
            .planned_launch(accepted["thread"].as_u64().unwrap())
            .unwrap();
        assert_eq!(launch.model, "opencode/deepseek-v4.1-flash-free");
        let still_unloaded = unverified.handle(super::Request {
            cmd: "list-models".into(),
            ..super::Request::default()
        });
        assert!(still_unloaded["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["harness"] == "agent" && row["model"] == "" }));
        let _ = std::fs::remove_dir_all(&root);
    }
}
