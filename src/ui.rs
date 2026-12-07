// SPDX-License-Identifier: Apache-2.0

//! COSMIC window. Theme, spacing, and fonts come from libcosmic so the
//! desktop theme (including a dark theme) applies without a private palette.

use crate::config::{self, Config, EndpointConfig, HarnessConfig};
use crate::events::{AgentEvent, PermissionOption, PromptCmd, SessionLaunch};
use crate::history::{self, history_label};
use crate::server::{self, Probe};
use cosmic::app::{Settings, Task};
use cosmic::iced::{Alignment, Length, Size, Subscription};
use cosmic::widget::nav_bar;
use cosmic::{executor, iced, widget, Application, ApplicationExt, Core, Element};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::sync::Arc;
use std::time::Instant;
use tokio::process::Child;
use tokio::sync::{mpsc, Mutex};

pub fn run() -> cosmic::iced::Result {
    let flags = load_flags();
    let settings = Settings::default().size(Size::new(flags.width, flags.height));
    cosmic::app::run::<App>(settings, flags)
}

struct Flags {
    config: Config,
    config_dir: std::path::PathBuf,
    demo: bool,
    width: f32,
    height: f32,
    config_error: Option<String>,
}

fn load_flags() -> Flags {
    let mut demo = false;
    let mut width = 1280.0_f32;
    let mut height = 800.0_f32;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--geometry" => {
                if let Some((w, h)) = args.next().as_deref().and_then(|spec| spec.split_once('x')) {
                    if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                        width = w.clamp(960.0, 3840.0);
                        height = h.clamp(640.0, 2400.0);
                    }
                }
            }
            _ => {
                print_help();
                std::process::exit(2);
            }
        }
    }
    let config_dir = config::config_dir();
    let (config, config_error) = match config::load(&config_dir) {
        Ok(config) => (config, None),
        Err(err) => (
            Config::parse(config::EXAMPLE).expect("built-in example config parses"),
            Some(err),
        ),
    };
    Flags {
        config,
        config_dir,
        demo,
        width,
        height,
        config_error,
    }
}

fn print_help() {
    println!(
        "\
Lumen — watch local AI agents

Usage:
  lumen [--demo] [--geometry WxH]

Config:
  $XDG_CONFIG_HOME/agent-viewer/config.toml
  or ~/.config/agent-viewer/config.toml

--demo    Open a sample session. Nothing is sent to a harness or a server.
--geometry WxH   Window size in logical pixels. Example: 1440x900
"
    );
}

struct Exchange {
    harness: String,
    user: String,
    assistant: String,
}

struct ToolRow {
    id: String,
    name: String,
    args: String,
    status: String,
    result: String,
    elapsed_ms: Option<u128>,
    logged: bool,
}

struct PermissionUi {
    key: u64,
    title: String,
    options: Vec<PermissionOption>,
}

struct StartPack {
    kind: String,
    launch: SessionLaunch,
    cmd_rx: Option<mpsc::UnboundedReceiver<PromptCmd>>,
    ev_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
}

impl StartPack {
    fn launch(mut self) -> Result<(), String> {
        let driver = crate::harness::load(&self.kind)?;
        let cmd_rx = self
            .cmd_rx
            .take()
            .ok_or_else(|| "missing command channel".to_string())?;
        let ev_tx = self
            .ev_tx
            .take()
            .ok_or_else(|| "missing event channel".to_string())?;
        driver.start(self.launch, cmd_rx, ev_tx);
        Ok(())
    }
}

struct App {
    core: Core,
    nav_model: nav_bar::Model,
    config: Config,
    config_dir: std::path::PathBuf,
    demo: bool,
    endpoint_index: usize,
    model_index: usize,
    endpoint_labels: Vec<String>,
    model_labels: Vec<String>,
    model_status: String,
    input: String,
    exchanges: Vec<Exchange>,
    pending_user: Option<String>,
    pending_harness: String,
    pending_prompt: Option<String>,
    live_reply: String,
    reasoning: String,
    reasoning_open: bool,
    tools: Vec<ToolRow>,
    banner: String,
    harness_status: String,
    turn_active: bool,
    server_status: String,
    server: Option<Child>,
    server_owned: bool,
    external_up: bool,
    tokens_per_sec: Option<f64>,
    token_counter: Option<f64>,
    token_counter_at: Option<Instant>,
    vram: Option<(u64, u64)>,
    poll_inflight: bool,
    stop_server_queued: bool,
    history_path: std::path::PathBuf,
    cmd_tx: Option<mpsc::UnboundedSender<PromptCmd>>,
    events: Option<Arc<Mutex<mpsc::UnboundedReceiver<AgentEvent>>>>,
    starter: Option<Arc<Mutex<Option<StartPack>>>>,
    gen: u64,
    permission: Option<PermissionUi>,
}

#[derive(Clone, Debug)]
enum Message {
    Input(String),
    Send,
    Cancel,
    Endpoint(usize),
    Model(usize),
    ToggleReasoning,
    AutoStop(bool),
    StartServer,
    StopServer,
    ServerStopped,
    PollStats,
    Sample(Probe),
    Models(Vec<String>),
    ModelsFailed(String),
    Agent { gen: u64, event: Option<AgentEvent> },
    PermissionChosen(u64, String),
}

impl Application for App {
    type Executor = executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = "app.lumen.AgentViewer";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, flags: Self::Flags) -> (Self, Task<Self::Message>) {
        let mut nav_model = nav_bar::Model::builder().text_ellipsize_middle().build();
        for harness in &flags.config.harnesses {
            nav_model
                .insert()
                .text(harness.label.clone())
                .data(harness.id.clone());
        }
        if !flags.config.harnesses.is_empty() {
            nav_model.activate_position(0);
        }
        let endpoint_labels = flags
            .config
            .endpoints
            .iter()
            .map(|endpoint| endpoint.label.clone())
            .collect::<Vec<_>>();
        let endpoint_index = flags
            .config
            .endpoints
            .iter()
            .position(|endpoint| endpoint.id == flags.config.server.endpoint)
            .unwrap_or(0);
        let fallback_model = flags
            .config
            .endpoints
            .get(endpoint_index)
            .and_then(|endpoint| endpoint.default_model.clone())
            .unwrap_or_else(|| "local".into());
        let history_path = history::session_path(&history::data_dir());
        let mut app = Self {
            core,
            nav_model,
            config: flags.config,
            config_dir: flags.config_dir,
            demo: flags.demo,
            endpoint_index,
            model_index: 0,
            endpoint_labels,
            model_labels: vec![fallback_model],
            model_status: if flags.demo {
                "Inkling · inkling".into()
            } else {
                "Looking up models…".into()
            },
            input: String::new(),
            exchanges: Vec::new(),
            pending_user: None,
            pending_harness: String::new(),
            pending_prompt: None,
            live_reply: String::new(),
            reasoning: String::new(),
            reasoning_open: true,
            tools: Vec::new(),
            banner: flags.config_error.unwrap_or_default(),
            harness_status: if flags.demo {
                "Sample session".into()
            } else {
                "Idle".into()
            },
            turn_active: false,
            server_status: "stopped".into(),
            server: None,
            server_owned: false,
            external_up: false,
            tokens_per_sec: None,
            token_counter: None,
            token_counter_at: None,
            vram: None,
            poll_inflight: false,
            stop_server_queued: false,
            history_path,
            cmd_tx: None,
            events: None,
            starter: None,
            gen: 0,
            permission: None,
        };
        if flags.demo {
            app.model_labels = vec!["inkling".into()];
            app.load_sample();
        }
        let title = app.update_title();
        let models = if flags.demo {
            cosmic::task::none()
        } else {
            app.refresh_models()
        };
        (app, cosmic::task::batch(vec![title, models]))
    }

    fn nav_model(&self) -> Option<&nav_bar::Model> {
        Some(&self.nav_model)
    }

    fn on_nav_select(&mut self, id: nav_bar::Id) -> Task<Self::Message> {
        let previous = self.active_id();
        self.nav_model.activate(id);
        if previous != self.active_id() {
            self.stop_harness();
            self.harness_status = "Idle".into();
        }
        self.update_title()
    }

    fn header_start(&self) -> Vec<Element<'_, Self::Message>> {
        Vec::new()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        if self.demo {
            return Subscription::none();
        }
        iced::time::every(self.config.stats_period()).map(|_| Message::PollStats)
    }

    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::Input(text) => {
                self.input = text;
                cosmic::task::none()
            }
            Message::Send => self.send(),
            Message::Cancel => {
                if let Some(tx) = &self.cmd_tx {
                    let _ = tx.send(PromptCmd::Cancel);
                }
                cosmic::task::none()
            }
            Message::Endpoint(index) => {
                self.endpoint_index = index;
                self.model_index = 0;
                self.model_status = "Looking up models…".into();
                if self.demo {
                    cosmic::task::none()
                } else {
                    self.refresh_models()
                }
            }
            Message::Model(index) => {
                self.model_index = index;
                if let Some(label) = self.endpoint_labels.get(self.endpoint_index) {
                    if let Some(model) = self.model_labels.get(index) {
                        self.model_status = format!("{label} · {model}");
                    }
                }
                cosmic::task::none()
            }
            Message::ToggleReasoning => {
                self.reasoning_open = !self.reasoning_open;
                cosmic::task::none()
            }
            Message::AutoStop(value) => {
                self.config.auto_stop_server = value;
                if let Err(err) = config::write_auto_stop(&self.config_dir, value) {
                    self.banner = err;
                }
                cosmic::task::none()
            }
            Message::StartServer => self.start_server(),
            Message::StopServer => self.spawn_stop(),
            Message::ServerStopped => {
                self.server_status = "stopped".into();
                self.server_owned = false;
                cosmic::task::none()
            }
            Message::PollStats => self.poll_stats(),
            Message::Sample(probe) => {
                self.poll_inflight = false;
                self.apply_probe(probe);
                cosmic::task::none()
            }
            Message::Models(models) => {
                self.set_models(models);
                cosmic::task::none()
            }
            Message::ModelsFailed(err) => {
                self.model_status = err;
                cosmic::task::none()
            }
            Message::PermissionChosen(key, option_id) => {
                if let Some(tx) = &self.cmd_tx {
                    let _ = tx.send(PromptCmd::Permission {
                        request_key: key,
                        option_id,
                    });
                }
                self.permission = None;
                cosmic::task::none()
            }
            Message::Agent { gen, event } => {
                let mut restart = gen == self.gen && event.is_some();
                if gen == self.gen {
                    match event {
                        Some(event) => {
                            if self.handle_event(event) {
                                restart = false;
                            }
                        }
                        None => {
                            self.turn_active = false;
                            self.cmd_tx = None;
                            restart = false;
                        }
                    }
                } else {
                    restart = false;
                }
                let stop = if self.stop_server_queued {
                    self.stop_server_queued = false;
                    self.spawn_stop()
                } else {
                    cosmic::task::none()
                };
                let next = if restart {
                    self.pump()
                } else {
                    cosmic::task::none()
                };
                cosmic::task::batch(vec![stop, next])
            }
        }
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let space = cosmic::theme::spacing();
        let mut column = widget::Column::new()
            .spacing(space.space_s)
            .padding([space.space_xs, space.space_m])
            .width(Length::Fill)
            .height(Length::Fill);
        if !self.banner.is_empty() {
            column = column.push(widget::text::caption(&self.banner).width(Length::Fill));
        }
        if self.demo {
            column = column.push(
                widget::text::caption("Sample session. Nothing is sent to a harness or a server.")
                    .width(Length::Fill),
            );
        }
        column = column
            .push(self.toolbar())
            .push(self.transcript())
            .push(self.reasoning_panel())
            .push(self.tool_log())
            .push(self.composer())
            .push(
                widget::text::caption(format!(
                    "{}  ·  History {}",
                    self.harness_status,
                    history_label()
                ))
                .width(Length::Fill),
            );
        column.into()
    }
}

impl App {
    fn load_sample(&mut self) {
        self.exchanges.push(Exchange {
            harness: "Grok Build".into(),
            user: "Read notes.md and draft a short status update.".into(),
            assistant: "\
## Status

The notes file is short.

- Item one is done.
- Item two is open.

```rust
fn ready() -> bool {
    true
}
```
"
            .into(),
        });
        self.reasoning = "\
The notes file is the source for this update. Read it first, then summarize the open item. Do not invent owners or dates."
            .into();
        self.tools.push(ToolRow {
            id: "call-1".into(),
            name: "read_file".into(),
            args: "{\"path\":\"notes.md\"}".into(),
            status: "completed".into(),
            result: "3 lines".into(),
            elapsed_ms: Some(42),
            logged: true,
        });
    }

    fn update_title(&mut self) -> Task<Message> {
        let header = "Lumen".to_string();
        let window = self
            .active_harness()
            .map(|harness| format!("Lumen — {}", harness.label))
            .unwrap_or_else(|| "Lumen".into());
        self.set_header_title(header);
        if let Some(id) = self.core.main_window_id() {
            self.set_window_title(window, id)
        } else {
            cosmic::task::none()
        }
    }

    fn active_id(&self) -> Option<String> {
        self.nav_model.active_data::<String>().cloned()
    }

    fn active_harness(&self) -> Option<&HarnessConfig> {
        let id = self.nav_model.active_data::<String>()?;
        self.config
            .harnesses
            .iter()
            .find(|harness| &harness.id == id)
    }

    fn selected_endpoint(&self) -> Option<EndpointConfig> {
        self.config.endpoints.get(self.endpoint_index).cloned()
    }

    fn selected_model(&self) -> String {
        self.model_labels
            .get(self.model_index)
            .cloned()
            .unwrap_or_else(|| "local".into())
    }

    fn server_endpoint(&self) -> Option<&EndpointConfig> {
        let id = &self.config.server.endpoint;
        self.config
            .endpoints
            .iter()
            .find(|endpoint| &endpoint.id == id)
            .or_else(|| self.config.endpoints.first())
    }

    fn refresh_models(&self) -> Task<Message> {
        let Some(endpoint) = self.selected_endpoint() else {
            return cosmic::task::none();
        };
        cosmic::task::future(async move {
            match crate::openai::list_models(&endpoint).await {
                Ok(models) => Message::Models(models),
                Err(err) => Message::ModelsFailed(err),
            }
        })
    }

    fn set_models(&mut self, models: Vec<String>) {
        let label = self
            .endpoint_labels
            .get(self.endpoint_index)
            .cloned()
            .unwrap_or_else(|| "Model".into());
        if models.is_empty() {
            let fallback = self
                .selected_endpoint()
                .and_then(|endpoint| endpoint.default_model)
                .unwrap_or_else(|| "local".into());
            self.model_labels = vec![fallback];
            self.model_index = 0;
            self.model_status = format!("{label}: no models reported");
            return;
        }
        let previous = self.selected_model();
        self.model_index = models
            .iter()
            .position(|model| model == &previous)
            .unwrap_or(0);
        self.model_labels = models;
        if let Some(model) = self.model_labels.get(self.model_index) {
            self.model_status = format!("{label} · {model}");
        }
    }

    fn send(&mut self) -> Task<Message> {
        let text = self.input.trim().to_string();
        if text.is_empty() || self.turn_active {
            return cosmic::task::none();
        }
        if let Some(harness) = self.active_harness() {
            if !self.demo && harness.kind == "plain" && self.selected_endpoint().is_none() {
                self.banner = "Add an endpoint to the config file before using plain chat.".into();
                return cosmic::task::none();
            }
            if !self.demo && harness.kind == "acp" && harness.command.is_empty() {
                self.banner = "This harness has no command. Set command in the config file.".into();
                return cosmic::task::none();
            }
        } else if !self.demo {
            self.banner = "Add a harness to the config file.".into();
            return cosmic::task::none();
        }
        self.input.clear();
        self.banner.clear();
        self.permission = None;
        self.turn_active = true;
        self.live_reply.clear();
        self.reasoning.clear();
        self.pending_user = Some(text.clone());
        self.pending_harness = self
            .active_harness()
            .map(|harness| harness.label.clone())
            .unwrap_or_else(|| "Lumen".into());
        self.append_history(&serde_json::json!({
            "ts": history::utc_iso(),
            "role": "user",
            "harness": self.pending_harness,
            "text": text,
        }));
        if self.cmd_tx.is_none() {
            self.pending_prompt = Some(text);
            self.start_harness()
        } else {
            self.dispatch_user(text);
            cosmic::task::none()
        }
    }

    fn dispatch_user(&mut self, text: String) {
        let Some(tx) = &self.cmd_tx else {
            self.banner = "The harness is not running.".into();
            self.turn_active = false;
            return;
        };
        let endpoint = self
            .selected_endpoint()
            .unwrap_or_else(EndpointConfig::fallback);
        let model = self.selected_model();
        if tx
            .send(PromptCmd::User {
                text,
                model,
                endpoint,
            })
            .is_err()
        {
            self.banner = "The harness stopped before the message was sent.".into();
            self.turn_active = false;
        }
    }

    fn start_harness(&mut self) -> Task<Message> {
        let kind = if self.demo {
            "demo".to_string()
        } else {
            match self.active_harness() {
                Some(harness) => harness.kind.clone(),
                None => {
                    self.banner = "Add a harness to the config file.".into();
                    self.turn_active = false;
                    return cosmic::task::none();
                }
            }
        };
        let launch = self.launch_for_active();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        self.cmd_tx = Some(cmd_tx);
        self.gen = self.gen.wrapping_add(1);
        self.events = Some(Arc::new(Mutex::new(ev_rx)));
        self.starter = Some(Arc::new(Mutex::new(Some(StartPack {
            kind,
            launch,
            cmd_rx: Some(cmd_rx),
            ev_tx: Some(ev_tx),
        }))));
        self.harness_status = "Starting".into();
        self.pump()
    }

    fn launch_for_active(&self) -> SessionLaunch {
        let harness = self.active_harness();
        SessionLaunch {
            command: harness
                .map(|harness| harness.command.clone())
                .unwrap_or_default(),
            work_dir: config::resolve_work_dir(&self.config),
            always_approve: harness
                .map(|harness| harness.always_approve)
                .unwrap_or(true),
            system_prompt: harness.and_then(|harness| harness.system_prompt.clone()),
        }
    }

    fn stop_harness(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        self.cmd_tx = None;
        self.events = None;
        self.starter = None;
        self.turn_active = false;
        self.pending_prompt = None;
        self.permission = None;
    }

    fn pump(&self) -> Task<Message> {
        let gen = self.gen;
        let events = self.events.clone();
        let starter = self.starter.clone();
        cosmic::task::future(async move {
            if let Some(starter) = starter {
                if let Some(start) = starter.lock().await.take() {
                    if let Err(err) = start.launch() {
                        return Message::Agent {
                            gen,
                            event: Some(AgentEvent::Error(err)),
                        };
                    }
                }
            }
            let event = match events {
                Some(events) => events.lock().await.recv().await,
                None => None,
            };
            Message::Agent { gen, event }
        })
    }

    /// Returns true when the pump must stop.
    fn handle_event(&mut self, event: AgentEvent) -> bool {
        match event {
            AgentEvent::Ready => {
                self.harness_status = "Ready".into();
                if let Some(text) = self.pending_prompt.take() {
                    self.dispatch_user(text);
                }
                false
            }
            AgentEvent::Status(text) => {
                if !text.is_empty() {
                    self.harness_status = text;
                }
                false
            }
            AgentEvent::Error(text) => {
                self.banner = crate::redact::redact(&text);
                self.turn_active = false;
                let startup = self.pending_prompt.take().is_some();
                if startup {
                    self.stop_harness();
                    true
                } else {
                    false
                }
            }
            AgentEvent::ReasoningDelta(text) => {
                push_capped(&mut self.reasoning, &text);
                false
            }
            AgentEvent::MessageDelta(text) => {
                push_capped(&mut self.live_reply, &text);
                false
            }
            AgentEvent::ToolUpsert {
                id,
                name,
                title,
                args_summary,
                status,
                result_summary,
                elapsed_ms,
            } => {
                self.upsert_tool(
                    id,
                    name.or(title),
                    args_summary,
                    status,
                    result_summary,
                    elapsed_ms,
                );
                false
            }
            AgentEvent::Permission {
                request_key,
                title,
                options,
            } => {
                self.permission = Some(PermissionUi {
                    key: request_key,
                    title,
                    options,
                });
                false
            }
            AgentEvent::TurnFinished { stop_reason } => {
                self.finish_turn(&stop_reason);
                false
            }
            AgentEvent::Exited => {
                self.turn_active = false;
                self.cmd_tx = None;
                if self.harness_status != "Sample session" {
                    self.harness_status = "Stopped".into();
                }
                true
            }
        }
    }

    fn upsert_tool(
        &mut self,
        id: String,
        name: Option<String>,
        args: Option<String>,
        status: Option<String>,
        result: Option<String>,
        elapsed_ms: Option<u128>,
    ) {
        if let Some(row) = self.tools.iter_mut().rev().find(|row| row.id == id) {
            if let Some(name) = name {
                if !name.is_empty() {
                    row.name = name;
                }
            }
            if let Some(args) = args {
                if !args.is_empty() {
                    row.args = args;
                }
            }
            if let Some(status) = status {
                row.status = status;
            }
            if let Some(result) = result {
                row.result = result;
            }
            if elapsed_ms.is_some() {
                row.elapsed_ms = elapsed_ms;
            }
            return;
        }
        if self.tools.len() >= 200 {
            self.tools.remove(0);
        }
        self.tools.push(ToolRow {
            id,
            name: name.unwrap_or_else(|| "tool".into()),
            args: args.unwrap_or_default(),
            status: status.unwrap_or_else(|| "pending".into()),
            result: result.unwrap_or_default(),
            elapsed_ms,
            logged: false,
        });
    }

    fn finish_turn(&mut self, stop_reason: &str) {
        self.turn_active = false;
        self.harness_status = format!("Finished ({stop_reason})");
        if let Some(user) = self.pending_user.take() {
            self.exchanges.push(Exchange {
                harness: self.pending_harness.clone(),
                user,
                assistant: std::mem::take(&mut self.live_reply),
            });
        }
        self.commit_turn_history();
        if self.config.auto_stop_server && self.server_owned {
            self.stop_server_queued = true;
        }
    }

    fn commit_turn_history(&mut self) {
        let mut lines = Vec::new();
        if !self.reasoning.is_empty() {
            lines.push(serde_json::json!({
                "ts": history::utc_iso(),
                "role": "reasoning",
                "text": self.reasoning,
            }));
        }
        if let Some(last) = self.exchanges.last() {
            if !last.assistant.is_empty() {
                lines.push(serde_json::json!({
                    "ts": history::utc_iso(),
                    "role": "assistant",
                    "text": last.assistant,
                }));
            }
        }
        for row in &self.tools {
            if row.logged {
                continue;
            }
            lines.push(serde_json::json!({
                "ts": history::utc_iso(),
                "role": "tool",
                "id": row.id,
                "name": row.name,
                "args": row.args,
                "status": row.status,
                "result": row.result,
                "elapsed_ms": row.elapsed_ms,
            }));
        }
        for row in &mut self.tools {
            row.logged = true;
        }
        for line in &lines {
            self.append_history(line);
        }
    }

    fn append_history(&mut self, value: &serde_json::Value) {
        if self.demo {
            return;
        }
        if let Err(err) = history::append_line(&self.history_path, value) {
            self.banner = format!("Could not write session history: {err}");
        }
    }

    fn note_child_exit(&mut self) {
        let exited = self
            .server
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten();
        if exited.is_some() {
            self.server = None;
            self.server_owned = false;
            self.server_status = "exited".into();
            self.external_up = false;
        }
    }

    fn start_server(&mut self) -> Task<Message> {
        self.note_child_exit();
        if self.server_owned || self.external_up {
            return cosmic::task::none();
        }
        match server::spawn_server(
            &self.config.server.command,
            &config::resolve_work_dir(&self.config),
        ) {
            Ok(child) => {
                self.server = Some(child);
                self.server_owned = true;
                self.server_status = "starting".into();
                self.banner.clear();
            }
            Err(err) => self.banner = err,
        }
        cosmic::task::none()
    }

    fn spawn_stop(&mut self) -> Task<Message> {
        let Some(child) = self.server.take() else {
            return cosmic::task::none();
        };
        self.server_owned = false;
        self.server_status = "stopping".into();
        cosmic::task::future(async move {
            server::stop_child(child).await;
            Message::ServerStopped
        })
    }

    fn poll_stats(&mut self) -> Task<Message> {
        self.note_child_exit();
        if self.poll_inflight {
            return cosmic::task::none();
        }
        let Some(endpoint) = self.server_endpoint().cloned() else {
            return cosmic::task::none();
        };
        self.poll_inflight = true;
        let query_vram = self.server_owned || self.external_up;
        cosmic::task::future(async move {
            let probe = server::probe(&endpoint.base_url, query_vram).await;
            Message::Sample(probe)
        })
    }

    fn apply_probe(&mut self, probe: Probe) {
        self.external_up = probe.health_ok && !self.server_owned;
        if self.server_owned && probe.health_ok {
            self.server_status = "running".into();
        } else if self.server_owned && self.server_status == "running" && !probe.health_ok {
            self.server_status = "starting".into();
        }
        if !probe.health_ok && !self.server_owned {
            self.tokens_per_sec = None;
            self.token_counter = None;
            self.token_counter_at = None;
        }
        if let Some(total) = probe.predicted_total {
            let now = Instant::now();
            if let (Some(previous), Some(at)) = (self.token_counter, self.token_counter_at) {
                let dt = now.duration_since(at).as_secs_f64();
                if dt >= 0.5 && total >= previous {
                    self.tokens_per_sec = Some((total - previous) / dt);
                }
            }
            self.token_counter = Some(total);
            self.token_counter_at = Some(now);
        }
        if probe.vram_total_mib.is_some() {
            self.vram = Some((
                probe.vram_used_mib.unwrap_or(0),
                probe.vram_total_mib.unwrap_or(0),
            ));
        }
    }

    fn toolbar(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing().space_xs;
        let endpoints = picker(
            &self.endpoint_labels,
            self.endpoint_index,
            Message::Endpoint,
        );
        let models = picker(&self.model_labels, self.model_index, Message::Model);
        let start = widget::button::suggested("Start");
        let start: Element<_> = if self.can_start() {
            start.on_press(Message::StartServer).into()
        } else {
            start.into()
        };
        let stop = widget::button::destructive("Stop");
        let stop: Element<_> = if self.server_owned {
            stop.on_press(Message::StopServer).into()
        } else {
            stop.into()
        };
        let rate = match self.tokens_per_sec {
            Some(value) => format!("{value:.1} tok/s"),
            None => "— tok/s".into(),
        };
        let vram = match self.vram {
            Some((used, total)) => format!("VRAM {used} / {total} MiB"),
            None => "VRAM n/a".into(),
        };
        let status = if self.server_owned {
            format!("Local server: {}", self.server_status)
        } else if self.external_up {
            "Local server: running".into()
        } else {
            "Local server: stopped".into()
        };
        widget::Column::new()
            .spacing(space)
            .push(
                widget::Row::new()
                    .spacing(space)
                    .align_y(Alignment::Center)
                    .push(widget::text::body("Model"))
                    .push(endpoints)
                    .push(models)
                    .push(widget::space::horizontal())
                    .push(widget::text::body(status))
                    .push(widget::text::caption(rate))
                    .push(widget::text::caption(vram))
                    .push(start)
                    .push(stop),
            )
            .push(widget::text::caption(&self.model_status))
            .push(
                widget::checkbox(self.config.auto_stop_server)
                    .label("Stop the local server when a run finishes")
                    .on_toggle(Message::AutoStop),
            )
            .into()
    }

    fn can_start(&self) -> bool {
        !self.server_owned && !self.external_up && !self.config.server.command.is_empty()
    }

    fn transcript(&self) -> Element<'_, Message> {
        let mut children: Vec<Element<_>> = Vec::new();
        if self.exchanges.is_empty() && self.pending_user.is_none() {
            children.push(
                widget::text::body("Send a message to start the selected harness.")
                    .width(Length::Fill)
                    .into(),
            );
        }
        for exchange in &self.exchanges {
            children.push(user_bubble(&exchange.harness, &exchange.user));
            if !exchange.assistant.is_empty() {
                children.push(markdown_view(&exchange.assistant));
            }
        }
        if let Some(user) = &self.pending_user {
            children.push(user_bubble(&self.pending_harness, user));
            if self.turn_active && self.live_reply.is_empty() {
                children.push(widget::text::caption("Working…").into());
            }
            if !self.live_reply.is_empty() {
                children.push(markdown_view(&self.live_reply));
            }
        }
        widget::scrollable(
            widget::column::with_children(children)
                .spacing(cosmic::theme::spacing().space_s)
                .width(Length::Fill),
        )
        .height(Length::Fill)
        .width(Length::Fill)
        .into()
    }

    fn reasoning_panel(&self) -> Element<'_, Message> {
        let label = if self.reasoning_open {
            "Hide reasoning"
        } else {
            "Show reasoning"
        };
        let mut column = widget::Column::new()
            .spacing(cosmic::theme::spacing().space_xs)
            .push(widget::button::standard(label).on_press(Message::ToggleReasoning));
        if self.reasoning_open {
            let body = if self.reasoning.is_empty() {
                "Reasoning appears here while the agent is working.".to_string()
            } else {
                self.reasoning.clone()
            };
            let lines = body.lines().filter(|line| !line.is_empty()).count().max(1);
            let height = ((lines as f32) * 24.0 + 16.0).clamp(56.0, 180.0);
            column = column.push(
                widget::container(
                    widget::scrollable(widget::text::body(body).width(Length::Fill))
                        .height(Length::Fixed(height))
                        .width(Length::Fill),
                )
                .class(cosmic::theme::style::Container::Card)
                .padding(cosmic::theme::spacing().space_s)
                .width(Length::Fill),
            );
        }
        column.into()
    }

    fn tool_log(&self) -> Element<'_, Message> {
        let mut children: Vec<Element<_>> = vec![widget::text::title4("Tools").into()];
        if self.tools.is_empty() {
            children.push(widget::text::caption("No tool calls yet.").into());
        }
        for row in &self.tools {
            let time = match row.elapsed_ms {
                Some(ms) => format!("{ms} ms"),
                None => "—".into(),
            };
            let summary = if row.result.is_empty() {
                row.args.clone()
            } else if row.args.is_empty() {
                row.result.clone()
            } else {
                format!("{}  →  {}", row.args, row.result)
            };
            children.push(
                widget::Row::new()
                    .spacing(cosmic::theme::spacing().space_s)
                    .push(
                        widget::text::caption(row.name.clone())
                            .width(Length::Fixed(160.0))
                            .font(iced::Font::MONOSPACE),
                    )
                    .push(
                        widget::text::caption(summary)
                            .width(Length::Fill)
                            .font(iced::Font::MONOSPACE),
                    )
                    .push(widget::text::caption(row.status.clone()).width(Length::Fixed(110.0)))
                    .push(widget::text::caption(time).width(Length::Fixed(80.0)))
                    .into(),
            );
        }
        let rows = self.tools.len().max(1).min(4);
        let height = (32.0 + rows as f32 * 28.0).clamp(64.0, 150.0);
        widget::scrollable(
            widget::column::with_children(children)
                .spacing(cosmic::theme::spacing().space_xxs)
                .width(Length::Fill),
        )
        .height(Length::Fixed(height))
        .width(Length::Fill)
        .into()
    }

    fn composer(&self) -> Element<'_, Message> {
        let input = widget::text_input::text_input("Message the agent", &self.input)
            .on_input(Message::Input)
            .on_submit(|_| Message::Send)
            .width(Length::Fill);
        let send = widget::button::suggested("Send");
        let send: Element<_> = if self.turn_active {
            send.into()
        } else {
            send.on_press(Message::Send).into()
        };
        let cancel = widget::button::standard("Stop turn");
        let cancel: Element<_> = if self.turn_active {
            cancel.on_press(Message::Cancel).into()
        } else {
            cancel.into()
        };
        let mut row = widget::Row::new()
            .spacing(cosmic::theme::spacing().space_xs)
            .align_y(Alignment::Center)
            .push(input)
            .push(send)
            .push(cancel);
        if let Some(permission) = &self.permission {
            row = row.push(widget::text::caption(format!(
                "Permission: {}",
                permission.title
            )));
            for option in &permission.options {
                let key = permission.key;
                let id = option.id.clone();
                row = row.push(
                    widget::button::standard(option.label.clone())
                        .on_press(Message::PermissionChosen(key, id)),
                );
            }
        }
        row.into()
    }
}

fn push_capped(target: &mut String, text: &str) {
    const MAX: usize = 400_000;
    if target.len() >= MAX {
        return;
    }
    target.push_str(text);
    if target.len() > MAX {
        target.truncate(MAX);
        target.push('…');
    }
}

fn user_bubble<'a>(harness: &'a str, text: &'a str) -> Element<'a, Message> {
    widget::Column::new()
        .spacing(2)
        .push(widget::text::caption(harness))
        .push(widget::text::body(text).width(Length::Fill))
        .into()
}

fn markdown_view<'a>(src: &str) -> Element<'a, Message> {
    let parser = Parser::new_ext(src, Options::empty());
    let mut children: Vec<Element<'a, Message>> = Vec::new();
    let mut para = String::new();
    let mut code = String::new();
    let mut in_code = false;
    let mut list_depth: i32 = 0;
    for event in parser {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                flush_paragraph(&mut children, &mut para);
                in_code = true;
                code.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                while code.ends_with('\n') {
                    code.pop();
                }
                children.push(code_block(std::mem::take(&mut code)));
            }
            Event::Start(Tag::List(_)) => list_depth += 1,
            Event::End(TagEnd::List(_)) => list_depth = (list_depth - 1).max(0),
            Event::End(TagEnd::Paragraph) if list_depth == 0 => {
                flush_paragraph(&mut children, &mut para);
            }
            Event::End(TagEnd::Item) => {
                let text = std::mem::take(&mut para);
                if !text.trim().is_empty() {
                    let indent = "  ".repeat(list_depth.saturating_sub(1) as usize);
                    children.push(
                        widget::text::body(format!("{indent}• {text}"))
                            .width(Length::Fill)
                            .into(),
                    );
                }
            }
            Event::End(TagEnd::Heading(level)) => {
                let text = std::mem::take(&mut para);
                children.push(heading(level, text));
            }
            Event::Text(text) => {
                if in_code {
                    code.push_str(&text);
                } else {
                    para.push_str(&text);
                }
            }
            Event::Code(text) => {
                para.push('`');
                para.push_str(&text);
                para.push('`');
            }
            Event::SoftBreak | Event::HardBreak => {
                if in_code {
                    code.push('\n');
                } else {
                    para.push('\n');
                }
            }
            _ => {}
        }
    }
    if in_code && !code.is_empty() {
        children.push(code_block(code));
    } else {
        flush_paragraph(&mut children, &mut para);
    }
    if children.is_empty() {
        children.push(widget::text::body("").into());
    }
    widget::column::with_children(children)
        .spacing(cosmic::theme::spacing().space_xs)
        .width(Length::Fill)
        .into()
}

fn flush_paragraph<'a>(children: &mut Vec<Element<'a, Message>>, para: &mut String) {
    let text = std::mem::take(para);
    if text.trim().is_empty() {
        return;
    }
    children.push(widget::text::body(text).width(Length::Fill).into());
}

fn heading<'a>(level: HeadingLevel, text: String) -> Element<'a, Message> {
    match level {
        HeadingLevel::H1 => widget::text::title1(text).into(),
        HeadingLevel::H2 => widget::text::title2(text).into(),
        HeadingLevel::H3 => widget::text::title3(text).into(),
        _ => widget::text::title4(text).into(),
    }
}

fn picker<'a>(
    labels: &'a [String],
    index: usize,
    on_select: fn(usize) -> Message,
) -> Element<'a, Message> {
    if labels.is_empty() {
        return widget::text::caption("none").into();
    }
    let index = index.min(labels.len() - 1);
    widget::dropdown(labels, Some(index), on_select)
        .width(Length::Fixed(168.0))
        .into()
}

fn code_block<'a>(code: String) -> Element<'a, Message> {
    widget::container(widget::text::monotext(code).width(Length::Fill))
        .class(cosmic::theme::style::Container::Card)
        .padding(12)
        .width(Length::Fill)
        .into()
}
