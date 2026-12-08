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
    pub since: u64,
}

#[derive(Clone)]
pub struct Reply {
    slot: Arc<std::sync::Mutex<Option<oneshot::Sender<Value>>>>,
}

impl Reply {
    pub fn send(self, value: Value) {
        if let Ok(mut slot) = self.slot.lock() {
            if let Some(tx) = slot.take() {
                let _ = tx.send(value);
            }
        }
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
    let request = Request {
        cmd: cmd.clone(),
        thread: raw.thread,
        harness,
        machine,
        folder,
        title,
        prompt,
        since: raw.since.unwrap_or(0),
    };
    match cmd.as_str() {
        "list" => Ok(request),
        "status" => Ok(request),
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
        let job = Job {
            request,
            reply: Reply {
                slot: Arc::new(std::sync::Mutex::new(Some(tx))),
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
        if write_value(&mut write, &value).await.is_err() {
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
}

pub fn parse_cli(args: &[String]) -> Result<Cli, String> {
    let mut args = args.iter().map(String::as_str).peekable();
    let Some(cmd) = args.next() else {
        return Err(usage());
    };
    let mut follow = false;
    let mut since = 0_u64;
    let mut harness = String::new();
    let mut machine = String::new();
    let mut folder = String::new();
    let mut title = String::new();
    let mut prompt = String::new();
    let mut words = Vec::new();
    while let Some(arg) = args.next() {
        match arg {
            "--follow" => follow = true,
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
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            other => words.push(other.to_string()),
        }
    }
    if follow && cmd != "tail" {
        return Err("--follow is only valid for tail".into());
    }
    let request = match cmd {
        "list" => {
            if !words.is_empty() {
                return Err(usage());
            }
            Request {
                cmd: "list".into(),
                thread: None,
                harness,
                machine,
                folder,
                title,
                prompt,
                since,
            }
        }
        "status" => {
            if words.len() > 1 {
                return Err(usage());
            }
            Request {
                cmd: "status".into(),
                thread: words.first().map(|text| parse_id(text)).transpose()?,
                harness,
                machine,
                folder,
                title,
                prompt,
                since,
            }
        }
        "new" => {
            if !words.is_empty() {
                return Err(usage());
            }
            Request {
                cmd: "new".into(),
                thread: None,
                harness,
                machine,
                folder,
                title,
                prompt,
                since,
            }
        }
        "send" => {
            if words.is_empty() {
                return Err("thread is required".into());
            }
            let id = parse_id(&words[0])?;
            let text = if prompt.is_empty() {
                words[1..].join(" ")
            } else {
                prompt.clone()
            };
            Request {
                cmd: "send".into(),
                thread: Some(id),
                harness,
                machine,
                folder,
                title,
                prompt: text,
                since,
            }
        }
        "tail" | "stop" | "close" => {
            if words.len() != 1 {
                return Err("thread is required".into());
            }
            Request {
                cmd: cmd.into(),
                thread: Some(parse_id(&words[0])?),
                harness,
                machine,
                folder,
                title,
                prompt,
                since,
            }
        }
        other => return Err(format!("unknown command {other}")),
    };
    Ok(Cli { request, follow })
}

fn parse_id(text: &str) -> Result<u64, String> {
    text.parse()
        .map_err(|_| format!("thread must be a number, got {text}"))
}

fn usage() -> String {
    "\
Usage:
  lumen ctl list
  lumen ctl new --harness NAME --machine local --folder PATH [--title TEXT] [--prompt TEXT]
  lumen ctl send THREAD PROMPT
  lumen ctl status [THREAD]
  lumen ctl tail THREAD [--since N] [--follow]
  lumen ctl stop THREAD
  lumen ctl close THREAD"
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
    if request.since != 0 {
        map.insert("since".into(), json!(request.since));
    }
    Value::Object(map)
}

fn write_line(stream: &mut std::os::unix::net::UnixStream, line: &str) -> std::io::Result<()> {
    stream.write_all(format!("{line}\n").as_bytes())?;
    stream.flush()
}

/// Headless stand-in used by the socket test. It speaks the same commands and
/// runs one local ACP harness. The window applies the same commands to live
/// threads, including a remote machine's `ssh test -d` check.
pub struct Engine {
    command: Vec<String>,
    next: u64,
    threads: Vec<Slot>,
}

struct Slot {
    id: u64,
    title: String,
    harness: String,
    machine: String,
    folder: String,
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
        Self {
            command,
            next: 1,
            threads: Vec::new(),
        }
    }

    pub fn handle(&mut self, request: Request) -> Value {
        self.drain_all();
        match request.cmd.as_str() {
            "list" => success(json!({ "threads": self.snapshots() })),
            "status" => match request.thread {
                None => success(json!({
                    "running": true,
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
            harness: request.harness,
            machine: request.machine,
            folder: request.folder,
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
                harness: String::new(),
                machine: String::new(),
                folder: String::new(),
                title: String::new(),
                prompt,
                since: 0,
            });
            if sent.get("ok") != Some(&json!(true)) {
                return sent;
            }
        }
        success(json!({ "thread": id }))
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
        success(json!({ "thread": id, "closed": true }))
    }

    fn spawn(&mut self, index: usize) -> Result<(), String> {
        let folder = self.threads[index].folder.clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let launch = crate::events::SessionLaunch {
            command: self.command.clone(),
            work_dir: PathBuf::from(&folder),
            always_approve: true,
            ..crate::events::SessionLaunch::default()
        };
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
                    "status": slot.status,
                    "origin": slot.origin,
                })
            })
            .collect()
    }
}

fn dispatch(slot: &Slot, text: &str) -> Result<(), String> {
    let Some(tx) = &slot.cmd else {
        return Err("thread is not running".into());
    };
    tx.send(crate::events::PromptCmd::User {
        text: text.to_string(),
        model: String::new(),
        endpoint: crate::config::EndpointConfig::fallback(),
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
    use super::{allow_peer, mode_bits, parse_cli, parse_request, prepare, reject_folder};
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
    }
}
