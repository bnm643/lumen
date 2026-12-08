// SPDX-License-Identifier: Apache-2.0

//! COSMIC window. Theme, spacing, and fonts come from libcosmic so the
//! desktop theme (including a dark theme) applies without a private palette.

use crate::config::{self, Config, EndpointConfig, HarnessConfig};
use crate::events::{AgentEvent, PermissionOption, PromptCmd, SessionLaunch};
use crate::history::{self, history_label};
use crate::launch::{self, LaunchSettings, Preset, RequestParams};
use crate::server::{self, LocalGate, Probe, RemoteHealth, LOCAL_SERVER_DOWN, REMOTE_UNREACHABLE};
use cosmic::app::{Settings, Task};
use cosmic::iced::core::text::{Ellipsize, EllipsizeHeightLimit, Wrapping};
use cosmic::iced::{Alignment, Length, Size, Subscription};
use cosmic::widget::nav_bar;
use cosmic::{executor, iced, widget, Application, ApplicationExt, Core, Element};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use tokio::process::Child;
use tokio::sync::{mpsc, Mutex};

pub fn run() -> cosmic::iced::Result {
    let flags = load_flags();
    let _instance = match crate::control::claim_instance() {
        Ok(lock) => lock,
        Err(()) => {
            crate::control::request_focus();
            std::process::exit(0);
        }
    };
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
    let mut control_socket = false;
    let mut width = 1280.0_f32;
    let mut height = 800.0_f32;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--control-socket" => control_socket = true,
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--geometry" => {
                if let Some((w, h)) = args.next().as_deref().and_then(|spec| spec.split_once('x')) {
                    if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                        width = w.clamp(480.0, 3840.0);
                        height = h.clamp(560.0, 2400.0);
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
    let (mut config, config_error) = match config::load(&config_dir) {
        Ok(config) => (config, None),
        Err(err) => (
            Config::parse(config::EXAMPLE).expect("built-in example config parses"),
            Some(err),
        ),
    };
    if control_socket {
        config.control_socket = true;
    }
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
  lumen [--demo] [--geometry WxH] [--control-socket]
  lumen ctl --help

Config:
  $XDG_CONFIG_HOME/agent-viewer/config.toml
  or ~/.config/agent-viewer/config.toml

--demo    Open a sample session. Nothing is sent to a harness or a server.
--geometry WxH   Window size in logical pixels. Example: 1440x900
--control-socket   Open the control socket for this process.
"
    );
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Exchange {
    harness: String,
    user: String,
    assistant: String,
    error: String,
    stderr: String,
    #[serde(default)]
    stderr_open: bool,
    /// "12 in, 4 out" when the provider reported usage. Empty otherwise.
    #[serde(default)]
    usage: String,
    /// Set when a turn ends with no assistant text and no tool result.
    #[serde(default)]
    notice: String,
    /// `user` or `remote`. Empty is a prompt typed in the window.
    #[serde(default)]
    origin: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ToolRow {
    id: String,
    name: String,
    args: String,
    status: String,
    result: String,
    elapsed_ms: Option<u128>,
    #[serde(default)]
    logged: bool,
}

/// One conversation. The left column lists these, newest first.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Thread {
    id: u64,
    title: String,
    harness: String,
    /// Model the user asked for. The row does not display this.
    model: String,
    /// Model id the harness reported for this thread. Empty until it does.
    #[serde(default)]
    reported_model: String,
    /// Endpoint id for this thread. Empty does not borrow the window's picker.
    #[serde(default)]
    endpoint: String,
    updated: u64,
    exchanges: Vec<Exchange>,
    #[serde(default)]
    reasoning: String,
    #[serde(default)]
    tools: Vec<ToolRow>,
    /// Machine id. Empty means this computer.
    #[serde(default)]
    machine: String,
    /// Absolute working folder passed as the ACP session cwd.
    #[serde(default)]
    folder: String,
    /// Hidden from the main list. The thread file still has it.
    #[serde(default)]
    archived: bool,
    /// A renamed title is kept when the conversation grows.
    #[serde(default)]
    renamed: bool,
    /// `user` for a thread opened in the window, `remote` for the control socket.
    #[serde(default = "origin_user")]
    origin: String,
    /// Prompts accepted while this thread is in a turn.
    #[serde(skip)]
    queue: Vec<String>,
    /// Transcript events for `tail`, newest cursor last.
    #[serde(skip)]
    log: Vec<serde_json::Value>,
    #[serde(skip)]
    log_at: u64,
}

fn origin_user() -> String {
    "user".into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Threads,
    Center,
    Picker,
}

struct PermissionUi {
    key: u64,
    title: String,
    options: Vec<PermissionOption>,
}

struct FolderPick {
    text: String,
    error: String,
}

/// A harness that is not the one on screen. The process stays up.
struct Parked {
    cmd_tx: Option<mpsc::UnboundedSender<PromptCmd>>,
    events: Option<Arc<Mutex<mpsc::UnboundedReceiver<AgentEvent>>>>,
    starter: Option<Arc<Mutex<Option<StartPack>>>>,
    gen: u64,
    turn_active: bool,
    harness_status: String,
    run_error: String,
    run_failed: bool,
    pending_user: Option<String>,
    pending_harness: String,
    pending_origin: String,
    pending_prompt: Option<String>,
    stderr_tail: String,
    live_reply: String,
    permission: Option<PermissionUi>,
    usage_line: String,
    session_machine: String,
    exit_code: Option<i32>,
    exit_status: Option<crate::session::RunStatus>,
    stopped_by_user: bool,
    started: Option<Instant>,
    last_active: Instant,
    attention: bool,
    empty_reply: bool,
    tail: String,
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
    /// 0 is this computer. Later indexes are `config.machines`.
    machine_index: usize,
    run_error: String,
    /// Machine id of the harness process that is currently running.
    session_machine: String,
    model_index: usize,
    endpoint_labels: Vec<String>,
    model_labels: Vec<String>,
    input: String,
    exchanges: Vec<Exchange>,
    pending_user: Option<String>,
    pending_harness: String,
    pending_prompt: Option<String>,
    stderr_tail: String,
    run_failed: bool,
    hold_for_server: bool,
    key_line: String,
    usage_line: String,
    live_reply: String,
    reasoning: String,
    reasoning_open: bool,
    tools: Vec<ToolRow>,
    banner: String,
    banner_expanded: bool,
    models_error: String,
    models_error_expanded: bool,
    models_failed: bool,
    models_dismissed: bool,
    models_inflight: bool,
    viewport_w: f32,
    viewport_h: f32,
    /// True once a resize event has supplied pixels in the same units as `Core`.
    viewport_physical: bool,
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
    threads: Vec<Thread>,
    thread_id: u64,
    next_thread: u64,
    clock: u64,
    pane: Pane,
    left_open: bool,
    right_open: bool,
    settings_open: bool,
    models_by_endpoint: Vec<Vec<String>>,
    choice_endpoint: Vec<usize>,
    choice_model: Vec<usize>,
    choice_native: Vec<Option<String>>,
    choice_header: Vec<bool>,
    native_models: std::collections::BTreeMap<String, Vec<(String, String)>>,
    thread_menu: Option<u64>,
    delete_confirm: Option<u64>,
    rename_for: Option<u64>,
    rename_text: String,
    show_archived: bool,
    remote_line: String,
    reasoning_choice: usize,
    show_reasoning: bool,
    temperature_text: String,
    top_p_text: String,
    top_k_text: String,
    min_p_text: String,
    max_tokens_text: String,
    system_text: String,
    ctx_choice: usize,
    ctx_custom: String,
    cache_k_choice: usize,
    cache_v_choice: usize,
    gpu_text: String,
    ot_text: String,
    threads_text: String,
    parallel_text: String,
    port_text: String,
    preset_index: usize,
    preset_name: String,
    restart_armed: bool,
    relaunch: Option<Vec<String>>,
    parked: std::collections::HashMap<u64, Parked>,
    show_overview: bool,
    folder_pick: Option<FolderPick>,
    exit_code: Option<i32>,
    exit_status: Option<crate::session::RunStatus>,
    stopped_by_user: bool,
    started: Option<Instant>,
    last_active: Instant,
    empty_reply: bool,
    recent_folders: Vec<String>,
    last_folder: String,
    pending_origin: String,
    control_rx: Option<Arc<Mutex<mpsc::UnboundedReceiver<crate::control::Job>>>>,
    /// Held so the socket is removed when the window exits.
    #[allow(dead_code)]
    control_guard: Option<crate::control::Guard>,
}

#[derive(Clone, Debug)]
enum Message {
    Input(String),
    Send,
    Cancel,
    Model(usize),
    Harness(usize),
    Machine(usize),
    ToggleReasoning,
    AutoStop(bool),
    StartServer,
    StopServer,
    ServerStopped,
    PollStats,
    Sample {
        probe: Probe,
        remote: Option<RemoteHealth>,
    },
    DismissBanner,
    ToggleBanner,
    DismissModels,
    ToggleModels,
    ToggleStderr(usize),
    HealthWait(Result<(), String>),
    Agent {
        id: u64,
        gen: u64,
        event: Option<AgentEvent>,
    },
    ToggleOverview,
    RestartHarness,
    FolderText(String),
    FolderChecked {
        path: String,
        result: Result<(), String>,
    },
    ConfirmFolder,
    ChooseFolder,
    FolderDialog(Option<String>),
    CancelFolder,
    PickRecent(String),
    PermissionChosen(u64, String),
    NewThread,
    OpenThread(u64),
    ThreadMenu(u64),
    ArchiveThread(u64),
    UnarchiveThread(u64),
    AskDelete(u64),
    CancelDelete,
    ConfirmDelete,
    StartRename(u64),
    RenameText(String),
    CommitRename,
    ToggleArchived,
    NativeListed {
        id: String,
        models: Vec<(String, String)>,
    },
    ShowPane(u8),
    ToggleLeft,
    ToggleRight,
    ToggleSettings,
    Reasoning(usize),
    ShowReasoning(bool),
    Temperature(String),
    TopP(String),
    TopK(String),
    MinP(String),
    MaxTokens(String),
    SystemPrompt(String),
    Ctx(usize),
    CtxCustom(String),
    CacheK(usize),
    CacheV(usize),
    Flash(bool),
    GpuLayers(String),
    Ot(String),
    LaunchThreads(String),
    Parallel(String),
    Speculative(bool),
    Vision(usize),
    Port(String),
    Preset(usize),
    LoadPreset,
    PresetName(String),
    SavePreset,
    ApplyRestart,
    ModelLists(Vec<(usize, Result<Vec<String>, String>)>),
    RemoteDone {
        started: bool,
        result: Result<(), String>,
    },
    BootControl,
    Control(crate::control::Job),
    ControlChecked {
        job: crate::control::Job,
        result: Result<(), String>,
        probes: Vec<crate::control::NativeProbe>,
    },
    ControlNative {
        job: crate::control::Job,
        probes: Vec<crate::control::NativeProbe>,
    },
    ControlClosed,
    QuitNow,
}

fn blank_parked() -> Parked {
    Parked {
        cmd_tx: None,
        events: None,
        starter: None,
        gen: 0,
        turn_active: false,
        harness_status: "Idle".into(),
        run_error: String::new(),
        run_failed: false,
        pending_user: None,
        pending_harness: String::new(),
        pending_origin: String::new(),
        pending_prompt: None,
        stderr_tail: String::new(),
        live_reply: String::new(),
        permission: None,
        usage_line: String::new(),
        session_machine: String::new(),
        exit_code: None,
        exit_status: None,
        stopped_by_user: false,
        started: None,
        last_active: Instant::now(),
        attention: false,
        empty_reply: false,
        tail: String::new(),
    }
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
            machine_index: 0,
            run_error: String::new(),
            session_machine: String::new(),
            model_index: 0,
            endpoint_labels,
            model_labels: vec![fallback_model],
            input: String::new(),
            exchanges: Vec::new(),
            pending_user: None,
            pending_harness: String::new(),
            pending_prompt: None,
            stderr_tail: String::new(),
            run_failed: false,
            hold_for_server: false,
            key_line: String::new(),
            usage_line: String::new(),
            live_reply: String::new(),
            reasoning: String::new(),
            reasoning_open: true,
            tools: Vec::new(),
            banner: flags.config_error.unwrap_or_default(),
            banner_expanded: false,
            models_error: String::new(),
            models_error_expanded: false,
            models_failed: false,
            models_dismissed: false,
            models_inflight: false,
            viewport_w: flags.width,
            viewport_h: flags.height,
            viewport_physical: false,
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
            threads: Vec::new(),
            thread_id: 0,
            next_thread: 1,
            clock: 1,
            pane: Pane::Center,
            left_open: true,
            right_open: true,
            settings_open: false,
            models_by_endpoint: Vec::new(),
            choice_endpoint: Vec::new(),
            choice_model: Vec::new(),
            choice_native: Vec::new(),
            choice_header: Vec::new(),
            native_models: std::collections::BTreeMap::new(),
            thread_menu: None,
            delete_confirm: None,
            rename_for: None,
            rename_text: String::new(),
            show_archived: false,
            remote_line: String::new(),
            reasoning_choice: 0,
            show_reasoning: true,
            temperature_text: String::new(),
            top_p_text: String::new(),
            top_k_text: String::new(),
            min_p_text: String::new(),
            max_tokens_text: String::new(),
            system_text: String::new(),
            ctx_choice: 2,
            ctx_custom: "32768".into(),
            cache_k_choice: 1,
            cache_v_choice: 1,
            gpu_text: "99".into(),
            ot_text: String::new(),
            threads_text: "8".into(),
            parallel_text: "1".into(),
            port_text: "8080".into(),
            preset_index: 0,
            preset_name: String::new(),
            restart_armed: false,
            relaunch: None,
            parked: std::collections::HashMap::new(),
            show_overview: false,
            folder_pick: None,
            exit_code: None,
            exit_status: None,
            stopped_by_user: false,
            started: None,
            last_active: Instant::now(),
            empty_reply: false,
            recent_folders: Vec::new(),
            last_folder: String::new(),
            pending_origin: String::new(),
            control_rx: None,
            control_guard: None,
        };
        if !app.demo {
            let (last, recent) = config::read_folders(&app.config_dir);
            app.last_folder = last;
            app.recent_folders = recent
                .into_iter()
                .filter(|path| crate::session::folder_path_ok(path))
                .collect();
            if let Some(suggestion) =
                crate::session::default_folder(&app.config.work_dir, &app.recent_folders)
            {
                if crate::session::folder_path_ok(suggestion)
                    && !app.recent_folders.iter().any(|path| path == suggestion)
                    && suggestion != app.last_folder
                {
                    app.recent_folders.push(suggestion.to_string());
                }
            }
        }
        app.models_by_endpoint = app
            .config
            .endpoints
            .iter()
            .map(|endpoint| {
                vec![endpoint
                    .default_model
                    .clone()
                    .unwrap_or_else(|| "local".into())]
            })
            .collect();
        if flags.demo {
            app.load_sample();
        } else {
            app.load_threads();
        }
        app.rebuild_choices();
        app.sync_launch_text();
        let title = app.update_title();
        let models = if flags.demo {
            cosmic::task::none()
        } else {
            app.refresh_models()
        };
        let control = if flags.demo || !app.config.control_socket {
            cosmic::task::none()
        } else {
            cosmic::task::future(async { Message::BootControl })
        };
        (app, cosmic::task::batch(vec![title, models, control]))
    }

    fn nav_model(&self) -> Option<&nav_bar::Model> {
        None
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
        let waiting = self.attention_count();
        let label = if self.show_overview {
            "Conversation".to_string()
        } else if waiting == 0 {
            "Overview".to_string()
        } else {
            format!("Overview ({waiting})")
        };
        vec![widget::button::standard(label)
            .on_press(Message::ToggleOverview)
            .into()]
    }

    fn on_window_resize(&mut self, _id: cosmic::iced::window::Id, width: f32, height: f32) {
        self.viewport_w = width;
        self.viewport_h = height;
        self.viewport_physical = true;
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
            Message::Send => {
                self.pending_origin = "user".into();
                self.send()
            }
            Message::Cancel => {
                if let Some(tx) = &self.cmd_tx {
                    let _ = tx.send(PromptCmd::Cancel);
                }
                cosmic::task::none()
            }
            Message::Model(index) => {
                if self.choice_header.get(index).copied().unwrap_or(false) {
                    return cosmic::task::none();
                }
                let previous = self.selected_model();
                self.model_index = index;
                if self.selected_model() != previous {
                    self.clear_reported();
                }
                let native = self
                    .choice_native
                    .get(index)
                    .and_then(|item| item.as_ref())
                    .is_some();
                if native {
                    self.note_model_status();
                    self.touch_thread_meta();
                    return cosmic::task::none();
                }
                if let Some(&endpoint) = self.choice_endpoint.get(index) {
                    let changed = endpoint != self.endpoint_index;
                    self.endpoint_index = endpoint;
                    if changed {
                        self.sync_launch_text();
                        self.remote_line.clear();
                    }
                }
                self.note_model_status();
                self.touch_thread_meta();
                cosmic::task::none()
            }
            Message::Harness(index) => {
                let previous = self.active_id();
                self.nav_model.activate_position(index as u16);
                if previous != self.active_id() {
                    self.stop_harness();
                    self.session_machine.clear();
                    self.clear_reported();
                    if !self.demo {
                        self.harness_status = "Idle".into();
                    }
                }
                self.rebuild_choices();
                self.touch_thread_meta();
                let refresh = self.refresh_native_models();
                cosmic::task::batch(vec![self.update_title(), refresh])
            }
            Message::Machine(index) => {
                let index = index.min(self.config.machines.len());
                if index != self.machine_index {
                    self.machine_index = index;
                    if self.cmd_tx.is_some() {
                        self.stop_harness();
                        self.session_machine.clear();
                        self.clear_reported();
                        if !self.demo {
                            self.harness_status = "Idle".into();
                        }
                    }
                    self.run_error.clear();
                    self.remote_line.clear();
                    self.rebuild_choices();
                    self.sync_launch_text();
                    self.touch_thread_meta();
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
                    self.set_banner(err);
                }
                cosmic::task::none()
            }
            Message::DismissBanner => {
                self.clear_banner();
                cosmic::task::none()
            }
            Message::ToggleBanner => {
                self.banner_expanded = !self.banner_expanded;
                cosmic::task::none()
            }
            Message::DismissModels => {
                self.models_dismissed = true;
                self.models_error.clear();
                self.models_error_expanded = false;
                cosmic::task::none()
            }
            Message::ToggleModels => {
                self.models_error_expanded = !self.models_error_expanded;
                cosmic::task::none()
            }
            Message::ToggleStderr(index) => {
                if let Some(exchange) = self.exchanges.get_mut(index) {
                    exchange.stderr_open = !exchange.stderr_open;
                }
                cosmic::task::none()
            }
            Message::HealthWait(result) => {
                if !self.hold_for_server {
                    return cosmic::task::none();
                }
                self.hold_for_server = false;
                match result {
                    Ok(()) => {
                        if self.server_owned {
                            self.server_status = "running".into();
                        } else {
                            self.external_up = true;
                        }
                        let text = self.pending_prompt.clone().unwrap_or_default();
                        if self.cmd_tx.is_none() {
                            self.start_harness()
                        } else {
                            self.pending_prompt = None;
                            self.dispatch_user(text);
                            cosmic::task::none()
                        }
                    }
                    Err(err) => {
                        self.fail_turn(&err);
                        self.set_banner(err);
                        cosmic::task::none()
                    }
                }
            }
            Message::StartServer => self.start_server(),
            Message::StopServer => self.stop_selected(),
            Message::ServerStopped => {
                self.server_status = "stopped".into();
                self.server_owned = false;
                if let Some(argv) = self.relaunch.take() {
                    self.spawn_built(argv)
                } else {
                    cosmic::task::none()
                }
            }
            Message::PollStats => self.poll_stats(),
            Message::Sample { probe, remote } => {
                self.poll_inflight = false;
                if let Some(health) = remote {
                    self.remote_line = health.message;
                } else {
                    self.remote_line.clear();
                }
                self.apply_probe(probe)
            }
            Message::PermissionChosen(key, option_id) => {
                if let Some(tx) = &self.cmd_tx {
                    let _ = tx.send(PromptCmd::Permission {
                        request_key: key,
                        option_id,
                    });
                }
                self.permission = None;
                if self.turn_active {
                    self.harness_status = "Running".into();
                }
                cosmic::task::none()
            }
            Message::NewThread => {
                self.open_folder_pick();
                cosmic::task::none()
            }
            Message::ToggleOverview => {
                self.show_overview = !self.show_overview;
                self.folder_pick = None;
                cosmic::task::none()
            }
            Message::RestartHarness => self.restart_harness(),
            Message::FolderText(text) => {
                if let Some(pick) = &mut self.folder_pick {
                    pick.text = text;
                    pick.error.clear();
                }
                cosmic::task::none()
            }
            Message::PickRecent(path) => {
                if let Some(pick) = &mut self.folder_pick {
                    pick.text = path;
                    pick.error.clear();
                }
                self.confirm_folder()
            }
            Message::ConfirmFolder => self.confirm_folder(),
            Message::CancelFolder => {
                self.folder_pick = None;
                cosmic::task::none()
            }
            Message::ChooseFolder => self.choose_folder(),
            Message::FolderDialog(path) => {
                if let Some(path) = path {
                    if let Some(pick) = &mut self.folder_pick {
                        pick.text = path;
                        pick.error.clear();
                    }
                    self.confirm_folder()
                } else {
                    if let Some(pick) = &mut self.folder_pick {
                        pick.error =
                            "The folder dialog is not available. Pick a recent folder.".into();
                    }
                    cosmic::task::none()
                }
            }
            Message::FolderChecked { path, result } => match result {
                Ok(()) => {
                    self.create_thread(&path);
                    cosmic::task::none()
                }
                Err(err) => {
                    if let Some(pick) = &mut self.folder_pick {
                        pick.error = err;
                    }
                    cosmic::task::none()
                }
            },
            Message::OpenThread(id) => {
                self.open_thread(id);
                cosmic::task::none()
            }
            Message::ThreadMenu(id) => {
                self.delete_confirm = None;
                self.rename_for = None;
                self.thread_menu = if self.thread_menu == Some(id) {
                    None
                } else {
                    Some(id)
                };
                cosmic::task::none()
            }
            Message::ArchiveThread(id) => {
                self.archive_thread(id);
                cosmic::task::none()
            }
            Message::UnarchiveThread(id) => {
                self.unarchive_thread(id);
                cosmic::task::none()
            }
            Message::AskDelete(id) => {
                self.delete_confirm = Some(id);
                self.rename_for = None;
                cosmic::task::none()
            }
            Message::CancelDelete => {
                self.delete_confirm = None;
                cosmic::task::none()
            }
            Message::ConfirmDelete => {
                if let Some(id) = self.delete_confirm.take() {
                    self.delete_thread(id);
                }
                cosmic::task::none()
            }
            Message::StartRename(id) => {
                self.rename_text = self
                    .threads
                    .iter()
                    .find(|thread| thread.id == id)
                    .map(|thread| thread.title.clone())
                    .unwrap_or_default();
                self.rename_for = Some(id);
                self.delete_confirm = None;
                cosmic::task::none()
            }
            Message::RenameText(text) => {
                self.rename_text = text;
                cosmic::task::none()
            }
            Message::CommitRename => {
                self.commit_rename();
                cosmic::task::none()
            }
            Message::ToggleArchived => {
                self.show_archived = !self.show_archived;
                self.thread_menu = None;
                self.delete_confirm = None;
                self.rename_for = None;
                cosmic::task::none()
            }
            Message::NativeListed { id, models } => {
                if !models.is_empty()
                    && self
                        .native_models
                        .get(&id)
                        .is_none_or(|list| list.is_empty())
                {
                    self.native_models.insert(id, models);
                    self.rebuild_choices();
                }
                cosmic::task::none()
            }
            Message::ShowPane(index) => {
                self.pane = match index {
                    0 => Pane::Threads,
                    2 => Pane::Picker,
                    _ => Pane::Center,
                };
                cosmic::task::none()
            }
            Message::ToggleLeft => {
                self.left_open = !self.left_open;
                cosmic::task::none()
            }
            Message::ToggleRight => {
                self.right_open = !self.right_open;
                cosmic::task::none()
            }
            Message::ToggleSettings => {
                self.settings_open = !self.settings_open;
                cosmic::task::none()
            }
            Message::Reasoning(index) => {
                self.reasoning_choice = index;
                cosmic::task::none()
            }
            Message::ShowReasoning(value) => {
                self.show_reasoning = value;
                cosmic::task::none()
            }
            Message::Temperature(text) => {
                self.temperature_text = text;
                cosmic::task::none()
            }
            Message::TopP(text) => {
                self.top_p_text = text;
                cosmic::task::none()
            }
            Message::TopK(text) => {
                self.top_k_text = text;
                cosmic::task::none()
            }
            Message::MinP(text) => {
                self.min_p_text = text;
                cosmic::task::none()
            }
            Message::MaxTokens(text) => {
                self.max_tokens_text = text;
                cosmic::task::none()
            }
            Message::SystemPrompt(text) => {
                self.system_text = text;
                cosmic::task::none()
            }
            Message::Ctx(index) => {
                self.ctx_choice = index;
                if index < launch::CTX_PRESETS.len() {
                    let ctx = launch::CTX_PRESETS[index].0;
                    self.ctx_custom = ctx.to_string();
                    self.edit_launch(|launch| launch.ctx = ctx);
                }
                cosmic::task::none()
            }
            Message::CtxCustom(text) => {
                self.ctx_custom = text;
                if let Ok(value) = self.ctx_custom.trim().parse::<u32>() {
                    if value > 0 {
                        self.edit_launch(|launch| launch.ctx = value);
                    }
                }
                cosmic::task::none()
            }
            Message::CacheK(index) => {
                self.cache_k_choice = index;
                let value = cache_name(index).to_string();
                self.edit_launch(|launch| launch.cache_k = value);
                cosmic::task::none()
            }
            Message::CacheV(index) => {
                self.cache_v_choice = index;
                let value = cache_name(index).to_string();
                self.edit_launch(|launch| launch.cache_v = value);
                cosmic::task::none()
            }
            Message::Flash(value) => {
                self.edit_launch(|launch| launch.flash_attn = value);
                cosmic::task::none()
            }
            Message::GpuLayers(text) => {
                self.gpu_text = text;
                if let Ok(value) = self.gpu_text.trim().parse::<u32>() {
                    self.edit_launch(|launch| launch.gpu_layers = value);
                }
                cosmic::task::none()
            }
            Message::Ot(text) => {
                self.ot_text = text;
                let ot = launch::parse_ot_list(&self.ot_text);
                self.edit_launch(|launch| launch.ot = ot);
                cosmic::task::none()
            }
            Message::LaunchThreads(text) => {
                self.threads_text = text;
                if let Ok(value) = self.threads_text.trim().parse::<u32>() {
                    self.edit_launch(|launch| launch.threads = value);
                }
                cosmic::task::none()
            }
            Message::Parallel(text) => {
                self.parallel_text = text;
                if let Ok(value) = self.parallel_text.trim().parse::<u32>() {
                    self.edit_launch(|launch| launch.parallel = value);
                }
                cosmic::task::none()
            }
            Message::Speculative(value) => {
                self.edit_launch(|launch| launch.speculative = value);
                cosmic::task::none()
            }
            Message::Vision(index) => {
                let value = match index {
                    1 => "cpu",
                    2 => "gpu",
                    _ => "off",
                };
                let value = value.to_string();
                self.edit_launch(|launch| launch.vision = value);
                cosmic::task::none()
            }
            Message::Port(text) => {
                self.port_text = text;
                if let Ok(value) = self.port_text.trim().parse::<u16>() {
                    self.edit_launch(|launch| launch.port = value);
                }
                cosmic::task::none()
            }
            Message::Preset(index) => {
                self.preset_index = index;
                cosmic::task::none()
            }
            Message::LoadPreset => {
                self.load_preset();
                cosmic::task::none()
            }
            Message::PresetName(text) => {
                self.preset_name = text;
                cosmic::task::none()
            }
            Message::SavePreset => {
                self.save_preset();
                cosmic::task::none()
            }
            Message::ApplyRestart => self.apply_restart(),
            Message::ModelLists(lists) => self.apply_model_lists(lists),
            Message::RemoteDone { started, result } => {
                match result {
                    Ok(()) if started => {
                        self.server_status = "starting".into();
                        self.remote_line = "starting".into();
                    }
                    Ok(()) => {
                        self.server_status = "stopped".into();
                        self.remote_line = "stopped".into();
                    }
                    Err(err) => {
                        let err = remote_failure(&err);
                        self.remote_line = err.clone();
                        self.set_banner(err);
                    }
                }
                cosmic::task::none()
            }
            Message::BootControl => self.boot_control(),
            Message::Control(job) => self.on_control(job),
            Message::ControlChecked {
                job,
                result,
                probes,
            } => self.on_control_checked(job, result, probes),
            Message::ControlNative { job, probes } => self.finish_control(job, probes),
            Message::ControlClosed => {
                self.control_rx = None;
                cosmic::task::none()
            }
            Message::QuitNow => cosmic::iced::exit(),
            Message::Agent { id, gen, event } => {
                let focused = id == self.thread_id;
                let mut restart = false;
                let mut handled = false;
                if focused && gen == self.gen {
                    handled = true;
                    restart = event.is_some();
                    match event {
                        Some(event) => {
                            if self.handle_event(event) {
                                restart = false;
                            }
                        }
                        None => {
                            self.note_dead(None);
                            restart = false;
                        }
                    }
                } else if !focused {
                    let matches = self.parked.get(&id).is_some_and(|parked| parked.gen == gen);
                    if matches {
                        handled = true;
                        restart = event.is_some();
                        let stop = match event {
                            Some(event) => self.apply_parked(id, event),
                            None => {
                                self.apply_parked(id, AgentEvent::Exited { code: None });
                                true
                            }
                        };
                        if stop {
                            restart = false;
                        }
                    }
                }
                let stop = if self.stop_server_queued {
                    self.stop_server_queued = false;
                    self.spawn_stop()
                } else {
                    cosmic::task::none()
                };
                let next = if restart {
                    self.pump_id(id)
                } else {
                    cosmic::task::none()
                };
                let follow = if handled && focused {
                    self.drain_focus_queue()
                } else if handled {
                    self.drain_parked_queue(id);
                    cosmic::task::none()
                } else {
                    cosmic::task::none()
                };
                cosmic::task::batch(vec![stop, next, follow])
            }
        }
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let (width, _) = self.logical_size();
        let space = cosmic::theme::spacing().space_xs;
        if wide_columns(width) {
            let mut row = widget::Row::new()
                .spacing(space)
                .padding(space)
                .width(Length::Fill)
                .height(Length::Fill);
            if self.left_open {
                row = row.push(
                    widget::container(self.thread_pane())
                        .width(Length::Fixed(220.0))
                        .height(Length::Fill),
                );
            }
            row = row.push(
                widget::container(self.center_pane())
                    .width(Length::Fill)
                    .height(Length::Fill),
            );
            if self.right_open {
                row = row.push(
                    widget::container(self.picker_pane())
                        .width(Length::Fixed(300.0))
                        .height(Length::Fill),
                );
            } else {
                row = row.push(
                    widget::container(self.agent_rail())
                        .width(Length::Fixed(48.0))
                        .height(Length::Fill),
                );
            }
            row.into()
        } else {
            let body: Element<_> = match self.pane {
                Pane::Threads => self.thread_pane(),
                Pane::Center => self.center_pane(),
                Pane::Picker => self.picker_pane(),
            };
            widget::Column::new()
                .spacing(space)
                .padding(space)
                .width(Length::Fill)
                .height(Length::Fill)
                .push(self.pane_switcher())
                .push(body)
                .into()
        }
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
            error: String::new(),
            stderr: String::new(),
            stderr_open: false,
            usage: String::new(),
            notice: String::new(),
            origin: String::new(),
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
        self.external_up = true;
        self.tokens_per_sec = Some(48.2);
        self.vram = Some((7900, 8192));
        self.banner = "could not connect to http://127.0.0.1:8080/v1/models".into();
        if self.models_by_endpoint.len() >= 1 {
            self.models_by_endpoint[0] = vec!["inkling".into()];
        }
        if self.models_by_endpoint.len() >= 2 {
            self.models_by_endpoint[1] = vec!["llama3.2".into()];
        }
        if self.models_by_endpoint.len() >= 3 {
            self.models_by_endpoint[2] = vec!["qwen".into()];
        }
        let older = Thread {
            id: 1,
            title: "List the open items in the weekly status draft".into(),
            harness: "Hermes".into(),
            model: "qwen".into(),
            reported_model: "qwen".into(),
            endpoint: String::new(),
            updated: 1,
            exchanges: vec![Exchange {
                harness: "Hermes".into(),
                user: "List the open items.".into(),
                assistant: "Item two is open.".into(),
                error: String::new(),
                stderr: String::new(),
                stderr_open: false,
                usage: String::new(),
                notice: String::new(),
                origin: String::new(),
            }],
            reasoning: String::new(),
            tools: Vec::new(),
            machine: "gpu".into(),
            folder: "/home/user/notes/projects/weekly-status/open-items".into(),
            archived: false,
            renamed: true,
            origin: "user".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        };
        let current = Thread {
            id: 2,
            title: "Read notes.md and draft a short status update for the quarterly review".into(),
            harness: "Grok Build".into(),
            model: "inkling".into(),
            reported_model: "inkling".into(),
            endpoint: String::new(),
            updated: 2,
            exchanges: self.exchanges.clone(),
            reasoning: self.reasoning.clone(),
            tools: self.tools.clone(),
            machine: String::new(),
            folder: "/home/user/work/projects/notes/weekly-status/drafts".into(),
            archived: false,
            renamed: true,
            origin: "user".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        };
        let archived = Thread {
            id: 3,
            title: "Draft the release note.".into(),
            harness: "OpenCode".into(),
            model: "opencode/deepseek-v4.1-flash-free".into(),
            reported_model: "opencode/deepseek-v4.1-flash-free".into(),
            endpoint: String::new(),
            updated: 0,
            exchanges: vec![Exchange {
                harness: "OpenCode".into(),
                user: "Draft the release note.".into(),
                assistant: "The note is a short list of changes.".into(),
                error: String::new(),
                stderr: String::new(),
                stderr_open: false,
                usage: String::new(),
                notice: String::new(),
                origin: String::new(),
            }],
            reasoning: String::new(),
            tools: Vec::new(),
            machine: String::new(),
            folder: "/home/user/work".into(),
            archived: true,
            renamed: true,
            origin: "user".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        };
        self.native_models.insert(
            "opencode".into(),
            vec![
                (
                    "opencode/deepseek-v4.1-flash-free".into(),
                    "opencode/deepseek-v4.1-flash-free".into(),
                ),
                ("opencode/big-pickle".into(), "opencode/big-pickle".into()),
            ],
        );
        let remote = Thread {
            id: 4,
            title: "Check the remote disk on the GPU box and report free space".into(),
            harness: "Cursor".into(),
            model: "composer".into(),
            reported_model: "composer".into(),
            endpoint: String::new(),
            updated: 3,
            exchanges: vec![Exchange {
                harness: "Cursor".into(),
                user: "Check the remote disk".into(),
                assistant: String::new(),
                error: "The harness exited before answering.".into(),
                stderr: "harness failed: connection reset".into(),
                stderr_open: true,
                usage: "80 in, 12 out".into(),
                notice: String::new(),
                origin: "remote".into(),
            }],
            reasoning: String::new(),
            tools: Vec::new(),
            machine: "gpu".into(),
            folder: "/home/user/work/remote/disk/reports/free-space".into(),
            archived: false,
            renamed: true,
            origin: "remote".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        };
        self.threads = vec![older, current, remote, archived];
        self.thread_id = 2;
        self.next_thread = 5;
        self.clock = 3;
        self.show_overview = true;
        self.last_folder = "/home/user/work/projects/notes/weekly-status/drafts".into();
        self.recent_folders = vec![
            "/home/user/work/projects/notes/weekly-status/drafts".into(),
            "/home/user/notes/projects/weekly-status/open-items".into(),
        ];
        self.turn_active = true;
        self.harness_status = "Running".into();
        self.live_reply =
            "Reading notes.md\nDrafting the status update\nItem two is still open".into();
        self.usage_line = "120 in, 40 out".into();
        self.started = Some(Instant::now() - std::time::Duration::from_secs(125));
        let mut waiting = blank_parked();
        waiting.turn_active = true;
        waiting.harness_status = "Waiting for permission".into();
        waiting.permission = Some(PermissionUi {
            key: 1,
            title: "Edit notes.md".into(),
            options: vec![PermissionOption {
                id: "allow".into(),
                label: "Allow".into(),
                kind: "allow_once".into(),
            }],
        });
        waiting.attention = true;
        waiting.live_reply = "Listing open items\nWaiting to edit notes.md".into();
        waiting.tail = "Listing open items\nWaiting to edit notes.md".into();
        waiting.usage_line = "40 in, 8 out".into();
        waiting.session_machine = "gpu".into();
        waiting.started = Some(Instant::now() - std::time::Duration::from_secs(45));
        self.parked.insert(1, waiting);
        let mut exited = blank_parked();
        exited.harness_status = "Error (code 1)".into();
        exited.exit_code = Some(1);
        exited.exit_status = Some(crate::session::RunStatus::Error);
        exited.run_failed = true;
        exited.attention = true;
        exited.stderr_tail = "harness failed: connection reset".into();
        exited.tail = "harness failed: connection reset".into();
        exited.usage_line = "80 in, 12 out".into();
        exited.session_machine = "gpu".into();
        exited.started = Some(Instant::now() - std::time::Duration::from_secs(200));
        self.parked.insert(4, exited);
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

    fn selected_machine(&self) -> Option<&config::MachineConfig> {
        self.machine_index
            .checked_sub(1)
            .and_then(|index| self.config.machines.get(index))
    }

    fn machine_id(&self) -> String {
        self.selected_machine()
            .map(|machine| machine.id.clone())
            .unwrap_or_default()
    }

    fn set_machine(&mut self, id: &str) {
        if id.is_empty() || id == "local" {
            self.machine_index = 0;
            return;
        }
        self.machine_index = self
            .config
            .machines
            .iter()
            .position(|item| item.id == id)
            .map(|index| index + 1)
            .unwrap_or(0);
    }

    fn machine_labels(&self) -> Vec<String> {
        let mut labels = vec!["Local".into()];
        for machine in &self.config.machines {
            labels.push(machine.label.clone());
        }
        labels
    }

    fn endpoint_offered(&self, index: usize) -> bool {
        let Some(endpoint) = self.config.endpoints.get(index) else {
            return false;
        };
        match self.selected_machine() {
            None => endpoint.machine.is_empty(),
            Some(machine) => endpoint.machine == machine.id || endpoint.is_remote(),
        }
    }

    fn run_caption(&self) -> String {
        if !self.run_error.is_empty() {
            return self.run_error.clone();
        }
        let Some(machine) = self.selected_machine() else {
            return "On this machine".into();
        };
        if self
            .active_harness()
            .is_some_and(|harness| harness.kind == "plain")
        {
            return format!(
                "Plain chat calls the endpoint from here. ACP runs on {}.",
                machine.ssh
            );
        }
        match self.harness_status.as_str() {
            "Connecting" | "Starting" => format!("Connecting to {}", machine.ssh),
            "Ready" => format!("Connected to {}", machine.ssh),
            _ if self.turn_active => format!("Connected to {}", machine.ssh),
            _ => format!("SSH to {}", machine.ssh),
        }
    }

    fn selected_model(&self) -> String {
        if let Some(Some(id)) = self.choice_native.get(self.model_index) {
            return id.clone();
        }
        let endpoint = *self
            .choice_endpoint
            .get(self.model_index)
            .unwrap_or(&self.endpoint_index);
        let model = *self.choice_model.get(self.model_index).unwrap_or(&0);
        self.models_by_endpoint
            .get(endpoint)
            .and_then(|models| models.get(model))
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

    fn refresh_models(&mut self) -> Task<Message> {
        let endpoints = self.config.endpoints.clone();
        if endpoints.is_empty() {
            return cosmic::task::none();
        }
        self.models_inflight = true;
        cosmic::task::future(async move {
            let mut lists = Vec::new();
            for (index, endpoint) in endpoints.into_iter().enumerate() {
                if endpoint.asks_for_key()
                    && crate::config::bearer(&endpoint).ok().flatten().is_none()
                {
                    let model = endpoint
                        .default_model
                        .clone()
                        .unwrap_or_else(|| "model".into());
                    lists.push((index, Ok(vec![model])));
                    continue;
                }
                if !endpoint.machine.is_empty() {
                    let model = endpoint
                        .default_model
                        .clone()
                        .unwrap_or_else(|| "local".into());
                    lists.push((index, Ok(vec![model])));
                    continue;
                }
                let result = crate::openai::list_models(&endpoint).await;
                lists.push((index, result));
            }
            Message::ModelLists(lists)
        })
    }

    fn set_models_for(&mut self, index: usize, models: Vec<String>) {
        if index >= self.models_by_endpoint.len() {
            return;
        }
        let models = if models.is_empty() {
            let fallback = self
                .config
                .endpoints
                .get(index)
                .and_then(|endpoint| endpoint.default_model.clone())
                .unwrap_or_else(|| "local".into());
            vec![fallback]
        } else {
            models
        };
        self.models_by_endpoint[index] = models;
        self.rebuild_choices();
    }

    fn send(&mut self) -> Task<Message> {
        let text = self.input.trim().to_string();
        if text.is_empty() || self.turn_active {
            return cosmic::task::none();
        }
        if let Some(harness) = self.active_harness() {
            if !self.demo && harness.kind == "plain" && self.selected_endpoint().is_none() {
                self.set_banner("Add an endpoint to the config file before using plain chat.");
                return cosmic::task::none();
            }
            if !self.demo && harness.kind == "acp" {
                let command = match self.selected_machine() {
                    Some(machine) => machine.command_for(&harness.id, &harness.command),
                    None => harness.command.clone(),
                };
                if command.is_empty() {
                    self.run_error = "command missing".into();
                    self.set_banner("command missing");
                    return cosmic::task::none();
                }
            }
            if !self.demo
                && harness.kind == "plain"
                && self.selected_machine().is_some()
                && self
                    .selected_endpoint()
                    .is_some_and(|endpoint| !endpoint.machine.is_empty())
            {
                self.set_banner(
                    "Plain chat runs on this machine. Pick a tailnet endpoint, or an ACP harness, to use the other machine.",
                );
                return cosmic::task::none();
            }
        } else if !self.demo {
            self.set_banner("Add a harness to the config file.");
            return cosmic::task::none();
        }
        self.input.clear();
        self.usage_line.clear();
        self.clear_banner();
        self.permission = None;
        self.turn_active = true;
        self.run_failed = false;
        self.stderr_tail.clear();
        self.live_reply.clear();
        self.reasoning.clear();
        self.pending_user = Some(text.clone());
        if self.pending_origin.is_empty() {
            self.pending_origin = "user".into();
        }
        let origin = if self.pending_origin == "remote" {
            "remote"
        } else {
            "user"
        };
        self.push_log(
            self.thread_id,
            serde_json::json!({
                "kind": "message",
                "role": "user",
                "origin": origin,
                "text": text,
            }),
        );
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
        if !self.demo {
            match self.local_gate() {
                LocalGate::NotRunning => {
                    self.fail_turn(LOCAL_SERVER_DOWN);
                    self.set_banner(LOCAL_SERVER_DOWN);
                    return cosmic::task::none();
                }
                LocalGate::WaitForHealth => {
                    self.hold_for_server = true;
                    self.pending_prompt = Some(text);
                    self.harness_status = "Starting local server".into();
                    let _ = self.start_server();
                    return self.wait_for_local_server();
                }
                LocalGate::Send => {}
            }
        }
        if self.cmd_tx.is_none() {
            self.pending_prompt = Some(text);
            self.start_harness()
        } else {
            self.dispatch_user(text);
            cosmic::task::none()
        }
    }

    fn local_gate(&self) -> LocalGate {
        let Some(endpoint) = self.selected_endpoint() else {
            return LocalGate::Send;
        };
        let selected_is_local = endpoint.id == self.config.server.endpoint;
        let healthy = self.external_up || (self.server_owned && self.server_status == "running");
        let launchable = self.can_start()
            && !self
                .config
                .server
                .command
                .iter()
                .any(|part| part.contains("/path/to/"));
        server::local_send_gate(
            selected_is_local,
            healthy,
            self.server_owned && !healthy,
            launchable,
        )
    }

    fn wait_for_local_server(&self) -> Task<Message> {
        let Some(endpoint) = self.server_endpoint().cloned() else {
            return cosmic::task::future(async {
                Message::HealthWait(Err(LOCAL_SERVER_DOWN.into()))
            });
        };
        cosmic::task::future(async move {
            match server::wait_for_health(&endpoint.base_url, std::time::Duration::from_secs(20))
                .await
            {
                Ok(()) => Message::HealthWait(Ok(())),
                Err(err) => Message::HealthWait(Err(err)),
            }
        })
    }

    fn dispatch_user(&mut self, text: String) {
        let Some(tx) = &self.cmd_tx else {
            self.set_banner("The harness is not running.");
            self.turn_active = false;
            return;
        };
        let endpoint = self
            .selected_endpoint()
            .unwrap_or_else(EndpointConfig::fallback);
        let model = self.selected_model();
        let request = self.current_request();
        if tx
            .send(PromptCmd::User {
                text,
                model,
                endpoint,
                request,
            })
            .is_err()
        {
            self.set_banner("The harness stopped before the message was sent.");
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
                    self.set_banner("Add a harness to the config file.");
                    self.turn_active = false;
                    return cosmic::task::none();
                }
            }
        };
        let folder = self
            .threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .map(|thread| thread.folder.clone())
            .unwrap_or_default();
        if !crate::session::folder_path_ok(&folder) {
            self.set_banner("Choose a folder for this thread.");
            self.turn_active = false;
            return cosmic::task::none();
        }
        let launch = self.launch_for_active();
        self.arm_harness(kind, launch, self.machine_id())
    }

    fn start_owned(&mut self) -> Result<Task<Message>, String> {
        let (kind, launch) = self.launch_for_thread(self.thread_id)?;
        let machine = self
            .threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .map(|thread| thread.machine.clone())
            .unwrap_or_default();
        Ok(self.arm_harness(kind, launch, machine))
    }

    fn arm_harness(
        &mut self,
        kind: String,
        launch: SessionLaunch,
        machine: String,
    ) -> Task<Message> {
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
        self.run_error.clear();
        self.run_failed = false;
        self.exit_code = None;
        self.exit_status = None;
        self.stopped_by_user = false;
        self.empty_reply = false;
        self.started = Some(Instant::now());
        self.last_active = Instant::now();
        self.session_machine = machine;
        self.harness_status = if self.session_machine.is_empty() {
            "Starting".into()
        } else {
            "Connecting".into()
        };
        let id = self.thread_id;
        self.pump_id(id)
    }

    /// A remote prompt on the focused thread uses that thread's model and endpoint.
    fn send_owned(&mut self, text: String) -> Task<Message> {
        self.usage_line.clear();
        self.clear_banner();
        self.permission = None;
        self.turn_active = true;
        self.run_failed = false;
        self.stderr_tail.clear();
        self.live_reply.clear();
        self.reasoning.clear();
        self.pending_user = Some(text.clone());
        self.pending_origin = "remote".into();
        self.push_log(
            self.thread_id,
            serde_json::json!({
                "kind": "message",
                "role": "user",
                "origin": "remote",
                "text": text,
            }),
        );
        self.pending_harness = self
            .threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .map(|thread| thread.harness.clone())
            .filter(|harness| !harness.is_empty())
            .unwrap_or_else(|| "Lumen".into());
        self.append_history(&serde_json::json!({
            "ts": history::utc_iso(),
            "role": "user",
            "harness": self.pending_harness,
            "text": text,
        }));
        if self.cmd_tx.is_none() {
            self.pending_prompt = Some(text);
            match self.start_owned() {
                Ok(task) => task,
                Err(error) => {
                    self.fail_turn(&error);
                    self.set_banner(&error);
                    cosmic::task::none()
                }
            }
        } else {
            self.dispatch_owned(text);
            cosmic::task::none()
        }
    }

    fn dispatch_owned(&mut self, text: String) {
        let Some(tx) = &self.cmd_tx else {
            self.set_banner("The harness is not running.");
            self.turn_active = false;
            return;
        };
        let (model, endpoint) = self.thread_prompt_endpoint(self.thread_id);
        if tx
            .send(PromptCmd::User {
                text,
                model,
                endpoint,
                request: RequestParams::default(),
            })
            .is_err()
        {
            self.set_banner("The harness stopped before the message was sent.");
            self.turn_active = false;
        }
    }

    fn thread_prompt_endpoint(&self, id: u64) -> (String, EndpointConfig) {
        let (model, endpoint_id) = self
            .threads
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| (thread.model.clone(), thread.endpoint.clone()))
            .unwrap_or_default();
        if endpoint_id.is_empty() {
            return (model, EndpointConfig::fallback());
        }
        let endpoint = self
            .config
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == endpoint_id)
            .cloned()
            .unwrap_or_else(EndpointConfig::fallback);
        (model, endpoint)
    }

    fn launch_for_active(&self) -> SessionLaunch {
        let harness = self.active_harness();
        let endpoint = self.selected_endpoint();
        let mut command = harness
            .map(|harness| harness.command.clone())
            .unwrap_or_default();
        let folder = self
            .threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .map(|thread| thread.folder.clone())
            .unwrap_or_default();
        let work_dir = std::path::PathBuf::from(&folder);
        let mut env = harness
            .map(|harness| harness.env.clone())
            .unwrap_or_default();
        let mut remote_host = String::new();
        let mut remote_stop = Vec::new();
        if let Some(machine) = self.selected_machine() {
            if let Some(harness) = harness {
                command = machine.command_for(&harness.id, &command);
            }
            for (key, value) in &machine.env {
                env.insert(key.clone(), value.clone());
            }
            remote_host = machine.ssh.clone();
            if let Ok(stop) = launch::ssh_stop(&machine.ssh, &command) {
                remote_stop = stop;
            }
        }
        SessionLaunch {
            command,
            work_dir,
            always_approve: harness
                .map(|harness| harness.always_approve)
                .unwrap_or(true),
            system_prompt: harness.and_then(|harness| harness.system_prompt.clone()),
            env,
            model: self.selected_model(),
            endpoint_id: endpoint
                .as_ref()
                .map(|endpoint| endpoint.id.clone())
                .unwrap_or_default(),
            base_url: endpoint
                .as_ref()
                .map(|endpoint| endpoint.base_url.clone())
                .unwrap_or_default(),
            model_arg: harness.and_then(|harness| harness.model_arg.clone()),
            remote_host,
            remote_stop,
        }
    }

    fn stop_harness(&mut self) {
        self.stopped_by_user = true;
        self.exit_status = None;
        self.exit_code = None;
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(PromptCmd::Cancel);
            let _ = tx.send(PromptCmd::Shutdown);
        }
        self.gen = self.gen.wrapping_add(1);
        self.cmd_tx = None;
        self.events = None;
        self.starter = None;
        self.turn_active = false;
        self.pending_prompt = None;
        self.permission = None;
        if self.harness_status != "Sample session" {
            self.harness_status = "Idle".into();
        }
    }

    fn pump_id(&self, id: u64) -> Task<Message> {
        let (gen, events, starter) = if id == self.thread_id {
            (self.gen, self.events.clone(), self.starter.clone())
        } else if let Some(parked) = self.parked.get(&id) {
            (parked.gen, parked.events.clone(), parked.starter.clone())
        } else {
            return cosmic::task::none();
        };
        cosmic::task::future(async move {
            if let Some(starter) = starter {
                if let Some(start) = starter.lock().await.take() {
                    if let Err(err) = start.launch() {
                        return Message::Agent {
                            id,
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
            Message::Agent { id, gen, event }
        })
    }

    fn note_dead(&mut self, code: Option<i32>) {
        self.cmd_tx = None;
        self.events = None;
        self.starter = None;
        let saw_error = self.run_failed || self.pending_user.is_some();
        if self.pending_user.is_some() && !self.run_failed {
            self.fail_turn("The harness exited before answering.");
        }
        self.turn_active = false;
        let status = crate::session::status_after_exit(
            code,
            self.stopped_by_user,
            saw_error || self.run_failed,
        );
        if self.stopped_by_user {
            self.exit_status = None;
            self.exit_code = None;
            self.stopped_by_user = false;
            if self.harness_status != "Sample session" {
                self.harness_status = "Idle".into();
            }
        } else {
            self.exit_status = Some(status);
            self.exit_code = code;
            self.harness_status = crate::session::exit_label(status, code);
            self.run_failed = status == crate::session::RunStatus::Error;
        }
    }

    fn park_focus(&mut self) {
        let id = self.thread_id;
        if id == 0 {
            return;
        }
        let parked = Parked {
            cmd_tx: self.cmd_tx.take(),
            events: self.events.take(),
            starter: self.starter.take(),
            gen: self.gen,
            turn_active: self.turn_active,
            harness_status: self.harness_status.clone(),
            run_error: self.run_error.clone(),
            run_failed: self.run_failed,
            pending_user: self.pending_user.take(),
            pending_harness: std::mem::take(&mut self.pending_harness),
            pending_origin: std::mem::take(&mut self.pending_origin),
            pending_prompt: self.pending_prompt.take(),
            stderr_tail: self.stderr_tail.clone(),
            live_reply: std::mem::take(&mut self.live_reply),
            permission: self.permission.take(),
            usage_line: self.usage_line.clone(),
            session_machine: self.session_machine.clone(),
            exit_code: self.exit_code.take(),
            exit_status: self.exit_status.take(),
            stopped_by_user: self.stopped_by_user,
            started: self.started.take(),
            last_active: self.last_active,
            attention: false,
            empty_reply: self.empty_reply,
            tail: String::new(),
        };
        self.turn_active = false;
        self.run_failed = false;
        self.stopped_by_user = false;
        self.empty_reply = false;
        self.usage_line.clear();
        self.stderr_tail.clear();
        self.session_machine.clear();
        self.run_error.clear();
        self.harness_status = "Idle".into();
        self.parked.insert(id, parked);
    }

    fn unpark(&mut self, id: u64) {
        let Some(parked) = self.parked.remove(&id) else {
            self.cmd_tx = None;
            self.events = None;
            self.starter = None;
            self.turn_active = false;
            self.pending_user = None;
            self.pending_origin.clear();
            self.pending_prompt = None;
            self.permission = None;
            self.live_reply.clear();
            self.exit_code = None;
            self.exit_status = None;
            self.stopped_by_user = false;
            self.started = None;
            self.empty_reply = false;
            self.run_error.clear();
            self.run_failed = false;
            if self.harness_status != "Sample session" {
                self.harness_status = "Idle".into();
            }
            return;
        };
        self.cmd_tx = parked.cmd_tx;
        self.events = parked.events;
        self.starter = parked.starter;
        self.gen = parked.gen;
        self.turn_active = parked.turn_active;
        self.harness_status = parked.harness_status;
        self.run_error = parked.run_error;
        self.run_failed = parked.run_failed;
        self.pending_user = parked.pending_user;
        self.pending_harness = parked.pending_harness;
        self.pending_origin = parked.pending_origin;
        self.pending_prompt = parked.pending_prompt;
        self.stderr_tail = parked.stderr_tail;
        self.live_reply = parked.live_reply;
        self.permission = parked.permission;
        self.usage_line = parked.usage_line;
        self.session_machine = parked.session_machine;
        self.exit_code = parked.exit_code;
        self.exit_status = parked.exit_status;
        self.stopped_by_user = parked.stopped_by_user;
        self.started = parked.started;
        self.last_active = parked.last_active;
        self.empty_reply = parked.empty_reply;
    }

    /// Returns true when that session's pump should stop.
    fn apply_parked(&mut self, id: u64, event: AgentEvent) -> bool {
        if !self.parked.contains_key(&id) {
            return true;
        }
        self.note_agent(id, &event);
        let Some(parked) = self.parked.get_mut(&id) else {
            return true;
        };
        parked.last_active = Instant::now();
        let mut report: Option<String> = None;
        let mut finished: Option<Exchange> = None;
        let stop = match event {
            AgentEvent::Ready => {
                parked.harness_status = "Ready".into();
                if let Some(text) = parked.pending_prompt.take() {
                    if let Some(tx) = &parked.cmd_tx {
                        let _ = tx.send(PromptCmd::User {
                            text,
                            model: String::new(),
                            endpoint: EndpointConfig::fallback(),
                            request: crate::launch::RequestParams::default(),
                        });
                    }
                }
                false
            }
            AgentEvent::MessageDelta(text) => {
                parked.live_reply.push_str(&text);
                parked.tail = crate::session::last_lines(&parked.live_reply, 3);
                parked.turn_active = true;
                false
            }
            AgentEvent::ReasoningDelta(_) => false,
            AgentEvent::ToolUpsert { name, status, .. } => {
                let line = format!(
                    "{} {}",
                    name.unwrap_or_else(|| "tool".into()),
                    status.unwrap_or_default()
                );
                parked.tail = crate::session::last_lines(&line, 3);
                false
            }
            AgentEvent::Permission {
                request_key,
                title,
                options,
            } => {
                parked.permission = Some(PermissionUi {
                    key: request_key,
                    title,
                    options,
                });
                parked.attention = true;
                parked.harness_status = "Waiting for permission".into();
                false
            }
            AgentEvent::TurnFinished { .. } => {
                parked.turn_active = false;
                parked.attention = true;
                parked.harness_status = "Idle".into();
                let assistant = std::mem::take(&mut parked.live_reply);
                parked.empty_reply = crate::session::empty_reply(&assistant, &[]);
                parked.tail = crate::session::last_lines(&assistant, 3);
                if let Some(user) = parked.pending_user.take() {
                    let notice = if parked.empty_reply {
                        "empty reply".to_string()
                    } else {
                        String::new()
                    };
                    finished = Some(Exchange {
                        harness: parked.pending_harness.clone(),
                        user,
                        assistant,
                        error: String::new(),
                        stderr: String::new(),
                        stderr_open: false,
                        usage: parked.usage_line.clone(),
                        notice,
                        origin: if parked.pending_origin == "remote" {
                            "remote".into()
                        } else {
                            "user".into()
                        },
                    });
                }
                false
            }
            AgentEvent::Error(text) => {
                parked.run_failed = true;
                parked.run_error = text;
                parked.harness_status = "Error".into();
                parked.exit_status = Some(crate::session::RunStatus::Error);
                false
            }
            AgentEvent::Stderr(text) => {
                parked.stderr_tail = text;
                false
            }
            AgentEvent::Usage {
                input_tokens,
                output_tokens,
            } => {
                parked.usage_line = format!("{input_tokens} in, {output_tokens} out");
                false
            }
            AgentEvent::SessionModel { reported, .. } => {
                if !reported.is_empty() {
                    report = Some(reported);
                }
                false
            }
            AgentEvent::NativeModels { .. } | AgentEvent::Status(_) => false,
            AgentEvent::Exited { code } => {
                let saw = parked.run_failed;
                let requested = parked.stopped_by_user;
                let status = crate::session::status_after_exit(code, requested, saw);
                parked.cmd_tx = None;
                parked.turn_active = false;
                parked.exit_code = code;
                if requested {
                    parked.exit_status = None;
                    parked.harness_status = "Idle".into();
                    parked.stopped_by_user = false;
                } else {
                    parked.exit_status = Some(status);
                    parked.harness_status = crate::session::exit_label(status, code);
                    parked.attention = true;
                }
                true
            }
        };
        if let Some(reported) = report {
            if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) {
                thread.reported_model = reported;
            }
        }
        if let Some(exchange) = finished {
            if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) {
                thread.exchanges.push(exchange);
            }
        }
        stop
    }

    fn boot_control(&mut self) -> Task<Message> {
        if self.demo || !self.config.control_socket || self.control_rx.is_some() {
            return cosmic::task::none();
        }
        let path = match crate::control::socket_path() {
            Ok(path) => path,
            Err(error) => {
                self.set_banner(error);
                return cosmic::task::none();
            }
        };
        let (tx, rx) = mpsc::unbounded_channel();
        match crate::control::listen(path, tx) {
            Ok(guard) => {
                self.control_guard = Some(guard);
                self.control_rx = Some(Arc::new(Mutex::new(rx)));
                self.pump_control()
            }
            Err(error) => {
                self.set_banner(error);
                cosmic::task::none()
            }
        }
    }

    fn pump_control(&self) -> Task<Message> {
        let Some(rx) = self.control_rx.clone() else {
            return cosmic::task::none();
        };
        cosmic::task::future(async move {
            let job = {
                let mut rx = rx.lock().await;
                rx.recv().await
            };
            match job {
                Some(job) => Message::Control(job),
                None => Message::ControlClosed,
            }
        })
    }

    fn on_control(&mut self, job: crate::control::Job) -> Task<Message> {
        match job.request.cmd.as_str() {
            "quit" => {
                let flushed = job.reply.take_flushed();
                let value = self.control_quit();
                job.reply.send(value);
                return cosmic::task::future(async move {
                    if let Some(flushed) = flushed {
                        let _ =
                            tokio::time::timeout(std::time::Duration::from_secs(2), flushed).await;
                    }
                    Message::QuitNow
                });
            }
            "focus" => {
                job.reply.send(crate::control::success(
                    serde_json::json!({ "focused": true }),
                ));
                return cosmic::task::batch(vec![self.focus_window(), self.pump_control()]);
            }
            _ => {}
        }
        let fetches = self.native_fetches_for(&job.request);
        if fetches.is_empty() {
            return self.finish_control(job, Vec::new());
        }
        cosmic::task::future(async move {
            let mut probes = Vec::new();
            for (id, command) in fetches {
                let probe = match crate::models::probe_native_models(&command).await {
                    Ok(models) => crate::control::NativeProbe {
                        harness_id: id,
                        models,
                        error: None,
                    },
                    Err(error) => crate::control::NativeProbe {
                        harness_id: id,
                        models: Vec::new(),
                        error: Some(error),
                    },
                };
                probes.push(probe);
            }
            Message::ControlNative { job, probes }
        })
    }

    fn finish_control(
        &mut self,
        job: crate::control::Job,
        probes: Vec<crate::control::NativeProbe>,
    ) -> Task<Message> {
        match self.control_remote_host(&job.request) {
            Err(error) => {
                job.reply.send(crate::control::failure(error));
                self.pump_control()
            }
            Ok(Some(host)) => {
                let path = job.request.folder.clone();
                cosmic::task::batch(vec![
                    self.pump_control(),
                    cosmic::task::future(async move {
                        let result = crate::launch::ssh_dir_exists(&host, &path).await;
                        Message::ControlChecked {
                            job,
                            result,
                            probes,
                        }
                    }),
                ])
            }
            Ok(None) => {
                let (value, task) = self.control_apply(&job.request, &probes);
                job.reply.send(value);
                cosmic::task::batch(vec![self.pump_control(), task])
            }
        }
    }

    fn on_control_checked(
        &mut self,
        job: crate::control::Job,
        result: Result<(), String>,
        probes: Vec<crate::control::NativeProbe>,
    ) -> Task<Message> {
        let (value, task) = match result {
            Err(error) => (crate::control::failure(error), cosmic::task::none()),
            Ok(()) => self.control_new(&job.request, true, &probes),
        };
        job.reply.send(value);
        cosmic::task::batch(vec![self.pump_control(), task])
    }

    /// `Some` when `new` must check a remote directory. `Err` is a final answer.
    fn control_remote_host(
        &self,
        request: &crate::control::Request,
    ) -> Result<Option<String>, String> {
        if request.cmd != "new" || request.machine == "local" {
            return Ok(None);
        }
        let Some(machine) = self
            .config
            .machines
            .iter()
            .find(|machine| machine.id == request.machine || machine.label == request.machine)
        else {
            return Err("unknown machine".into());
        };
        if machine.ssh.is_empty() {
            return Err("machine has no ssh host".into());
        }
        Ok(Some(machine.ssh.clone()))
    }

    fn native_fetches_for(&self, request: &crate::control::Request) -> Vec<(String, Vec<String>)> {
        let catalog = self.control_catalog();
        let ids = match request.cmd.as_str() {
            "list-models" => crate::control::harnesses_needing_native(&catalog),
            "new" => crate::control::harness_needs_native(&catalog, &request.harness)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        ids.into_iter()
            .map(|id| {
                let command = self
                    .config
                    .harnesses
                    .iter()
                    .find(|harness| harness.id == id)
                    .map(|harness| harness.command.clone())
                    .unwrap_or_default();
                (id, command)
            })
            .collect()
    }

    fn remember_native(&mut self, catalog: &crate::control::Catalog) {
        let mut changed = false;
        for harness in &catalog.harnesses {
            if harness.native.is_empty() {
                continue;
            }
            if self
                .native_models
                .get(&harness.id)
                .is_some_and(|models| !models.is_empty())
            {
                continue;
            }
            self.native_models.insert(
                harness.id.clone(),
                harness
                    .native
                    .iter()
                    .map(|id| (id.clone(), id.clone()))
                    .collect(),
            );
            changed = true;
        }
        if changed {
            self.rebuild_choices();
        }
    }

    fn control_apply(
        &mut self,
        request: &crate::control::Request,
        probes: &[crate::control::NativeProbe],
    ) -> (serde_json::Value, Task<Message>) {
        match request.cmd.as_str() {
            "list" => (self.control_list(), cosmic::task::none()),
            "list-models" => {
                let mut catalog = self.control_catalog();
                let (rows, warning) =
                    crate::control::list_models_after_probes(&mut catalog, probes);
                self.remember_native(&catalog);
                (
                    crate::control::attach_warning(
                        crate::control::success(serde_json::json!({ "models": rows })),
                        warning,
                    ),
                    cosmic::task::none(),
                )
            }
            "status" => (self.control_status(request.thread), cosmic::task::none()),
            "tail" => (
                self.control_tail(request.thread.unwrap_or(0), request.since),
                cosmic::task::none(),
            ),
            "new" => self.control_new(request, false, probes),
            "send" => self.control_send(request.thread.unwrap_or(0), request.prompt.trim()),
            "stop" => (
                self.control_stop(request.thread.unwrap_or(0)),
                cosmic::task::none(),
            ),
            "close" => (
                self.control_close(request.thread.unwrap_or(0)),
                cosmic::task::none(),
            ),
            other => (
                crate::control::failure(format!("unknown command {other}")),
                cosmic::task::none(),
            ),
        }
    }

    fn control_catalog(&self) -> crate::control::Catalog {
        let harnesses = self
            .config
            .harnesses
            .iter()
            .map(|harness| {
                let native = self
                    .native_models
                    .get(&harness.id)
                    .map(|models| models.iter().map(|(id, _)| id.clone()).collect())
                    .unwrap_or_default();
                crate::control::HarnessChoice {
                    id: harness.id.clone(),
                    label: harness.label.clone(),
                    accepts_endpoints: harness.accepts_endpoints(),
                    accepts_native: harness.accepts_native(),
                    native,
                }
            })
            .collect();
        let endpoints = self
            .config
            .endpoints
            .iter()
            .enumerate()
            .map(|(index, endpoint)| {
                let mut models = self
                    .models_by_endpoint
                    .get(index)
                    .cloned()
                    .unwrap_or_default();
                if let Some(default_model) = &endpoint.default_model {
                    if !default_model.is_empty() && !models.contains(default_model) {
                        models.insert(0, default_model.clone());
                    }
                }
                models.retain(|model| !model.is_empty());
                crate::control::EndpointChoice {
                    id: endpoint.id.clone(),
                    label: endpoint.label.clone(),
                    base_url: endpoint.base_url.clone(),
                    models,
                }
            })
            .collect();
        crate::control::Catalog {
            harnesses,
            endpoints,
        }
    }

    fn focus_window(&self) -> Task<Message> {
        match self.core.main_window_id() {
            Some(id) => cosmic::iced::window::gain_focus(id),
            None => cosmic::task::none(),
        }
    }

    fn control_quit(&mut self) -> serde_json::Value {
        self.store_active(false);
        let parked: Vec<u64> = self.parked.keys().copied().collect();
        for id in parked {
            self.stop_parked(id);
        }
        self.stop_harness();
        if let Some(mut child) = self.server.take() {
            self.server_owned = false;
            crate::server::force_kill(&mut child);
        }
        self.save_threads();
        crate::control::success(serde_json::json!({ "quitting": true }))
    }

    fn control_list(&self) -> serde_json::Value {
        let threads: Vec<serde_json::Value> = self
            .threads
            .iter()
            .map(|thread| self.thread_snapshot(thread.id))
            .collect();
        crate::control::success(serde_json::json!({ "threads": threads }))
    }

    fn control_status(&self, thread: Option<u64>) -> serde_json::Value {
        match thread {
            None => crate::control::success(serde_json::json!({
                "running": true,
                "pid": std::process::id(),
                "threads": self.threads.len(),
            })),
            Some(id) if self.threads.iter().any(|thread| thread.id == id) => {
                crate::control::success(serde_json::json!({ "thread": self.thread_snapshot(id) }))
            }
            Some(_) => crate::control::failure("unknown thread"),
        }
    }

    fn control_tail(&self, id: u64, since: u64) -> serde_json::Value {
        let Some(thread) = self.threads.iter().find(|thread| thread.id == id) else {
            return crate::control::failure("unknown thread");
        };
        let events: Vec<serde_json::Value> = thread
            .log
            .iter()
            .filter(|event| {
                event
                    .get("cursor")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0)
                    > since
            })
            .cloned()
            .collect();
        crate::control::success(serde_json::json!({
            "thread": id,
            "cursor": thread.log_at,
            "events": events,
        }))
    }

    fn thread_snapshot(&self, id: u64) -> serde_json::Value {
        let thread = self.threads.iter().find(|thread| thread.id == id);
        let status = if id == self.thread_id {
            status_word(self.focus_status().0)
        } else if let Some(parked) = self.parked.get(&id) {
            status_word(Self::parked_status(parked).0)
        } else {
            "idle"
        };
        let machine = thread
            .map(|thread| {
                if thread.machine.is_empty() {
                    "local".into()
                } else {
                    thread.machine.clone()
                }
            })
            .unwrap_or_default();
        let origin = thread
            .map(|thread| {
                if thread.origin.is_empty() {
                    "user".into()
                } else {
                    thread.origin.clone()
                }
            })
            .unwrap_or_else(|| "user".into());
        serde_json::json!({
            "id": id,
            "title": thread.map(|thread| thread.title.clone()).unwrap_or_default(),
            "harness": thread.map(|thread| thread.harness.clone()).unwrap_or_default(),
            "machine": machine,
            "folder": thread.map(|thread| thread.folder.clone()).unwrap_or_default(),
            "model": thread.map(|thread| thread.model.clone()).unwrap_or_default(),
            "endpoint": thread.map(|thread| thread.endpoint.clone()).unwrap_or_default(),
            "status": status,
            "origin": origin,
        })
    }

    fn control_new(
        &mut self,
        request: &crate::control::Request,
        checked: bool,
        probes: &[crate::control::NativeProbe],
    ) -> (serde_json::Value, Task<Message>) {
        if self.config.harnesses.is_empty() {
            return (
                crate::control::failure("unknown harness"),
                cosmic::task::none(),
            );
        }
        let mut catalog = self.control_catalog();
        let (resolved, warning) = match crate::control::resolve_after_probes(
            &mut catalog,
            &request.harness,
            &request.endpoint,
            &request.model,
            probes,
        ) {
            Ok(resolved) => resolved,
            Err(error) => return (crate::control::failure(error), cosmic::task::none()),
        };
        self.remember_native(&catalog);
        let harness = resolved.harness_label;
        let machine = if request.machine == "local" {
            String::new()
        } else if let Some(machine) = self
            .config
            .machines
            .iter()
            .find(|machine| machine.id == request.machine || machine.label == request.machine)
        {
            machine.id.clone()
        } else {
            return (
                crate::control::failure("unknown machine"),
                cosmic::task::none(),
            );
        };
        if !checked && !machine.is_empty() {
            return (
                crate::control::failure("folder was not checked"),
                cosmic::task::none(),
            );
        }
        if !checked && machine.is_empty() && !std::path::Path::new(&request.folder).is_dir() {
            return (
                crate::control::failure("folder does not exist"),
                cosmic::task::none(),
            );
        }
        let id = self.insert_remote(
            harness,
            machine,
            request.folder.clone(),
            request.title.clone(),
            resolved.model,
            resolved.endpoint_id,
        );
        if request.prompt.trim().is_empty() {
            return (
                crate::control::attach_warning(
                    crate::control::success(serde_json::json!({ "thread": id })),
                    warning,
                ),
                cosmic::task::none(),
            );
        }
        let (value, task) = self.control_send(id, request.prompt.trim());
        if value.get("ok") == Some(&serde_json::json!(true)) {
            (
                crate::control::attach_warning(
                    crate::control::success(serde_json::json!({ "thread": id })),
                    warning,
                ),
                task,
            )
        } else {
            (value, task)
        }
    }

    fn insert_remote(
        &mut self,
        harness: String,
        machine: String,
        folder: String,
        title: String,
        model: String,
        endpoint: String,
    ) -> u64 {
        self.clock += 1;
        let id = self.next_thread;
        self.next_thread += 1;
        let renamed = !title.trim().is_empty();
        let title = if renamed { title } else { "New thread".into() };
        self.threads.push(Thread {
            id,
            title,
            harness,
            model,
            reported_model: String::new(),
            endpoint,
            updated: self.clock,
            exchanges: Vec::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            machine,
            folder,
            archived: false,
            renamed,
            origin: "remote".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        });
        self.save_threads();
        id
    }

    fn control_send(&mut self, id: u64, text: &str) -> (serde_json::Value, Task<Message>) {
        if self.threads.iter().all(|thread| thread.id != id) {
            return (
                crate::control::failure("unknown thread"),
                cosmic::task::none(),
            );
        }
        if self.thread_exited(id) {
            return (
                crate::control::failure("thread has exited"),
                cosmic::task::none(),
            );
        }
        let text = text.to_string();
        if self.thread_busy(id) {
            let room = self
                .threads
                .iter_mut()
                .find(|thread| thread.id == id)
                .is_some_and(|thread| {
                    if thread.queue.len() >= 32 {
                        false
                    } else {
                        thread.queue.push(text);
                        true
                    }
                });
            if !room {
                return (
                    crate::control::failure("thread is busy"),
                    cosmic::task::none(),
                );
            }
            return (
                crate::control::success(serde_json::json!({ "thread": id, "queued": true })),
                cosmic::task::none(),
            );
        }
        let task = if id == self.thread_id {
            self.send_owned(text)
        } else if self
            .parked
            .get(&id)
            .is_some_and(|parked| parked.cmd_tx.is_some())
        {
            self.dispatch_parked(id, text)
        } else {
            match self.begin_background(id, Some(text)) {
                Ok(task) => task,
                Err(error) => return (crate::control::failure(error), cosmic::task::none()),
            }
        };
        (
            crate::control::success(serde_json::json!({ "thread": id, "queued": false })),
            task,
        )
    }

    fn control_stop(&mut self, id: u64) -> serde_json::Value {
        if self.threads.iter().all(|thread| thread.id != id) {
            return crate::control::failure("unknown thread");
        }
        let tx = if id == self.thread_id {
            self.cmd_tx.clone()
        } else {
            self.parked
                .get(&id)
                .and_then(|parked| parked.cmd_tx.clone())
        };
        let Some(tx) = tx else {
            return crate::control::failure("thread is not running");
        };
        if tx.send(PromptCmd::Cancel).is_err() {
            return crate::control::failure("thread is not running");
        }
        crate::control::success(serde_json::json!({ "thread": id }))
    }

    fn control_close(&mut self, id: u64) -> serde_json::Value {
        if self.threads.iter().all(|thread| thread.id != id) {
            return crate::control::failure("unknown thread");
        }
        if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) {
            thread.queue.clear();
        }
        if id == self.thread_id {
            self.stop_harness();
        } else if self.parked.contains_key(&id) {
            self.stop_parked(id);
        }
        self.push_log(
            id,
            serde_json::json!({ "kind": "status", "status": "idle" }),
        );
        crate::control::success(serde_json::json!({ "thread": id, "closed": true }))
    }

    fn thread_busy(&self, id: u64) -> bool {
        if id == self.thread_id {
            self.turn_active || self.pending_prompt.is_some()
        } else {
            self.parked
                .get(&id)
                .is_some_and(|parked| parked.turn_active || parked.pending_prompt.is_some())
        }
    }

    fn thread_exited(&self, id: u64) -> bool {
        if id == self.thread_id {
            self.exit_status.is_some() && self.cmd_tx.is_none()
        } else {
            self.parked
                .get(&id)
                .is_some_and(|parked| parked.exit_status.is_some() && parked.cmd_tx.is_none())
        }
    }

    fn dispatch_parked(&mut self, id: u64, text: String) -> Task<Message> {
        let harness = self
            .threads
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| thread.harness.clone())
            .unwrap_or_default();
        self.push_log(
            id,
            serde_json::json!({
                "kind": "message",
                "role": "user",
                "origin": "remote",
                "text": text,
            }),
        );
        let (model, endpoint) = self.thread_prompt_endpoint(id);
        if let Some(parked) = self.parked.get_mut(&id) {
            parked.turn_active = true;
            parked.pending_user = Some(text.clone());
            parked.pending_origin = "remote".into();
            parked.pending_harness = harness;
            parked.harness_status = "Running".into();
            parked.last_active = Instant::now();
            if let Some(tx) = &parked.cmd_tx {
                let _ = tx.send(PromptCmd::User {
                    text,
                    model,
                    endpoint,
                    request: RequestParams::default(),
                });
            }
        }
        cosmic::task::none()
    }

    fn begin_background(
        &mut self,
        id: u64,
        prompt: Option<String>,
    ) -> Result<Task<Message>, String> {
        let (kind, launch) = self.launch_for_thread(id)?;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let harness = self
            .threads
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| thread.harness.clone())
            .unwrap_or_default();
        let mut parked = self.parked.remove(&id).unwrap_or_else(blank_parked);
        parked.cmd_tx = Some(cmd_tx);
        parked.gen = parked.gen.wrapping_add(1);
        parked.events = Some(Arc::new(Mutex::new(ev_rx)));
        parked.starter = Some(Arc::new(Mutex::new(Some(StartPack {
            kind,
            launch,
            cmd_rx: Some(cmd_rx),
            ev_tx: Some(ev_tx),
        }))));
        parked.turn_active = prompt.is_some();
        parked.pending_prompt = prompt.clone();
        parked.pending_user = prompt.clone();
        parked.pending_origin = "remote".into();
        parked.pending_harness = harness;
        parked.stopped_by_user = false;
        parked.exit_status = None;
        parked.exit_code = None;
        parked.run_failed = false;
        parked.run_error.clear();
        parked.harness_status = "Starting".into();
        parked.started = Some(Instant::now());
        parked.last_active = Instant::now();
        self.parked.insert(id, parked);
        if let Some(text) = prompt {
            self.push_log(
                id,
                serde_json::json!({
                    "kind": "message",
                    "role": "user",
                    "origin": "remote",
                    "text": text,
                }),
            );
        }
        self.push_log(
            id,
            serde_json::json!({ "kind": "status", "status": "running" }),
        );
        Ok(self.pump_id(id))
    }

    fn launch_for_thread(&self, id: u64) -> Result<(String, SessionLaunch), String> {
        let thread = self
            .threads
            .iter()
            .find(|thread| thread.id == id)
            .ok_or_else(|| "unknown thread".to_string())?;
        let harness = self
            .config
            .harnesses
            .iter()
            .find(|item| item.label == thread.harness || item.id == thread.harness)
            .ok_or_else(|| "unknown harness".to_string())?;
        let machine = if thread.machine.is_empty() || thread.machine == "local" {
            None
        } else {
            Some(
                self.config
                    .machines
                    .iter()
                    .find(|machine| machine.id == thread.machine || machine.label == thread.machine)
                    .ok_or_else(|| "unknown machine".to_string())?,
            )
        };
        let mut command = harness.command.clone();
        let mut env = harness.env.clone();
        let mut remote_host = String::new();
        let mut remote_stop = Vec::new();
        if let Some(machine) = machine {
            command = machine.command_for(&harness.id, &command);
            for (key, value) in &machine.env {
                env.insert(key.clone(), value.clone());
            }
            remote_host = machine.ssh.clone();
            if let Ok(stop) = launch::ssh_stop(&machine.ssh, &command) {
                remote_stop = stop;
            }
        }
        if command.is_empty() {
            return Err("command missing".into());
        }
        if !crate::session::folder_path_ok(&thread.folder) {
            return Err("folder must be an absolute path, not empty, relative, or home".into());
        }
        let endpoint = if thread.endpoint.is_empty() {
            None
        } else {
            self.config
                .endpoints
                .iter()
                .find(|endpoint| endpoint.id == thread.endpoint)
        };
        Ok((
            harness.kind.clone(),
            SessionLaunch {
                command,
                work_dir: std::path::PathBuf::from(&thread.folder),
                always_approve: harness.always_approve,
                system_prompt: harness.system_prompt.clone(),
                env,
                model: thread.model.clone(),
                endpoint_id: endpoint
                    .map(|endpoint| endpoint.id.clone())
                    .unwrap_or_default(),
                base_url: endpoint
                    .map(|endpoint| endpoint.base_url.clone())
                    .unwrap_or_default(),
                model_arg: harness.model_arg.clone(),
                remote_host,
                remote_stop,
            },
        ))
    }

    fn drain_focus_queue(&mut self) -> Task<Message> {
        if self.turn_active || self.pending_prompt.is_some() || self.cmd_tx.is_none() {
            return cosmic::task::none();
        }
        let id = self.thread_id;
        let next = self
            .threads
            .iter_mut()
            .find(|thread| thread.id == id)
            .and_then(|thread| {
                if thread.queue.is_empty() {
                    None
                } else {
                    Some(thread.queue.remove(0))
                }
            });
        let Some(text) = next else {
            return cosmic::task::none();
        };
        self.send_owned(text)
    }

    fn drain_parked_queue(&mut self, id: u64) {
        let busy = self.parked.get(&id).is_some_and(|parked| {
            parked.turn_active || parked.pending_prompt.is_some() || parked.cmd_tx.is_none()
        });
        if busy {
            return;
        }
        let next = self
            .threads
            .iter_mut()
            .find(|thread| thread.id == id)
            .and_then(|thread| {
                if thread.queue.is_empty() {
                    None
                } else {
                    Some(thread.queue.remove(0))
                }
            });
        if let Some(text) = next {
            let _ = self.dispatch_parked(id, text);
        }
    }

    fn push_log(&mut self, id: u64, mut body: serde_json::Value) {
        let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) else {
            return;
        };
        thread.log_at += 1;
        if let Some(map) = body.as_object_mut() {
            map.insert("cursor".into(), serde_json::json!(thread.log_at));
        }
        thread.log.push(body);
        if thread.log.len() > 400 {
            thread.log.remove(0);
        }
    }

    fn note_agent(&mut self, id: u64, event: &AgentEvent) {
        let body = match event {
            AgentEvent::MessageDelta(text) => serde_json::json!({
                "kind": "message",
                "role": "assistant",
                "text": text,
            }),
            AgentEvent::ToolUpsert {
                name,
                status,
                result_summary,
                ..
            } => serde_json::json!({
                "kind": "tool",
                "name": name.clone().unwrap_or_else(|| "tool".into()),
                "status": status.clone().unwrap_or_default(),
                "result": result_summary.clone().unwrap_or_default(),
            }),
            AgentEvent::Ready => serde_json::json!({ "kind": "status", "status": "running" }),
            AgentEvent::TurnFinished { .. } => {
                serde_json::json!({ "kind": "status", "status": "idle" })
            }
            AgentEvent::Permission { .. } => {
                serde_json::json!({ "kind": "status", "status": "waiting" })
            }
            AgentEvent::Error(_) => serde_json::json!({ "kind": "status", "status": "error" }),
            AgentEvent::Exited { code } => {
                let status = if self.thread_stopped(id) {
                    "idle"
                } else if *code == Some(0) {
                    "exited"
                } else {
                    "error"
                };
                serde_json::json!({ "kind": "status", "status": status })
            }
            AgentEvent::Status(text) if !text.is_empty() => {
                serde_json::json!({ "kind": "status", "status": text })
            }
            _ => return,
        };
        self.push_log(id, body);
    }

    fn thread_stopped(&self, id: u64) -> bool {
        if id == self.thread_id {
            self.stopped_by_user
        } else {
            self.parked
                .get(&id)
                .is_some_and(|parked| parked.stopped_by_user)
        }
    }

    fn stop_parked(&mut self, id: u64) {
        let Some(parked) = self.parked.get_mut(&id) else {
            return;
        };
        parked.stopped_by_user = true;
        parked.exit_status = None;
        if let Some(tx) = &parked.cmd_tx {
            let _ = tx.send(PromptCmd::Cancel);
            let _ = tx.send(PromptCmd::Shutdown);
        }
        parked.gen = parked.gen.wrapping_add(1);
        parked.cmd_tx = None;
        parked.events = None;
        parked.starter = None;
        parked.turn_active = false;
        parked.harness_status = "Idle".into();
    }

    fn sweep_idle(&mut self) {
        let minutes = self.config.idle_stop_minutes;
        if minutes == 0 || self.demo {
            return;
        }
        let now = Instant::now();
        if self.cmd_tx.is_some()
            && !self.turn_active
            && self.permission.is_none()
            && crate::session::idle_expired(self.last_active, now, minutes)
        {
            self.stop_harness();
        }
        let stale: Vec<u64> = self
            .parked
            .iter()
            .filter(|(_, parked)| {
                parked.cmd_tx.is_some()
                    && !parked.turn_active
                    && parked.permission.is_none()
                    && crate::session::idle_expired(parked.last_active, now, minutes)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.stop_parked(id);
        }
    }

    fn attention_count(&self) -> usize {
        self.parked
            .values()
            .filter(|parked| parked.attention)
            .count()
    }

    /// Returns true when the pump must stop.
    fn handle_event(&mut self, event: AgentEvent) -> bool {
        self.last_active = Instant::now();
        self.note_agent(self.thread_id, &event);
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
                let text = crate::redact::redact(&text);
                let text = crate::launch::explain_ssh(&text).unwrap_or(text);
                if !self.session_machine.is_empty()
                    || crate::launch::classify_ssh_error(&text).is_some()
                {
                    self.run_error = text.clone();
                }
                self.set_banner(text.clone());
                let startup = self.pending_prompt.is_some();
                if self.pending_user.is_some() || self.turn_active {
                    self.fail_turn(&text);
                }
                if startup {
                    self.stop_harness();
                    true
                } else {
                    false
                }
            }
            AgentEvent::Stderr(text) => {
                self.stderr_tail = text;
                if self.run_failed {
                    if let Some(last) = self.exchanges.last_mut() {
                        if last.stderr.is_empty() {
                            last.stderr = self.stderr_tail.clone();
                            last.stderr_open = self.stderr_tail.lines().count() <= 12;
                        }
                    }
                }
                false
            }
            AgentEvent::NativeModels { models } => {
                if let Some(id) = self.active_id() {
                    if !models.is_empty() {
                        self.native_models.insert(id, models);
                        self.rebuild_choices();
                    }
                }
                false
            }
            AgentEvent::SessionModel { reported, .. } => {
                if !reported.is_empty() {
                    if let Some(thread) = self
                        .threads
                        .iter_mut()
                        .find(|thread| thread.id == self.thread_id)
                    {
                        thread.reported_model = reported;
                    }
                    self.save_threads();
                }
                false
            }
            AgentEvent::ReasoningDelta(text) => {
                if self.show_reasoning {
                    push_capped(&mut self.reasoning, &text);
                }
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
                self.harness_status = "Waiting for permission".into();
                false
            }
            AgentEvent::Usage {
                input_tokens,
                output_tokens,
            } => {
                self.usage_line = format!("{input_tokens} in, {output_tokens} out");
                false
            }
            AgentEvent::TurnFinished { stop_reason } => {
                self.finish_turn(&stop_reason);
                false
            }
            AgentEvent::Exited { code } => {
                self.note_dead(code);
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
            let assistant = std::mem::take(&mut self.live_reply);
            let tool_pairs: Vec<(&str, &str)> = self
                .tools
                .iter()
                .filter(|row| !row.logged)
                .map(|row| (row.status.as_str(), row.result.as_str()))
                .collect();
            let notice = if crate::session::empty_reply(&assistant, &tool_pairs) {
                "empty reply".to_string()
            } else {
                String::new()
            };
            self.empty_reply = !notice.is_empty();
            self.exchanges.push(Exchange {
                harness: self.pending_harness.clone(),
                user,
                assistant,
                error: String::new(),
                stderr: String::new(),
                stderr_open: false,
                usage: self.usage_line.clone(),
                notice,
                origin: if self.pending_origin == "remote" {
                    "remote".into()
                } else {
                    "user".into()
                },
            });
        }
        self.run_failed = false;
        self.commit_turn_history();
        self.remember_thread(true);
        self.pending_origin.clear();
        if server::should_auto_stop(self.config.auto_stop_server, self.server_owned, stop_reason) {
            self.stop_server_queued = true;
        }
    }

    fn fail_turn(&mut self, message: &str) {
        self.turn_active = false;
        self.run_failed = true;
        self.reasoning_open = false;
        self.hold_for_server = false;
        self.pending_prompt = None;
        self.harness_status = "Error".into();
        let user = self.pending_user.take().unwrap_or_default();
        let assistant = std::mem::take(&mut self.live_reply);
        if !user.is_empty() || !message.is_empty() {
            self.exchanges.push(Exchange {
                harness: if self.pending_harness.is_empty() {
                    "Lumen".into()
                } else {
                    self.pending_harness.clone()
                },
                user,
                assistant: assistant.clone(),
                error: message.to_string(),
                stderr: self.stderr_tail.clone(),
                stderr_open: self.stderr_tail.lines().count() <= 12,
                usage: self.usage_line.clone(),
                notice: String::new(),
                origin: if self.pending_origin == "remote" {
                    "remote".into()
                } else {
                    "user".into()
                },
            });
        }
        if !assistant.is_empty() {
            self.append_history(&serde_json::json!({
                "ts": history::utc_iso(),
                "role": "assistant",
                "text": assistant,
            }));
        }
        self.append_history(&serde_json::json!({
            "ts": history::utc_iso(),
            "role": "error",
            "text": message,
            "stderr": self.stderr_tail,
        }));
        self.pending_origin.clear();
        self.remember_thread(true);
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
            self.set_banner(format!("Could not write session history: {err}"));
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
        if self.demo {
            self.set_banner("Demo does not launch a server.");
            return cosmic::task::none();
        }
        self.note_child_exit();
        self.commit_launch_text();
        if let Some(endpoint) = self.selected_endpoint() {
            if endpoint.launches_over_ssh() {
                return self.remote_cycle(&endpoint, false);
            }
        }
        if self.server_owned || self.external_up {
            return cosmic::task::none();
        }
        let settings = self
            .server_endpoint()
            .map(|endpoint| endpoint.launch.clone())
            .unwrap_or_default();
        let argv = launch::build_command(&self.config.server.command, &settings);
        self.spawn_built(argv)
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
        self.sweep_idle();
        self.note_child_exit();
        if self.poll_inflight {
            return cosmic::task::none();
        }
        let Some(endpoint) = self.server_endpoint().cloned() else {
            return cosmic::task::none();
        };
        let remote_url = self
            .selected_endpoint()
            .filter(|item| item.launches_over_ssh())
            .map(|item| item.base_url);
        self.poll_inflight = true;
        let query_vram = self.server_owned || self.external_up;
        cosmic::task::future(async move {
            let probe = server::probe(&endpoint.base_url, query_vram).await;
            let remote = match remote_url {
                Some(url) => Some(server::check_remote(&url).await),
                None => None,
            };
            Message::Sample { probe, remote }
        })
    }

    fn apply_probe(&mut self, probe: Probe) -> Task<Message> {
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
        if should_retry_models(
            probe.health_ok,
            self.models_failed,
            self.models_inflight,
            self.demo,
        ) {
            self.refresh_models()
        } else {
            cosmic::task::none()
        }
    }

    fn set_banner(&mut self, text: impl Into<String>) {
        self.banner = text.into();
        self.banner_expanded = false;
    }

    fn clear_banner(&mut self) {
        self.banner.clear();
        self.banner_expanded = false;
    }

    fn logical_size(&self) -> (f32, f32) {
        if self.viewport_physical {
            let scale = self.core.scale_factor().max(0.1);
            (self.viewport_w / scale, self.viewport_h / scale)
        } else {
            (self.viewport_w, self.viewport_h)
        }
    }

    fn focus_folder(&self) -> String {
        self.threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .map(|thread| {
                if thread.folder.is_empty() {
                    "No folder".to_string()
                } else {
                    thread.folder.clone()
                }
            })
            .unwrap_or_else(|| "No folder".into())
    }

    fn focus_status(&self) -> (crate::session::RunStatus, String) {
        if let Some(status) = self.exit_status {
            return (status, crate::session::exit_label(status, self.exit_code));
        }
        if self.permission.is_some() || self.harness_status == "Waiting for permission" {
            return (
                crate::session::RunStatus::Waiting,
                crate::session::RunStatus::Waiting.label().into(),
            );
        }
        let running = self.turn_active
            || matches!(
                self.harness_status.as_str(),
                "Running" | "Starting" | "Connecting" | "Ready"
            )
            || self.harness_status.starts_with("Connected");
        if running {
            return (
                crate::session::RunStatus::Running,
                crate::session::RunStatus::Running.label().into(),
            );
        }
        if self.run_failed || self.harness_status == "Error" {
            return (
                crate::session::RunStatus::Error,
                crate::session::RunStatus::Error.label().into(),
            );
        }
        (
            crate::session::RunStatus::Idle,
            crate::session::RunStatus::Idle.label().into(),
        )
    }

    fn parked_status(parked: &Parked) -> (crate::session::RunStatus, String) {
        if let Some(status) = parked.exit_status {
            return (status, crate::session::exit_label(status, parked.exit_code));
        }
        if parked.permission.is_some() || parked.harness_status == "Waiting for permission" {
            return (
                crate::session::RunStatus::Waiting,
                crate::session::RunStatus::Waiting.label().into(),
            );
        }
        if parked.turn_active
            || matches!(
                parked.harness_status.as_str(),
                "Running" | "Starting" | "Connecting" | "Ready"
            )
        {
            return (
                crate::session::RunStatus::Running,
                crate::session::RunStatus::Running.label().into(),
            );
        }
        if parked.run_failed {
            return (
                crate::session::RunStatus::Error,
                crate::session::RunStatus::Error.label().into(),
            );
        }
        (
            crate::session::RunStatus::Idle,
            crate::session::RunStatus::Idle.label().into(),
        )
    }

    fn machine_label(&self, id: &str) -> String {
        if id.is_empty() {
            return "This computer".into();
        }
        self.config
            .machines
            .iter()
            .find(|machine| machine.id == id)
            .map(|machine| machine.label.clone())
            .unwrap_or_else(|| id.to_string())
    }

    fn elapsed_since(&self, started: Option<Instant>) -> String {
        match started {
            Some(started) => crate::session::format_elapsed(started.elapsed()),
            None => "—".into(),
        }
    }

    fn overview_grid(&self) -> Element<'_, Message> {
        let (width, _) = self.logical_size();
        let columns = overview_columns(width);
        let ids: Vec<u64> = self
            .threads
            .iter()
            .filter(|thread| !thread.archived)
            .map(|thread| thread.id)
            .collect();
        let mut grid = widget::Column::new()
            .spacing(FRAME_GAP)
            .width(Length::Fill)
            .push(widget::text::title4("Overview"));
        let mut row = widget::Row::new()
            .spacing(FRAME_GAP)
            .align_y(Alignment::Start)
            .width(Length::Fill);
        let mut count = 0;
        for id in ids {
            row = row.push(self.overview_tile(id));
            count += 1;
            if count == columns {
                grid = grid.push(row);
                row = widget::Row::new()
                    .spacing(FRAME_GAP)
                    .align_y(Alignment::Start)
                    .width(Length::Fill);
                count = 0;
            }
        }
        if count > 0 {
            for _ in count..columns {
                row = row.push(widget::space::horizontal());
            }
            grid = grid.push(row);
        }
        widget::scrollable(grid)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    }

    fn overview_tile(&self, id: u64) -> Element<'_, Message> {
        let thread = self.threads.iter().find(|thread| thread.id == id);
        let title = thread
            .map(|thread| thread.title.clone())
            .unwrap_or_else(|| "Thread".into());
        let harness = thread
            .map(|thread| thread.harness.clone())
            .unwrap_or_default();
        let model = thread
            .map(|thread| {
                if thread.reported_model.is_empty() {
                    thread.model.clone()
                } else {
                    thread.reported_model.clone()
                }
            })
            .unwrap_or_default();
        let folder = thread
            .map(|thread| thread.folder.clone())
            .unwrap_or_default();
        let machine_id = thread
            .map(|thread| thread.machine.clone())
            .unwrap_or_default();
        let remote = thread.is_some_and(|thread| thread.origin == "remote");
        let (status, status_text, elapsed, tokens, tail, attention) = if id == self.thread_id {
            let (status, text) = self.focus_status();
            let tail = crate::session::last_lines(&self.live_reply, 3);
            (
                status,
                text,
                self.elapsed_since(self.started),
                self.usage_line.clone(),
                tail,
                false,
            )
        } else if let Some(parked) = self.parked.get(&id) {
            let (status, text) = Self::parked_status(parked);
            let tail = if parked.tail.is_empty() {
                crate::session::last_lines(&parked.live_reply, 3)
            } else {
                parked.tail.clone()
            };
            (
                status,
                text,
                self.elapsed_since(parked.started),
                parked.usage_line.clone(),
                tail,
                parked.attention,
            )
        } else {
            (
                crate::session::RunStatus::Idle,
                "Idle".into(),
                "—".into(),
                String::new(),
                String::new(),
                false,
            )
        };
        let kind = match status {
            crate::session::RunStatus::Running | crate::session::RunStatus::Waiting => {
                Presence::Connected
            }
            crate::session::RunStatus::Idle => Presence::Idle,
            crate::session::RunStatus::Exited | crate::session::RunStatus::Error => Presence::Error,
        };
        let mut lines = widget::Column::new()
            .spacing(FRAME_GAP)
            .width(Length::Fill)
            .push(ellipsis(title, true));
        if remote {
            lines = lines.push(remote_mark());
        }
        lines = lines
            .push(ellipsis(
                format!(
                    "{} · {} · {}",
                    self.machine_label(&machine_id),
                    if harness.is_empty() {
                        "No harness"
                    } else {
                        harness.as_str()
                    },
                    if model.is_empty() {
                        "no model"
                    } else {
                        model.as_str()
                    }
                ),
                false,
            ))
            .push(ellipsis(
                if folder.is_empty() {
                    "No folder".to_string()
                } else {
                    folder
                },
                false,
            ))
            .push(
                widget::Row::new()
                    .spacing(FRAME_GAP)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .push(status_dot(kind))
                    .push(ellipsis(format!("{status_text} · {elapsed}"), false)),
            );
        if !tokens.is_empty() {
            lines = lines.push(ellipsis(tokens, false));
        }
        if attention {
            lines = lines.push(ellipsis("Needs attention", false));
        }
        if !tail.is_empty() {
            lines = lines.push(muted_mono(tail));
        }
        card_button(
            lines,
            Message::OpenThread(id),
            id == self.thread_id,
            attention,
        )
    }

    fn exit_panel(&self) -> Element<'_, Message> {
        let label = self
            .exit_status
            .map(|status| crate::session::exit_label(status, self.exit_code))
            .unwrap_or_else(|| "Exited".into());
        let mut column = widget::Column::new()
            .spacing(cosmic::theme::spacing().space_xs)
            .width(Length::Fill)
            .push(widget::text::body(label))
            .push(widget::button::suggested("Restart").on_press(Message::RestartHarness));
        if !self.stderr_tail.is_empty() {
            column = column.push(
                widget::text::caption(self.stderr_tail.clone())
                    .width(Length::Fill)
                    .wrapping(Wrapping::WordOrGlyph),
            );
        }
        frame(column, false, false)
    }

    fn folder_picker(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing();
        let remote = self.selected_machine();
        let heading = match remote {
            Some(machine) => format!("Folder on {}", machine.label),
            None => "Working folder".into(),
        };
        let hint = match remote {
            Some(_) => "Type an absolute path. Lumen checks it with ssh test -d.",
            None => "Pick a folder for this thread. Home is not used unless you choose it.",
        };
        let text = self
            .folder_pick
            .as_ref()
            .map(|pick| pick.text.as_str())
            .unwrap_or("");
        let error = self
            .folder_pick
            .as_ref()
            .map(|pick| pick.error.as_str())
            .unwrap_or("");
        let mut column = widget::Column::new()
            .spacing(space.space_xs)
            .width(Length::Fill)
            .push(widget::text::title4(heading))
            .push(widget::text::body(hint).width(Length::Fill))
            .push(text_field("Absolute folder", text, Message::FolderText))
            .push(
                widget::button::suggested(if remote.is_some() {
                    "Check folder"
                } else {
                    "Use this folder"
                })
                .on_press(Message::ConfirmFolder),
            );
        if remote.is_none() {
            column = column
                .push(widget::button::standard("Choose folder…").on_press(Message::ChooseFolder));
        }
        column = column.push(widget::text::caption("Recent"));
        for path in &self.recent_folders {
            let path = path.clone();
            column = column.push(card_button(
                ellipsis(path.clone(), false),
                Message::PickRecent(path),
                false,
                false,
            ));
        }
        if !error.is_empty() {
            column = column.push(widget::text::caption(error.to_string()));
        }
        column = column.push(widget::button::standard("Cancel").on_press(Message::CancelFolder));
        widget::scrollable(column)
            .height(Length::Fill)
            .width(Length::Fill)
            .into()
    }

    fn center_pane(&self) -> Element<'_, Message> {
        let (_, height) = self.logical_size();
        let space = cosmic::theme::spacing();
        let tight = height <= 700.0;
        let gap = if tight {
            space.space_xxs
        } else {
            space.space_s
        };
        let mut column = widget::Column::new()
            .spacing(gap)
            .width(Length::Fill)
            .height(Length::Fill);
        if let Some(reopen) = self.reopen_row() {
            column = column.push(reopen);
        }
        if !self.banner.is_empty() {
            column = column.push(notice_banner(
                &self.banner,
                self.banner_expanded,
                Message::ToggleBanner,
                Message::DismissBanner,
            ));
        }
        if !self.models_error.is_empty() {
            column = column.push(notice_banner(
                &self.models_error,
                self.models_error_expanded,
                Message::ToggleModels,
                Message::DismissModels,
            ));
        }
        if self.demo && !tight {
            column = column.push(
                widget::text::caption("Sample session. Nothing is sent to a harness or a server.")
                    .width(Length::Fill)
                    .wrapping(Wrapping::None)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
            );
        }
        if self.folder_pick.is_some() {
            column = column.push(self.folder_picker());
        } else if self.show_overview {
            column = column.push(self.overview_grid());
        } else {
            if self.exit_status.is_some() {
                column = column.push(self.exit_panel());
            }
            column = column
                .push(self.transcript())
                .push(self.reasoning_panel())
                .push(self.tool_log())
                .push(self.composer());
        }
        if !tight {
            column = column.push(
                widget::text::caption(format!(
                    "{}  ·  History {}",
                    self.harness_status,
                    history_label()
                ))
                .width(Length::Fill)
                .wrapping(Wrapping::None)
                .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
            );
        }
        column.into()
    }

    fn reopen_row(&self) -> Option<Element<'_, Message>> {
        let (width, _) = self.logical_size();
        if !wide_columns(width) || self.left_open {
            return None;
        }
        let space = cosmic::theme::spacing().space_xs;
        Some(
            widget::Row::new()
                .spacing(space)
                .width(Length::Fill)
                .push(widget::button::standard("Threads").on_press(Message::ToggleLeft))
                .into(),
        )
    }

    fn pane_switcher(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing().space_xxs;
        let mut row = widget::Row::new().spacing(space).width(Length::Fill);
        for (index, label) in [(0u8, "Threads"), (1, "Conversation"), (2, "Agent")] {
            let selected = match (index, self.pane) {
                (0, Pane::Threads) | (1, Pane::Center) | (2, Pane::Picker) => true,
                _ => false,
            };
            let button = if selected {
                widget::button::suggested(label)
            } else {
                widget::button::standard(label)
            };
            row = row.push(button.on_press(Message::ShowPane(index)));
        }
        row.into()
    }

    fn thread_pane(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing();
        let (width, _) = self.logical_size();
        let mut header = widget::Row::new()
            .spacing(space.space_xxs)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .push(widget::text::title4("Threads").width(Length::Fill));
        if wide_columns(width) {
            header = header
                .push(widget::space::horizontal())
                .push(widget::button::text("Hide").on_press(Message::ToggleLeft));
        }
        let mut list = widget::Column::new()
            .spacing(space.space_xxs)
            .width(Length::Fill)
            .push(
                widget::button::suggested("New thread")
                    .on_press(Message::NewThread)
                    .width(Length::Fill),
            );
        let visible: Vec<usize> = self
            .threads
            .iter()
            .enumerate()
            .filter(|(_, thread)| thread.archived == self.show_archived)
            .map(|(index, _)| index)
            .collect();
        let updated: Vec<u64> = visible
            .iter()
            .map(|index| self.threads[*index].updated)
            .collect();
        for index in newest_first(&updated) {
            list = list.push(self.thread_row(visible[index]));
        }
        let archived_count = self.threads.iter().filter(|thread| thread.archived).count();
        let archive_label = if self.show_archived {
            "Back to threads".to_string()
        } else if archived_count == 0 {
            "Archived".to_string()
        } else {
            format!("Archived ({archived_count})")
        };
        widget::Column::new()
            .spacing(space.space_xs)
            .width(Length::Fill)
            .height(Length::Fill)
            .push(
                widget::container(header)
                    .padding([0.0, SCROLL_GUTTER, 0.0, 2.0])
                    .width(Length::Fill),
            )
            .push(pane_scroll(list))
            .push(
                widget::button::standard(archive_label)
                    .on_press(Message::ToggleArchived)
                    .width(Length::Fill),
            )
            .into()
    }

    fn thread_row(&self, index: usize) -> Element<'_, Message> {
        let thread = &self.threads[index];
        let selected = thread.id == self.thread_id;
        let attention = self
            .parked
            .get(&thread.id)
            .is_some_and(|parked| parked.attention);
        let place = self
            .config
            .machines
            .iter()
            .find(|machine| machine.id == thread.machine)
            .map(|machine| machine.label.as_str())
            .unwrap_or("");
        let folder_text = if thread.folder.is_empty() {
            "No folder".to_string()
        } else {
            thread.folder.clone()
        };
        let mut lines = widget::Column::new()
            .spacing(FRAME_GAP)
            .width(Length::Fill)
            .push(ellipsis(thread.title.clone(), true));
        if thread.origin == "remote" {
            lines = lines.push(remote_mark());
        }
        lines = lines
            .push(ellipsis(
                thread_caption(&thread.harness, &thread.reported_model, place),
                false,
            ))
            .push(ellipsis(folder_text, false));
        if attention {
            lines = lines.push(ellipsis("Needs attention", false));
        }
        let id = thread.id;
        let open = widget::button::custom(lines)
            .padding(0)
            .width(Length::Fill)
            .class(cosmic::theme::Button::Link)
            .on_press(Message::OpenThread(id));
        let menu_label = if self.thread_menu == Some(id) {
            "Close"
        } else {
            "Actions"
        };
        let mut inner = widget::Column::new()
            .spacing(FRAME_GAP)
            .width(Length::Fill)
            .push(open)
            .push(
                widget::button::text(menu_label)
                    .class(cosmic::theme::Button::Link)
                    .on_press(Message::ThreadMenu(id)),
            );
        if self.thread_menu == Some(id) {
            inner = inner.push(self.thread_actions(id, thread.archived));
        }
        frame(inner, selected, attention)
    }

    fn thread_actions(&self, id: u64, archived: bool) -> Element<'_, Message> {
        if self.rename_for == Some(id) {
            return widget::Column::new()
                .spacing(4)
                .width(Length::Fill)
                .push(text_field(
                    "Thread name",
                    &self.rename_text,
                    Message::RenameText,
                ))
                .push(
                    widget::button::suggested("Save name")
                        .on_press(Message::CommitRename)
                        .width(Length::Fill),
                )
                .into();
        }
        if self.delete_confirm == Some(id) {
            return widget::Column::new()
                .spacing(4)
                .width(Length::Fill)
                .push(wrap_line(
                    "Delete this thread? It is removed from disk.".into(),
                ))
                .push(
                    widget::button::destructive("Delete")
                        .on_press(Message::ConfirmDelete)
                        .width(Length::Fill),
                )
                .push(
                    widget::button::standard("Cancel")
                        .on_press(Message::CancelDelete)
                        .width(Length::Fill),
                )
                .into();
        }
        let archive = if archived {
            widget::button::standard("Unarchive").on_press(Message::UnarchiveThread(id))
        } else {
            widget::button::standard("Archive").on_press(Message::ArchiveThread(id))
        };
        widget::Column::new()
            .spacing(4)
            .width(Length::Fill)
            .push(archive.width(Length::Fill))
            .push(
                widget::button::standard("Rename")
                    .on_press(Message::StartRename(id))
                    .width(Length::Fill),
            )
            .push(
                widget::button::destructive("Delete")
                    .on_press(Message::AskDelete(id))
                    .width(Length::Fill),
            )
            .into()
    }

    fn picker_pane(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing().space_s;
        let mut column = widget::Column::new()
            .spacing(space)
            .width(Length::Fill)
            .height(Length::Fill)
            .push(self.agent_card())
            .push(self.agent_status_line());
        if self.manages_server() {
            column = column.push(self.server_section());
        }
        column.into()
    }

    fn agent_card(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing();
        let (width, _) = self.logical_size();
        let mut header = widget::Row::new()
            .spacing(space.space_xxs)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .push(widget::text::title4("Agent").width(Length::Fill));
        if wide_columns(width) {
            header = header
                .push(widget::space::horizontal())
                .push(widget::button::text("Hide").on_press(Message::ToggleRight));
        }
        let harness = if self.config.harnesses.is_empty() {
            widget::text::caption("Add a harness to the config file.")
                .width(Length::Fill)
                .wrapping(Wrapping::WordOrGlyph)
                .into()
        } else {
            let labels = self
                .config
                .harnesses
                .iter()
                .map(|harness| harness.label.clone())
                .collect::<Vec<_>>();
            dropdown_owned(labels, self.harness_index(), Message::Harness)
        };
        let body = widget::Column::new()
            .spacing(space.space_xs)
            .width(Length::Fill)
            .push(header)
            .push(labeled(
                "Run on",
                dropdown_owned(self.machine_labels(), self.machine_index, Message::Machine),
            ))
            .push(labeled("Harness", harness))
            .push(labeled(
                "Model",
                dropdown_owned(self.model_labels.clone(), self.model_index, Message::Model),
            ))
            .push(labeled(
                "Folder",
                widget::text::caption(self.focus_folder())
                    .width(Length::Fill)
                    .wrapping(Wrapping::None)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .into(),
            ));
        frame(body, false, false)
    }

    fn agent_rail(&self) -> Element<'_, Message> {
        widget::Column::new()
            .spacing(cosmic::theme::spacing().space_xxs)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .push(
                widget::button::text("›")
                    .on_press(Message::ToggleRight)
                    .width(Length::Fill),
            )
            .into()
    }

    fn agent_status_line(&self) -> Element<'_, Message> {
        let (kind, text) = self.agent_presence();
        widget::Row::new()
            .spacing(8)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .push(status_dot(kind))
            .push(
                widget::text::caption(text)
                    .width(Length::Fill)
                    .wrapping(Wrapping::None)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
            )
            .into()
    }

    fn agent_presence(&self) -> (Presence, String) {
        let key = if self.selection_is_native() {
            String::new()
        } else {
            self.key_line.clone()
        };
        let with_key = |word: String| {
            if key.is_empty() {
                word
            } else {
                format!("{word} · {key}")
            }
        };
        let (status, label) = self.focus_status();
        let kind = match status {
            crate::session::RunStatus::Running | crate::session::RunStatus::Waiting => {
                Presence::Connected
            }
            crate::session::RunStatus::Idle => Presence::Idle,
            crate::session::RunStatus::Exited | crate::session::RunStatus::Error => Presence::Error,
        };
        if !self.run_error.is_empty()
            && !matches!(
                status,
                crate::session::RunStatus::Exited | crate::session::RunStatus::Error
            )
        {
            return (Presence::Error, one_status_line(&self.run_error, &key));
        }
        (kind, with_key(label))
    }

    fn selection_is_native(&self) -> bool {
        self.choice_native
            .get(self.model_index)
            .and_then(|item| item.as_ref())
            .is_some()
    }

    /// The local llama-server, or a remote process Lumen starts over SSH.
    /// A cloud API and a harness-native model do not get this section.
    fn manages_server(&self) -> bool {
        if self.selection_is_native() {
            return false;
        }
        self.selected_endpoint().is_some_and(|endpoint| {
            endpoint.id == self.config.server.endpoint || endpoint.launches_over_ssh()
        })
    }

    fn server_section(&self) -> Element<'_, Message> {
        let remote = self
            .selected_endpoint()
            .is_some_and(|endpoint| endpoint.launches_over_ssh());
        let title = if remote {
            "Remote server"
        } else {
            "Local server"
        };
        let label = if self.settings_open {
            format!("Hide {title}")
        } else {
            title.to_string()
        };
        let mut column = widget::Column::new()
            .spacing(cosmic::theme::spacing().space_xs)
            .width(Length::Fill)
            .height(Length::Fill)
            .push(
                widget::button::standard(label)
                    .on_press(Message::ToggleSettings)
                    .width(Length::Fill),
            );
        if self.settings_open {
            let (meter, warn) = self.meter_line();
            let mut form = widget::Column::new()
                .spacing(cosmic::theme::spacing().space_xs)
                .width(Length::Fill)
                .push(self.server_buttons(remote))
                .push(wrap_line(meter));
            if let Some(warn) = warn {
                form = form.push(wrap_line(warn));
            }
            if remote && !self.remote_line.is_empty() {
                form = form.push(wrap_line(self.remote_line.clone()));
            }
            form = form
                .push(wrapped_check(
                    self.config.auto_stop_server,
                    "Stop the local server when a run finishes",
                    Message::AutoStop,
                ))
                .push(self.settings_form());
            column = column.push(pane_scroll(form));
        }
        column.into()
    }

    fn server_buttons(&self, remote: bool) -> Element<'_, Message> {
        let space = cosmic::theme::spacing().space_xxs;
        let start_label = if remote { "Start remote" } else { "Start" };
        let stop_label = if remote { "Stop remote" } else { "Stop" };
        let start = widget::button::suggested(start_label).width(Length::Fill);
        let start: Element<_> = if self.start_enabled(remote) {
            start.on_press(Message::StartServer).into()
        } else {
            start.into()
        };
        let stop = widget::button::destructive(stop_label).width(Length::Fill);
        let stop: Element<_> = if remote || self.server_owned {
            stop.on_press(Message::StopServer).into()
        } else {
            stop.into()
        };
        let word = if remote {
            if self.remote_line.is_empty() {
                "remote"
            } else if self.remote_line == REMOTE_UNREACHABLE {
                "down"
            } else {
                "up"
            }
        } else if self.server_owned {
            self.server_status.as_str()
        } else if self.external_up {
            "running"
        } else {
            "stopped"
        };
        widget::Column::new()
            .spacing(space)
            .width(Length::Fill)
            .push(wrap_line(capitalize(word)))
            .push(
                widget::Row::new()
                    .spacing(space)
                    .width(Length::Fill)
                    .push(start)
                    .push(stop),
            )
            .into()
    }

    fn start_enabled(&self, remote: bool) -> bool {
        if self.demo {
            return true;
        }
        if remote {
            return self.selected_endpoint().is_some_and(|endpoint| {
                !endpoint.ssh_host.is_empty() && !endpoint.remote_command.is_empty()
            });
        }
        self.can_start()
    }

    fn meter_line(&self) -> (String, Option<String>) {
        let rate = match self.tokens_per_sec {
            Some(value) => format!("{value:.1} tok/s"),
            None => "— tok/s".into(),
        };
        match self.vram {
            Some((used, total)) => {
                let pct = if total == 0 {
                    0
                } else {
                    (used.saturating_mul(100) / total).min(100)
                };
                let warn = if launch::vram_hot(used, total) {
                    Some("VRAM over 95%".into())
                } else {
                    None
                };
                (format!("VRAM {used} / {total} MiB ({pct}%) · {rate}"), warn)
            }
            None => (format!("VRAM n/a · {rate}"), None),
        }
    }

    fn settings_form(&self) -> Element<'_, Message> {
        let space = cosmic::theme::spacing().space_xxs;
        let launch = self
            .selected_endpoint()
            .map(|endpoint| endpoint.launch)
            .unwrap_or_default();
        let mut ctx_labels: Vec<String> = launch::CTX_PRESETS
            .iter()
            .map(|(_, label)| (*label).to_string())
            .collect();
        ctx_labels.push("Custom".into());
        let caches = vec!["f16".to_string(), "q8_0".into(), "q4_0".into()];
        let visions = vec!["Off".to_string(), "CPU".into(), "GPU".into()];
        let reasoning = vec![
            "Off".to_string(),
            "Low".into(),
            "Medium".into(),
            "High".into(),
        ];
        let presets = self
            .selected_endpoint()
            .map(|endpoint| {
                if endpoint.presets.is_empty() {
                    vec!["No presets".into()]
                } else {
                    endpoint
                        .presets
                        .iter()
                        .map(|preset| preset.name.clone())
                        .collect()
                }
            })
            .unwrap_or_else(|| vec!["No presets".into()]);
        let preview = self.command_preview_text();
        let mut column = widget::Column::new()
            .spacing(space)
            .width(Length::Fill)
            .push(labeled(
                "Reasoning",
                dropdown_owned(reasoning, self.reasoning_choice, Message::Reasoning),
            ))
            .push(wrapped_check(
                self.show_reasoning,
                "Show reasoning",
                Message::ShowReasoning,
            ))
            .push(labeled(
                "Temperature",
                text_field(
                    "blank to omit",
                    &self.temperature_text,
                    Message::Temperature,
                ),
            ))
            .push(labeled(
                "Top p",
                text_field("blank to omit", &self.top_p_text, Message::TopP),
            ))
            .push(labeled(
                "Top k",
                text_field("blank to omit", &self.top_k_text, Message::TopK),
            ))
            .push(labeled(
                "Min p",
                text_field("blank to omit", &self.min_p_text, Message::MinP),
            ))
            .push(labeled(
                "Max output tokens",
                text_field("blank to omit", &self.max_tokens_text, Message::MaxTokens),
            ))
            .push(labeled(
                "System prompt override",
                text_field("optional", &self.system_text, Message::SystemPrompt),
            ))
            .push(labeled(
                "Context",
                dropdown_owned(ctx_labels, self.ctx_choice.min(5), Message::Ctx),
            ));
        if let Some(note) = self.command_ctx_note() {
            column = column.push(wrap_line(note));
        }
        if self.ctx_choice >= launch::CTX_PRESETS.len() {
            column = column.push(labeled(
                "Custom context",
                text_field("tokens", &self.ctx_custom, Message::CtxCustom),
            ));
        }
        column = column
            .push(labeled(
                "KV cache K",
                dropdown_owned(caches.clone(), self.cache_k_choice.min(2), Message::CacheK),
            ))
            .push(labeled(
                "KV cache V",
                dropdown_owned(caches, self.cache_v_choice.min(2), Message::CacheV),
            ))
            .push(wrapped_check(
                launch.flash_attn,
                "Flash attention",
                Message::Flash,
            ))
            .push(labeled(
                "GPU layers",
                text_field("99", &self.gpu_text, Message::GpuLayers),
            ))
            .push(labeled(
                "CPU expert offload",
                text_field("name or name=CPU, commas", &self.ot_text, Message::Ot),
            ))
            .push(labeled(
                "Threads",
                text_field("8", &self.threads_text, Message::LaunchThreads),
            ))
            .push(labeled(
                "Parallel slots",
                text_field("1", &self.parallel_text, Message::Parallel),
            ))
            .push(wrapped_check(
                launch.speculative,
                "Speculative decoding",
                Message::Speculative,
            ))
            .push(labeled(
                "Vision projector",
                dropdown_owned(visions, vision_index(&launch.vision), Message::Vision),
            ))
            .push(labeled(
                "Port",
                text_field("8080", &self.port_text, Message::Port),
            ))
            .push(wrap_line("Command preview".into()))
            .push(frame(
                widget::text(preview)
                    .size(12.0)
                    .font(cosmic::font::mono())
                    .width(Length::Fill)
                    .wrapping(Wrapping::WordOrGlyph),
                false,
                false,
            ))
            .push(labeled(
                "Preset",
                dropdown_owned(presets, self.preset_index, Message::Preset),
            ))
            .push(
                widget::button::standard("Load preset")
                    .on_press(Message::LoadPreset)
                    .width(Length::Fill),
            )
            .push(labeled(
                "Preset name",
                text_field("Fast 32K", &self.preset_name, Message::PresetName),
            ))
            .push(
                widget::button::standard("Save preset")
                    .on_press(Message::SavePreset)
                    .width(Length::Fill),
            )
            .push(
                widget::button::suggested("Apply and restart")
                    .on_press(Message::ApplyRestart)
                    .width(Length::Fill),
            );
        column.into()
    }

    fn command_preview_text(&self) -> String {
        let Some(endpoint) = self.selected_endpoint() else {
            return "No endpoint".into();
        };
        if endpoint.launches_over_ssh() {
            if endpoint.remote_command.is_empty() {
                return "Set remote_command for this endpoint.".into();
            }
            let argv = launch::build_command(&endpoint.remote_command, &endpoint.launch);
            return format!(
                "ssh {} -- {}",
                endpoint.ssh_host,
                launch::command_preview(&argv)
            );
        }
        if endpoint.is_remote() || endpoint.id != self.config.server.endpoint {
            return "Launch settings apply to the configured local server.".into();
        }
        let argv = launch::build_command(&self.config.server.command, &endpoint.launch);
        launch::command_preview(&argv)
    }

    fn harness_index(&self) -> usize {
        let Some(id) = self.active_id() else {
            return 0;
        };
        self.config
            .harnesses
            .iter()
            .position(|harness| harness.id == *id)
            .unwrap_or(0)
    }

    fn can_start(&self) -> bool {
        !self.server_owned && !self.external_up && !self.config.server.command.is_empty()
    }

    fn load_threads(&mut self) {
        let path = history::data_dir().join("threads.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(threads) = serde_json::from_str::<Vec<Thread>>(&text) {
                if !threads.is_empty() {
                    let next = threads.iter().map(|thread| thread.id).max().unwrap_or(0) + 1;
                    let clock = threads
                        .iter()
                        .map(|thread| thread.updated)
                        .max()
                        .unwrap_or(1);
                    let newest = threads
                        .iter()
                        .max_by_key(|thread| (thread.updated, thread.id))
                        .map(|thread| thread.id)
                        .unwrap_or(threads[0].id);
                    self.threads = threads;
                    self.next_thread = next;
                    self.clock = clock;
                    self.open_thread_into_view(newest);
                    return;
                }
            }
        }
        let harness = self
            .active_harness()
            .map(|item| item.label.clone())
            .unwrap_or_default();
        self.threads = vec![Thread {
            id: 1,
            title: "New thread".into(),
            harness,
            model: "local".into(),
            reported_model: String::new(),
            endpoint: String::new(),
            updated: 1,
            exchanges: Vec::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            machine: String::new(),
            folder: String::new(),
            archived: false,
            renamed: false,
            origin: "user".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        }];
        self.thread_id = 1;
        self.next_thread = 2;
        self.clock = 1;
    }

    fn open_thread_into_view(&mut self, id: u64) {
        let Some(thread) = self.threads.iter().find(|thread| thread.id == id).cloned() else {
            return;
        };
        self.thread_id = id;
        self.exchanges = thread.exchanges;
        self.reasoning = thread.reasoning;
        self.tools = thread.tools;
        self.reasoning_open = !self.reasoning.is_empty();
        self.live_reply.clear();
        self.apply_thread_choice(&thread.harness, &thread.model, &thread.machine);
    }

    /// The picker follows the thread, so leaving it does not copy another
    /// thread's harness and model onto this row.
    fn apply_thread_choice(&mut self, harness: &str, model: &str, machine: &str) {
        let previous = self.active_id();
        if let Some(index) = self
            .config
            .harnesses
            .iter()
            .position(|item| item.label == harness)
        {
            self.nav_model.activate_position(index as u16);
        }
        let next_machine = if machine == "local" { "" } else { machine };
        let machine_changed = self.machine_id() != next_machine;
        if self.cmd_tx.is_some()
            && (previous != self.active_id()
                || machine_changed
                || (!self.session_machine.is_empty() && self.session_machine != next_machine))
        {
            self.stop_harness();
            self.session_machine.clear();
            if !self.demo {
                self.harness_status = "Idle".into();
            }
        }
        self.set_machine(next_machine);
        if machine_changed {
            self.run_error.clear();
            self.remote_line.clear();
        }
        self.rebuild_choices();
        if let Some(index) = self
            .choice_native
            .iter()
            .position(|item| item.as_deref() == Some(model))
            .or_else(|| {
                self.model_labels
                    .iter()
                    .position(|label| label == model || label.ends_with(&format!(" / {model}")))
            })
        {
            self.model_index = index;
            if let Some(&endpoint) = self.choice_endpoint.get(index) {
                let changed = endpoint != self.endpoint_index;
                self.endpoint_index = endpoint;
                if changed {
                    self.sync_launch_text();
                    self.remote_line.clear();
                }
            }
            self.note_model_status();
        }
        self.sync_launch_text();
    }

    fn open_folder_pick(&mut self) {
        let text = crate::session::default_folder(&self.last_folder, &self.recent_folders)
            .unwrap_or("")
            .to_string();
        self.folder_pick = Some(FolderPick {
            text,
            error: String::new(),
        });
        self.show_overview = false;
    }

    fn confirm_folder(&mut self) -> Task<Message> {
        let Some(text) = self.folder_pick.as_ref().map(|pick| pick.text.clone()) else {
            return cosmic::task::none();
        };
        let path = text.trim().to_string();
        if !crate::session::folder_path_ok(&path) {
            if let Some(pick) = &mut self.folder_pick {
                pick.error = "Pick an absolute folder. Home is not used automatically.".into();
            }
            return cosmic::task::none();
        }
        if self.demo {
            self.create_thread(&path);
            return cosmic::task::none();
        }
        if let Some(machine) = self.selected_machine() {
            let host = machine.ssh.clone();
            let checked = path.clone();
            return cosmic::task::future(async move {
                Message::FolderChecked {
                    path: checked.clone(),
                    result: crate::launch::ssh_dir_exists(&host, &checked).await,
                }
            });
        }
        if !std::path::Path::new(&path).is_dir() {
            if let Some(pick) = &mut self.folder_pick {
                pick.error = "That folder does not exist on this computer.".into();
            }
            return cosmic::task::none();
        }
        self.create_thread(&path);
        cosmic::task::none()
    }

    fn choose_folder(&mut self) -> Task<Message> {
        if self.selected_machine().is_some() || self.demo {
            return self.confirm_folder();
        }
        let start = self
            .folder_pick
            .as_ref()
            .map(|pick| pick.text.clone())
            .unwrap_or_default();
        let argv =
            crate::session::folder_dialog_argv((!start.is_empty()).then_some(start.as_str()));
        cosmic::task::future(async move {
            let mut cmd = tokio::process::Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            match cmd.output().await {
                Ok(output) if output.status.success() => {
                    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if path.is_empty() {
                        Message::FolderDialog(None)
                    } else {
                        Message::FolderDialog(Some(path))
                    }
                }
                _ => Message::FolderDialog(None),
            }
        })
    }

    fn restart_harness(&mut self) -> Task<Message> {
        if self.demo {
            self.set_banner("Demo does not start a harness.");
            return cosmic::task::none();
        }
        let folder = self
            .threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .map(|thread| thread.folder.clone())
            .unwrap_or_default();
        if !crate::session::folder_path_ok(&folder) {
            self.set_banner("Choose a folder for this thread.");
            return cosmic::task::none();
        }
        self.stop_harness();
        let remote = self
            .threads
            .iter()
            .find(|thread| thread.id == self.thread_id)
            .is_some_and(|thread| thread.origin == "remote");
        if remote {
            return match self.start_owned() {
                Ok(task) => task,
                Err(error) => {
                    self.set_banner(&error);
                    cosmic::task::none()
                }
            };
        }
        self.start_harness()
    }

    fn create_thread(&mut self, folder: &str) {
        let folder = folder.trim().to_string();
        self.folder_pick = None;
        self.last_folder = folder.clone();
        crate::session::remember_folder(&mut self.recent_folders, &folder);
        if !self.demo {
            let _ =
                config::write_folders(&self.config_dir, &self.last_folder, &self.recent_folders);
        }
        self.store_active(false);
        self.park_focus();
        self.clock += 1;
        let id = self.next_thread;
        self.next_thread += 1;
        let harness = self
            .active_harness()
            .map(|item| item.label.clone())
            .unwrap_or_default();
        let model = self.selected_model();
        let machine = self.machine_id();
        self.threads.push(Thread {
            id,
            title: "New thread".into(),
            harness,
            model,
            reported_model: String::new(),
            endpoint: String::new(),
            updated: self.clock,
            exchanges: Vec::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            machine,
            folder,
            archived: false,
            renamed: false,
            origin: "user".into(),
            queue: Vec::new(),
            log: Vec::new(),
            log_at: 0,
        });
        self.exchanges.clear();
        self.reasoning.clear();
        self.tools.clear();
        self.live_reply.clear();
        self.thread_id = id;
        self.save_threads();
    }

    fn open_thread(&mut self, id: u64) {
        self.show_overview = false;
        self.folder_pick = None;
        if id == self.thread_id {
            self.thread_menu = None;
            return;
        }
        self.store_active(false);
        self.park_focus();
        self.thread_menu = None;
        self.delete_confirm = None;
        self.rename_for = None;
        self.open_thread_into_view(id);
        self.unpark(id);
        self.save_threads();
    }

    fn store_active(&mut self, bump: bool) {
        if bump {
            self.clock += 1;
        }
        let updated = self.clock;
        let harness = self
            .active_harness()
            .map(|item| item.label.clone())
            .unwrap_or_default();
        let model = self.selected_model();
        let machine = self.machine_id();
        let title = thread_title(&self.exchanges);
        let exchanges = self.exchanges.clone();
        let reasoning = self.reasoning.clone();
        let tools = self.tools.clone();
        if let Some(thread) = self
            .threads
            .iter_mut()
            .find(|thread| thread.id == self.thread_id)
        {
            if !harness.is_empty() {
                thread.harness = harness;
            }
            if thread.origin != "remote" && !model.is_empty() {
                thread.model = model;
            }
            thread.machine = machine;
            if !thread.renamed {
                thread.title = title;
            }
            thread.exchanges = exchanges;
            thread.reasoning = reasoning;
            thread.tools = tools;
            if bump {
                thread.updated = updated;
            }
        }
    }

    fn touch_thread_meta(&mut self) {
        self.store_active(false);
        self.save_threads();
    }

    fn stop_live_harness(&mut self) {
        if self.cmd_tx.is_some() || self.turn_active {
            self.stop_harness();
            self.session_machine.clear();
            self.turn_active = false;
            if !self.demo {
                self.harness_status = "Idle".into();
            }
        }
    }

    fn archive_thread(&mut self, id: u64) {
        if id == self.thread_id {
            self.stop_live_harness();
            self.store_active(false);
        } else {
            self.stop_parked(id);
            self.parked.remove(&id);
        }
        if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) {
            thread.archived = true;
        }
        self.thread_menu = None;
        self.delete_confirm = None;
        self.rename_for = None;
        if self.thread_id == id {
            self.open_another_open_thread();
        }
        self.save_threads();
    }

    fn unarchive_thread(&mut self, id: u64) {
        self.clock += 1;
        let updated = self.clock;
        if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) {
            thread.archived = false;
            thread.updated = updated;
        }
        self.thread_menu = None;
        self.save_threads();
    }

    fn delete_thread(&mut self, id: u64) {
        let current = id == self.thread_id;
        if current {
            self.stop_live_harness();
        } else {
            self.stop_parked(id);
            self.parked.remove(&id);
        }
        self.threads.retain(|thread| thread.id != id);
        self.thread_menu = None;
        self.delete_confirm = None;
        self.rename_for = None;
        if current || self.threads.iter().all(|thread| thread.archived) {
            self.open_another_open_thread();
        }
        self.save_threads();
    }

    fn commit_rename(&mut self) {
        let Some(id) = self.rename_for.take() else {
            return;
        };
        let title = self.rename_text.trim().to_string();
        if title.is_empty() {
            return;
        }
        if let Some(thread) = self.threads.iter_mut().find(|thread| thread.id == id) {
            thread.title = title;
            thread.renamed = true;
        }
        self.thread_menu = None;
        self.save_threads();
    }

    fn open_another_open_thread(&mut self) {
        let next = self
            .threads
            .iter()
            .filter(|thread| !thread.archived)
            .max_by_key(|thread| (thread.updated, thread.id))
            .map(|thread| thread.id);
        if let Some(id) = next {
            self.open_thread(id);
        } else {
            self.clock += 1;
            let id = self.next_thread;
            self.next_thread += 1;
            let harness = self
                .active_harness()
                .map(|item| item.label.clone())
                .unwrap_or_default();
            self.threads.push(Thread {
                id,
                title: "New thread".into(),
                harness,
                model: self.selected_model(),
                reported_model: String::new(),
                endpoint: String::new(),
                updated: self.clock,
                exchanges: Vec::new(),
                reasoning: String::new(),
                tools: Vec::new(),
                machine: self.machine_id(),
                folder: self.last_folder.clone(),
                archived: false,
                renamed: false,
                origin: "user".into(),
                queue: Vec::new(),
                log: Vec::new(),
                log_at: 0,
            });
            self.exchanges.clear();
            self.reasoning.clear();
            self.tools.clear();
            self.live_reply.clear();
            self.thread_id = id;
            self.show_archived = false;
        }
    }

    fn refresh_native_models(&self) -> Task<Message> {
        if self.demo {
            return cosmic::task::none();
        }
        let Some(harness) = self.active_harness() else {
            return cosmic::task::none();
        };
        if !harness.accepts_native() {
            return cosmic::task::none();
        }
        if self
            .native_models
            .get(&harness.id)
            .is_some_and(|models| !models.is_empty())
        {
            return cosmic::task::none();
        }
        let Some(binary) = harness.command.first().cloned() else {
            return cosmic::task::none();
        };
        let name = std::path::Path::new(&binary)
            .file_name()
            .and_then(|item| item.to_str())
            .unwrap_or("");
        if name != "opencode" {
            return cosmic::task::none();
        }
        let id = harness.id.clone();
        cosmic::task::future(async move {
            let models = match crate::models::probe_native_models(&[binary]).await {
                Ok(models) => models
                    .into_iter()
                    .map(|model| (model.clone(), model))
                    .collect(),
                Err(_) => Vec::new(),
            };
            Message::NativeListed { id, models }
        })
    }

    fn remember_thread(&mut self, bump: bool) {
        self.store_active(bump);
        self.save_threads();
    }

    fn save_threads(&mut self) {
        if self.demo {
            return;
        }
        let path = history::data_dir().join("threads.json");
        if let Some(parent) = path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                self.set_banner(format!("Could not store threads: {err}"));
                return;
            }
        }
        match serde_json::to_string_pretty(&self.threads) {
            Ok(text) => {
                if let Err(err) = std::fs::write(path, text) {
                    self.set_banner(format!("Could not store threads: {err}"));
                }
            }
            Err(err) => self.set_banner(format!("Could not store threads: {err}")),
        }
    }

    fn push_choice(
        &mut self,
        label: String,
        endpoint: usize,
        model: usize,
        native: Option<String>,
        header: bool,
    ) {
        self.model_labels.push(label);
        self.choice_endpoint.push(endpoint);
        self.choice_model.push(model);
        self.choice_native.push(native);
        self.choice_header.push(header);
    }

    fn rebuild_choices(&mut self) {
        let previous = if self.choice_model.is_empty() {
            self.model_labels
                .first()
                .cloned()
                .unwrap_or_else(|| "local".into())
        } else {
            self.selected_model()
        };
        let previous_endpoint = self.endpoint_index;
        self.model_labels.clear();
        self.choice_endpoint.clear();
        self.choice_model.clear();
        self.choice_native.clear();
        self.choice_header.clear();
        let mode = self
            .active_harness()
            .map(|harness| harness.model_mode())
            .unwrap_or(config::ModelMode::Endpoints);
        let mut matched = false;
        if matches!(mode, config::ModelMode::Endpoints | config::ModelMode::Both) {
            let listed = self.models_by_endpoint.clone();
            let labels = self.endpoint_labels.clone();
            let mut any = false;
            for (endpoint_index, models) in listed.iter().enumerate() {
                if !self.endpoint_offered(endpoint_index) {
                    continue;
                }
                if !any {
                    self.push_choice("Lumen endpoints".into(), 0, 0, None, true);
                    any = true;
                }
                let label = labels
                    .get(endpoint_index)
                    .map(|item| item.as_str())
                    .unwrap_or("Endpoint");
                for (model_index, model) in models.iter().enumerate() {
                    if !matched && previous_endpoint == endpoint_index && model == &previous {
                        self.model_index = self.model_labels.len();
                        matched = true;
                    }
                    self.push_choice(
                        format!("{label} / {model}"),
                        endpoint_index,
                        model_index,
                        None,
                        false,
                    );
                }
            }
        }
        if matches!(mode, config::ModelMode::Native | config::ModelMode::Both) {
            let harness_id = self.active_id().unwrap_or_default();
            let harness_label = self
                .active_harness()
                .map(|harness| harness.label.clone())
                .unwrap_or_else(|| "Harness".into());
            let native = self
                .native_models
                .get(&harness_id)
                .cloned()
                .unwrap_or_default();
            if !native.is_empty() {
                self.push_choice(format!("{harness_label} models"), 0, 0, None, true);
                for (id, name) in native {
                    if !matched && (id == previous || name == previous) {
                        self.model_index = self.model_labels.len();
                        matched = true;
                    }
                    let label = if name.is_empty() || name == id {
                        id.clone()
                    } else {
                        format!("{name} ({id})")
                    };
                    self.push_choice(label, 0, 0, Some(id), false);
                }
            }
        }
        if self.model_labels.is_empty() {
            self.push_choice("local".into(), 0, 0, None, false);
        }
        if !matched {
            self.model_index = self
                .choice_header
                .iter()
                .position(|header| !header)
                .unwrap_or(0);
        }
        if self.model_index >= self.model_labels.len()
            || self
                .choice_header
                .get(self.model_index)
                .copied()
                .unwrap_or(false)
        {
            self.model_index = self
                .choice_header
                .iter()
                .position(|header| !header)
                .unwrap_or(0);
        }
        let native = self
            .choice_native
            .get(self.model_index)
            .and_then(|item| item.as_ref())
            .is_some();
        if !native {
            if let Some(&endpoint) = self.choice_endpoint.get(self.model_index) {
                if !self
                    .choice_header
                    .get(self.model_index)
                    .copied()
                    .unwrap_or(false)
                {
                    self.endpoint_index = endpoint;
                }
            }
        }
        self.note_model_status();
    }

    fn clear_reported(&mut self) {
        if let Some(thread) = self
            .threads
            .iter_mut()
            .find(|thread| thread.id == self.thread_id)
        {
            thread.reported_model.clear();
        }
    }

    fn note_model_status(&mut self) {
        if self
            .choice_native
            .get(self.model_index)
            .and_then(|item| item.as_ref())
            .is_some()
        {
            self.key_line.clear();
            return;
        }
        self.key_line = self
            .selected_endpoint()
            .and_then(|endpoint| config::key_line(&endpoint))
            .unwrap_or_default()
            .to_string();
    }

    fn apply_model_lists(
        &mut self,
        lists: Vec<(usize, Result<Vec<String>, String>)>,
    ) -> Task<Message> {
        self.models_inflight = false;
        let selected = self.endpoint_index;
        let mut selected_error = None;
        for (index, result) in lists {
            match result {
                Ok(models) => self.set_models_for(index, models),
                Err(err) => {
                    let remote = self
                        .config
                        .endpoints
                        .get(index)
                        .is_some_and(|endpoint| endpoint.launches_over_ssh());
                    let err = if remote {
                        REMOTE_UNREACHABLE.to_string()
                    } else {
                        err
                    };
                    if remote {
                        self.remote_line = err.clone();
                    }
                    if index == selected {
                        selected_error = Some(err);
                    }
                }
            }
        }
        if let Some(err) = selected_error {
            self.models_failed = true;
            if !self.models_dismissed {
                self.models_error = err;
                self.models_error_expanded = false;
            }
        } else {
            self.models_failed = false;
            self.models_error.clear();
        }
        cosmic::task::none()
    }

    fn current_request(&self) -> RequestParams {
        RequestParams {
            reasoning: match self.reasoning_choice {
                1 => "low",
                2 => "medium",
                3 => "high",
                _ => "off",
            }
            .into(),
            show_reasoning: self.show_reasoning,
            temperature: parse_opt_f32(&self.temperature_text),
            top_p: parse_opt_f32(&self.top_p_text),
            top_k: parse_opt_u32(&self.top_k_text),
            min_p: parse_opt_f32(&self.min_p_text),
            max_tokens: parse_opt_u32(&self.max_tokens_text),
            system_prompt: self.system_text.clone(),
        }
    }

    fn launch_argv(&self) -> Vec<String> {
        let Some(endpoint) = self.selected_endpoint() else {
            return Vec::new();
        };
        if endpoint.launches_over_ssh() {
            return endpoint.remote_command;
        }
        if endpoint.id == self.config.server.endpoint {
            return self.config.server.command.clone();
        }
        Vec::new()
    }

    fn adopt_command_defaults(&mut self) {
        let parsed = launch::parse_command_settings(&self.launch_argv());
        let index = self.endpoint_index;
        if let Some(endpoint) = self.config.endpoints.get_mut(index) {
            launch::adopt_command(&mut endpoint.launch, &parsed);
        }
    }

    fn command_ctx_note(&self) -> Option<String> {
        let parsed = launch::parse_command_settings(&self.launch_argv());
        let form = self.selected_endpoint()?.launch.ctx;
        launch::ctx_difference(form, parsed.ctx)
    }

    fn sync_launch_text(&mut self) {
        self.adopt_command_defaults();
        let launch = self
            .selected_endpoint()
            .map(|endpoint| endpoint.launch)
            .unwrap_or_default();
        self.ctx_choice = launch::CTX_PRESETS
            .iter()
            .position(|(size, _)| *size == launch.ctx)
            .unwrap_or(launch::CTX_PRESETS.len());
        self.ctx_custom = launch.ctx.to_string();
        self.cache_k_choice = cache_index(&launch.cache_k);
        self.cache_v_choice = cache_index(&launch.cache_v);
        self.gpu_text = launch.gpu_layers.to_string();
        self.ot_text = launch.ot.join(", ");
        self.threads_text = launch.threads.to_string();
        self.parallel_text = launch.parallel.to_string();
        self.port_text = launch.port.to_string();
        self.preset_index = 0;
    }

    fn commit_launch_text(&mut self) {
        let ctx = if self.ctx_choice < launch::CTX_PRESETS.len() {
            launch::CTX_PRESETS[self.ctx_choice].0
        } else {
            self.ctx_custom.trim().parse().unwrap_or(32768)
        };
        let cache_k = cache_name(self.cache_k_choice).to_string();
        let cache_v = cache_name(self.cache_v_choice).to_string();
        let gpu_layers = self.gpu_text.trim().parse().unwrap_or(99);
        let threads = self.threads_text.trim().parse().unwrap_or(8);
        let parallel = self.parallel_text.trim().parse().unwrap_or(1);
        let port = self.port_text.trim().parse().unwrap_or(8080);
        let ot = launch::parse_ot_list(&self.ot_text);
        self.edit_launch(|launch| {
            launch.ctx = ctx;
            launch.cache_k = cache_k;
            launch.cache_v = cache_v;
            launch.gpu_layers = gpu_layers;
            launch.threads = threads;
            launch.parallel = parallel;
            launch.port = port;
            launch.ot = ot;
        });
    }

    fn edit_launch(&mut self, edit: impl FnOnce(&mut LaunchSettings)) {
        let index = self.endpoint_index;
        if let Some(endpoint) = self.config.endpoints.get_mut(index) {
            edit(&mut endpoint.launch);
        }
        self.restart_armed = false;
    }

    fn load_preset(&mut self) {
        let Some(preset) = self
            .selected_endpoint()
            .and_then(|endpoint| endpoint.presets.get(self.preset_index).cloned())
        else {
            self.set_banner("This endpoint has no presets.");
            return;
        };
        let name = preset.name.clone();
        self.edit_launch(|launch| *launch = preset.settings);
        self.sync_launch_text();
        self.preset_name = name;
    }

    fn save_preset(&mut self) {
        if self.demo {
            self.set_banner("Demo does not write the config file.");
            return;
        }
        let name = self.preset_name.trim().to_string();
        if name.is_empty() {
            self.set_banner("Name the preset before saving.");
            return;
        }
        self.commit_launch_text();
        let settings = self
            .selected_endpoint()
            .map(|endpoint| endpoint.launch)
            .unwrap_or_default();
        let index = self.endpoint_index;
        if let Some(endpoint) = self.config.endpoints.get_mut(index) {
            if let Some(existing) = endpoint
                .presets
                .iter_mut()
                .find(|preset| preset.name == name)
            {
                existing.settings = settings;
            } else {
                endpoint.presets.push(Preset {
                    name: name.clone(),
                    settings,
                });
                self.preset_index = endpoint.presets.len() - 1;
            }
        }
        match config::save(&self.config_dir, &self.config) {
            Ok(()) => self.set_banner(format!("Saved preset {name}.")),
            Err(err) => self.set_banner(err),
        }
    }

    fn apply_restart(&mut self) -> Task<Message> {
        if self.demo {
            self.set_banner("Demo does not launch a server.");
            return cosmic::task::none();
        }
        self.commit_launch_text();
        if self.turn_active && !self.restart_armed {
            self.restart_armed = true;
            self.set_banner(
                "A run is active. Press Apply and restart again to stop the server and relaunch.",
            );
            return cosmic::task::none();
        }
        self.restart_armed = false;
        let Some(endpoint) = self.selected_endpoint() else {
            self.set_banner("Add an endpoint to the config file.");
            return cosmic::task::none();
        };
        if endpoint.launches_over_ssh() {
            return self.remote_cycle(&endpoint, true);
        }
        if endpoint.id != self.config.server.endpoint {
            self.set_banner(
                "Launch settings restart the local server named in the config. Select that endpoint, or set ssh_host for a remote one.",
            );
            return cosmic::task::none();
        }
        if self.external_up && !self.server_owned {
            self.set_banner(
                "The local server is already running outside Lumen. Stop it, then Apply and restart.",
            );
            return cosmic::task::none();
        }
        let argv = launch::build_command(&self.config.server.command, &endpoint.launch);
        if argv.iter().any(|part| part.contains("/path/to/")) {
            self.set_banner("Replace /path/to/model.gguf in the server command before starting.");
            return cosmic::task::none();
        }
        if self.server_owned {
            self.relaunch = Some(argv);
            self.spawn_stop()
        } else {
            self.spawn_built(argv)
        }
    }

    fn spawn_built(&mut self, argv: Vec<String>) -> Task<Message> {
        match server::spawn_server(&argv, &config::resolve_work_dir(&self.config)) {
            Ok(child) => {
                self.server = Some(child);
                self.server_owned = true;
                self.server_status = "starting".into();
                self.clear_banner();
            }
            Err(err) => self.set_banner(err),
        }
        cosmic::task::none()
    }

    fn stop_selected(&mut self) -> Task<Message> {
        if let Some(endpoint) = self.selected_endpoint() {
            if endpoint.launches_over_ssh() {
                return self.remote_stop(&endpoint);
            }
        }
        self.spawn_stop()
    }

    fn remote_cycle(&mut self, endpoint: &EndpointConfig, stop_first: bool) -> Task<Message> {
        if endpoint.ssh_host.is_empty() || endpoint.remote_command.is_empty() {
            self.set_banner(
                "Set ssh_host and remote_command for this endpoint before starting it.",
            );
            return cosmic::task::none();
        }
        let host = endpoint.ssh_host.clone();
        let remote = endpoint.remote_command.clone();
        let built = launch::build_command(&remote, &endpoint.launch);
        let stop = if stop_first {
            launch::ssh_stop(&host, &remote).ok()
        } else {
            None
        };
        let start = match launch::ssh_start(&host, &built) {
            Ok(argv) => argv,
            Err(err) => {
                self.set_banner(err);
                return cosmic::task::none();
            }
        };
        self.server_status = "starting".into();
        self.clear_banner();
        cosmic::task::future(async move {
            if let Some(stop) = stop {
                let _ = run_argv(stop).await;
            }
            Message::RemoteDone {
                started: true,
                result: run_argv(start).await,
            }
        })
    }

    fn remote_stop(&mut self, endpoint: &EndpointConfig) -> Task<Message> {
        let stop = match launch::ssh_stop(&endpoint.ssh_host, &endpoint.remote_command) {
            Ok(argv) => argv,
            Err(err) => {
                self.set_banner(err);
                return cosmic::task::none();
            }
        };
        cosmic::task::future(async move {
            match run_argv(stop).await {
                Ok(()) => Message::RemoteDone {
                    started: false,
                    result: Ok(()),
                },
                Err(err) if err.contains("exit status: 1") => Message::RemoteDone {
                    started: false,
                    result: Ok(()),
                },
                Err(err) => Message::RemoteDone {
                    started: false,
                    result: Err(err),
                },
            }
        })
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
        for (index, exchange) in self.exchanges.iter().enumerate() {
            children.push(user_bubble(
                &exchange.harness,
                &exchange.user,
                &exchange.origin,
            ));
            if !exchange.assistant.is_empty() {
                children.push(markdown_view(&exchange.assistant));
            }
            if !exchange.notice.is_empty() {
                children.push(wrap_line(exchange.notice.clone()));
            }
            if !exchange.usage.is_empty() {
                children.push(wrap_line(exchange.usage.clone()));
            }
            if !exchange.error.is_empty() || !exchange.stderr.is_empty() {
                children.push(error_block(
                    &exchange.error,
                    &exchange.stderr,
                    exchange.stderr_open,
                    Message::ToggleStderr(index),
                ));
            }
        }
        if let Some(user) = &self.pending_user {
            children.push(user_bubble(
                &self.pending_harness,
                user,
                &self.pending_origin,
            ));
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
            let (cap, _) = panel_caps(self.logical_size().1);
            let lines = body.lines().filter(|line| !line.is_empty()).count().max(1);
            let height = ((lines as f32) * 22.0 + 8.0).clamp(40.0, cap);
            column = column.push(frame(
                widget::scrollable(
                    widget::container(
                        widget::text::body(body)
                            .width(Length::Fill)
                            .wrapping(Wrapping::WordOrGlyph),
                    )
                    .padding([0.0, 16.0, 0.0, 0.0])
                    .width(Length::Fill),
                )
                .height(Length::Fixed(height))
                .width(Length::Fill),
                false,
                false,
            ));
        }
        column.into()
    }

    fn tool_log(&self) -> Element<'_, Message> {
        let (_, cap) = panel_caps(self.logical_size().1);
        if cap < 56.0 {
            let summary = match self.tools.last() {
                Some(row) => format!("Tools · {} · {}", row.name, row.status),
                None => "Tools · none".into(),
            };
            return one_line(summary);
        }
        let narrow = self.logical_size().0 < 900.0;
        let name_width = if narrow { 96.0 } else { 160.0 };
        let status_width = if narrow { 88.0 } else { 110.0 };
        let time_width = if narrow { 64.0 } else { 80.0 };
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
                            .width(Length::Fixed(name_width))
                            .font(iced::Font::MONOSPACE)
                            .wrapping(Wrapping::None)
                            .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
                    )
                    .push(
                        widget::text::caption(summary)
                            .width(Length::Fill)
                            .font(iced::Font::MONOSPACE)
                            .wrapping(Wrapping::None)
                            .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
                    )
                    .push(
                        widget::text::caption(row.status.clone())
                            .width(Length::Fixed(status_width))
                            .wrapping(Wrapping::None),
                    )
                    .push(
                        widget::text::caption(time)
                            .width(Length::Fixed(time_width))
                            .wrapping(Wrapping::None),
                    )
                    .into(),
            );
        }
        let rows = self.tools.len().max(1).min(4);
        let height = (32.0 + rows as f32 * 28.0).clamp(48.0, cap);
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
            row = row.push(
                widget::text::caption(format!("Permission: {}", permission.title))
                    .width(Length::Fill)
                    .wrapping(Wrapping::None)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1))),
            );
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

fn user_bubble<'a>(harness: &'a str, text: &'a str, origin: &'a str) -> Element<'a, Message> {
    let mut column = widget::Column::new()
        .spacing(2)
        .push(widget::text::caption(harness));
    if origin == "remote" {
        column = column.push(remote_mark());
    }
    column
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

fn dropdown_owned<'a>(
    labels: Vec<String>,
    index: usize,
    on_select: fn(usize) -> Message,
) -> Element<'a, Message> {
    if labels.is_empty() {
        return widget::text::caption("none").into();
    }
    let index = index.min(labels.len() - 1);
    widget::dropdown(labels, Some(index), on_select)
        .width(Length::Fill)
        .into()
}

#[derive(Clone, Copy)]
enum Presence {
    Connected,
    Idle,
    Error,
}

fn one_status_line(error: &str, key: &str) -> String {
    let error = error.lines().next().unwrap_or(error).trim();
    if key.is_empty() {
        error.to_string()
    } else {
        format!("{error} · {key}")
    }
}

fn status_dot<'a>(kind: Presence) -> Element<'a, Message> {
    widget::container(widget::Space::new().width(8).height(8))
        .width(Length::Fixed(8.0))
        .height(Length::Fixed(8.0))
        .class(cosmic::theme::style::Container::custom(move |theme| {
            let palette = theme.cosmic();
            let color = match kind {
                Presence::Connected => palette.success_color(),
                Presence::Idle => palette.palette.neutral_5,
                Presence::Error => palette.destructive_color(),
            };
            cosmic::widget::container::Style {
                background: Some(cosmic::iced::Background::Color(color.into())),
                border: cosmic::iced::Border {
                    radius: 4.0.into(),
                    ..cosmic::iced::Border::default()
                },
                ..cosmic::widget::container::Style::default()
            }
        }))
        .into()
}

/// The row under a thread title. The model is included only after the harness
/// reports one. The selection in the Agent card is not copied here.
fn thread_caption(harness: &str, reported: &str, place: &str) -> String {
    let harness = if harness.is_empty() {
        "No harness"
    } else {
        harness
    };
    match (reported.is_empty(), place.is_empty()) {
        (true, true) => harness.to_string(),
        (true, false) => format!("{harness} · {place}"),
        (false, true) => format!("{harness} · {reported}"),
        (false, false) => format!("{harness} · {reported} · {place}"),
    }
}

fn one_line(text: String) -> Element<'static, Message> {
    widget::text::caption(text)
        .width(Length::Fill)
        .wrapping(Wrapping::None)
        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
        .into()
}

fn labeled<'a>(label: &'a str, control: Element<'a, Message>) -> Element<'a, Message> {
    widget::Column::new()
        .spacing(2)
        .width(Length::Fill)
        .push(
            widget::text::caption(label)
                .width(Length::Fill)
                .wrapping(Wrapping::WordOrGlyph),
        )
        .push(control)
        .into()
}

/// Right padding that stays clear of the vertical scrollbar.
const SCROLL_GUTTER: f32 = 20.0;
/// Shared frame: small corners, one padding step, one gap step.
const FRAME_RADIUS: f32 = 8.0;
const FRAME_PAD: f32 = 12.0;
const FRAME_GAP: f32 = 8.0;

fn status_word(status: crate::session::RunStatus) -> &'static str {
    match status {
        crate::session::RunStatus::Running => "running",
        crate::session::RunStatus::Waiting => "waiting",
        crate::session::RunStatus::Idle => "idle",
        crate::session::RunStatus::Exited => "exited",
        crate::session::RunStatus::Error => "error",
    }
}

fn overview_columns(width: f32) -> usize {
    if width >= 1500.0 {
        3
    } else if width >= 900.0 {
        2
    } else {
        1
    }
}

fn remote_mark<'a>() -> Element<'a, Message> {
    widget::text::caption("remote").into()
}

fn frame<'a>(
    content: impl Into<Element<'a, Message>>,
    selected: bool,
    attention: bool,
) -> Element<'a, Message> {
    widget::container(content)
        .padding(FRAME_PAD)
        .width(Length::Fill)
        .class(cosmic::theme::style::Container::custom(move |theme| {
            let component = &theme.current_container().component;
            let fill = if selected {
                theme.cosmic().primary(theme.transparent).component.base
            } else {
                component.base
            };
            let accent = selected || attention;
            cosmic::widget::container::Style {
                icon_color: Some(component.on.into()),
                text_color: Some(component.on.into()),
                background: Some(cosmic::iced::Background::Color(fill.into())),
                border: cosmic::iced::Border {
                    color: if accent {
                        theme.cosmic().accent.base.into()
                    } else {
                        component.divider.into()
                    },
                    width: 1.0,
                    radius: FRAME_RADIUS.into(),
                },
                ..cosmic::widget::container::Style::default()
            }
        }))
        .into()
}

fn card_style(
    theme: &cosmic::Theme,
    selected: bool,
    attention: bool,
    hover: bool,
) -> cosmic::widget::button::Style {
    let component = &theme.current_container().component;
    let fill = if selected {
        theme.cosmic().primary(theme.transparent).component.base
    } else if hover {
        component.hover
    } else {
        component.base
    };
    let accent = selected || attention;
    let mut style = cosmic::widget::button::Style::new();
    style.background = Some(cosmic::iced::Background::Color(fill.into()));
    style.border_radius = FRAME_RADIUS.into();
    style.border_width = 1.0;
    style.border_color = if accent {
        theme.cosmic().accent.base.into()
    } else {
        component.divider.into()
    };
    style.text_color = Some(component.on.into());
    style
}

fn card_button<'a>(
    content: impl Into<Element<'a, Message>>,
    message: Message,
    selected: bool,
    attention: bool,
) -> Element<'a, Message> {
    widget::button::custom(content)
        .padding(FRAME_PAD)
        .width(Length::Fill)
        .on_press(message)
        .class(cosmic::theme::Button::Custom {
            active: Box::new(move |_focused, theme| card_style(theme, selected, attention, false)),
            disabled: Box::new(move |theme| card_style(theme, selected, attention, false)),
            hovered: Box::new(move |_focused, theme| card_style(theme, selected, attention, true)),
            pressed: Box::new(move |_focused, theme| card_style(theme, selected, attention, true)),
        })
        .into()
}

fn ellipsis<'a>(
    text: impl Into<std::borrow::Cow<'a, str>> + 'a,
    body: bool,
) -> Element<'a, Message> {
    let text = if body {
        widget::text::body(text)
    } else {
        widget::text::caption(text)
    };
    text.width(Length::Fill)
        .wrapping(Wrapping::None)
        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
        .into()
}

fn muted_text(theme: &cosmic::Theme) -> cosmic::iced::widget::text::Style {
    let mut color = theme.current_container().component.on;
    color.alpha *= 0.65;
    cosmic::iced::widget::text::Style {
        color: Some(color.into()),
        ..cosmic::iced::widget::text::Style::default()
    }
}

fn muted_mono<'a>(text: impl Into<std::borrow::Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::text(text)
        .size(12.0)
        .font(cosmic::font::mono())
        .width(Length::Fill)
        .wrapping(Wrapping::WordOrGlyph)
        .class(cosmic::theme::style::Text::Custom(muted_text))
        .into()
}

fn pane_scroll<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::scrollable(
        widget::container(content)
            .padding([0.0, SCROLL_GUTTER, 8.0, 2.0])
            .width(Length::Fill),
    )
    .height(Length::Fill)
    .width(Length::Fill)
    .into()
}

fn wrap_line(text: String) -> Element<'static, Message> {
    widget::text::caption(text)
        .width(Length::Fill)
        .wrapping(Wrapping::WordOrGlyph)
        .into()
}

fn wrapped_check<'a>(
    checked: bool,
    label: &'a str,
    on_toggle: fn(bool) -> Message,
) -> Element<'a, Message> {
    widget::checkbox(checked)
        .label(label)
        .width(Length::Fill)
        .text_wrapping(Wrapping::WordOrGlyph)
        .on_toggle(on_toggle)
        .into()
}

fn text_field<'a>(
    placeholder: &'a str,
    value: &'a str,
    on_input: fn(String) -> Message,
) -> Element<'a, Message> {
    widget::text_input(placeholder, value)
        .on_input(on_input)
        .width(Length::Fill)
        .into()
}

/// Three columns fit at 1280. Below this, one pane at a time.
const COLUMN_BREAK: f32 = 1100.0;

fn wide_columns(width: f32) -> bool {
    width >= COLUMN_BREAK
}

fn newest_first(updated: &[u64]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..updated.len()).collect();
    order.sort_by(|left, right| updated[*right].cmp(&updated[*left]).then(right.cmp(left)));
    order
}

fn thread_title(exchanges: &[Exchange]) -> String {
    let Some(text) = exchanges
        .iter()
        .find(|exchange| !exchange.user.trim().is_empty())
        .map(|exchange| exchange.user.trim())
    else {
        return "New thread".into();
    };
    let line = text.lines().next().unwrap_or(text);
    let count = line.chars().count();
    if count > 72 {
        let cut: String = line.chars().take(72).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

const CACHES: [&str; 3] = ["f16", "q8_0", "q4_0"];

fn cache_name(index: usize) -> &'static str {
    CACHES.get(index).copied().unwrap_or("q8_0")
}

fn cache_index(name: &str) -> usize {
    CACHES.iter().position(|item| *item == name).unwrap_or(1)
}

fn vision_index(name: &str) -> usize {
    match name {
        "cpu" => 1,
        "gpu" => 2,
        _ => 0,
    }
}

fn parse_opt_f32(text: &str) -> Option<f32> {
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        text.parse().ok()
    }
}

fn parse_opt_u32(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        text.parse().ok()
    }
}

fn remote_failure(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("timed out")
        || lower.contains("could not resolve")
        || lower.contains("connection refused")
        || lower.contains("no route")
        || lower.contains("network is unreachable")
        || lower.contains("connection closed")
    {
        REMOTE_UNREACHABLE.to_string()
    } else {
        err.to_string()
    }
}

async fn run_argv(argv: Vec<String>) -> Result<(), String> {
    let Some(program) = argv.first() else {
        return Err("empty command".into());
    };
    let output = tokio::process::Command::new(program)
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                format!("{program} is not available")
            } else {
                err.to_string()
            }
        })?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = crate::redact::redact(stderr.trim());
        if stderr.is_empty() {
            Err(format!(
                "exit status: {}",
                output.status.code().unwrap_or(1)
            ))
        } else {
            Err(stderr)
        }
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn should_retry_models(health_ok: bool, failed: bool, inflight: bool, demo: bool) -> bool {
    health_ok && failed && !inflight && !demo
}

/// Maximum heights for the reasoning body and the tool log.
fn panel_caps(window_height: f32) -> (f32, f32) {
    if window_height <= 640.0 {
        (48.0, 40.0)
    } else if window_height <= 800.0 {
        (80.0, 64.0)
    } else {
        (160.0, 120.0)
    }
}

fn error_block<'a>(
    error: &'a str,
    stderr: &'a str,
    open: bool,
    toggle: Message,
) -> Element<'a, Message> {
    let mut column = widget::Column::new()
        .spacing(cosmic::theme::spacing().space_xxs)
        .width(Length::Fill);
    if !error.is_empty() {
        column = column.push(frame(
            widget::text::body(error)
                .width(Length::Fill)
                .wrapping(Wrapping::WordOrGlyph),
            false,
            true,
        ));
    }
    if !stderr.is_empty() {
        let label = if open {
            "Hide harness output"
        } else {
            "Show harness output"
        };
        column = column.push(widget::button::standard(label).on_press(toggle));
        if open {
            column = column.push(frame(
                widget::scrollable(
                    widget::container(
                        widget::text(stderr)
                            .size(12.0)
                            .font(cosmic::font::mono())
                            .width(Length::Fill)
                            .wrapping(Wrapping::WordOrGlyph),
                    )
                    .padding([0.0, 16.0, 0.0, 0.0])
                    .width(Length::Fill),
                )
                .height(Length::Fixed(120.0))
                .width(Length::Fill),
                false,
                false,
            ));
        }
    }
    column.into()
}

fn notice_banner<'a>(
    text: &'a str,
    expanded: bool,
    toggle: Message,
    dismiss: Message,
) -> Element<'a, Message> {
    let line = widget::text::caption(text)
        .width(Length::Fill)
        .wrapping(if expanded {
            Wrapping::Word
        } else {
            Wrapping::None
        })
        .ellipsize(if expanded {
            Ellipsize::None
        } else {
            Ellipsize::End(EllipsizeHeightLimit::Lines(1))
        });
    let body: Element<'a, Message> = if expanded {
        widget::mouse_area(line).on_press(toggle).into()
    } else {
        widget::tooltip::tooltip(
            widget::mouse_area(line).on_press(toggle),
            widget::text::caption(text),
            widget::tooltip::Position::Bottom,
        )
        .into()
    };
    frame(
        widget::Row::new()
            .spacing(FRAME_GAP)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .push(body)
            .push(widget::button::text("Dismiss").on_press(dismiss)),
        false,
        false,
    )
}

fn code_block<'a>(code: String) -> Element<'a, Message> {
    frame(
        widget::text(code)
            .size(12.0)
            .font(cosmic::font::mono())
            .width(Length::Fill)
            .wrapping(Wrapping::WordOrGlyph),
        false,
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        newest_first, overview_columns, panel_caps, should_retry_models, thread_caption,
        thread_title, wide_columns, Exchange,
    };

    #[test]
    fn thread_label_shows_only_a_reported_model() {
        assert_eq!(thread_caption("OpenCode", "", ""), "OpenCode");
        assert_eq!(
            thread_caption("OpenCode", "opencode/big-pickle", ""),
            "OpenCode · opencode/big-pickle"
        );
        assert!(!thread_caption("OpenCode", "", "GPU box").contains("grok-4"));
    }

    #[test]
    fn overview_uses_two_columns_at_1280_and_three_at_1600() {
        assert_eq!(overview_columns(1280.0), 2);
        assert_eq!(overview_columns(1600.0), 3);
        assert_eq!(overview_columns(800.0), 1);
    }

    #[test]
    fn three_columns_at_1280_and_one_pane_when_narrow() {
        assert!(wide_columns(1280.0));
        assert!(wide_columns(1100.0));
        assert!(!wide_columns(1099.0));
        assert!(!wide_columns(640.0));
        assert!(!wide_columns(480.0));
    }

    #[test]
    fn threads_list_newest_first() {
        assert_eq!(newest_first(&[1, 5, 3]), vec![1, 2, 0]);
        let exchanges = vec![Exchange {
            harness: "Grok Build".into(),
            user: "Read notes.md and draft a short status update.".into(),
            assistant: String::new(),
            error: String::new(),
            stderr: String::new(),
            stderr_open: false,
            usage: String::new(),
            notice: String::new(),
            origin: String::new(),
        }];
        assert_eq!(
            thread_title(&exchanges),
            "Read notes.md and draft a short status update."
        );
        assert_eq!(thread_title(&[]), "New thread");
        let long = "x".repeat(80);
        let exchanges = vec![Exchange {
            harness: "Plain chat".into(),
            user: long,
            assistant: String::new(),
            error: String::new(),
            stderr: String::new(),
            stderr_open: false,
            usage: String::new(),
            notice: String::new(),
            origin: String::new(),
        }];
        assert!(thread_title(&exchanges).ends_with('…'));
        assert!(thread_title(&exchanges).chars().count() < 80);
    }

    #[test]
    fn short_windows_shrink_panels_and_tall_tiles_keep_a_cap() {
        let (reasoning, tools) = panel_caps(600.0);
        assert!(reasoning <= 48.0);
        assert!(tools < 56.0);
        let (tall_reasoning, tall_tools) = panel_caps(1400.0);
        assert!(tall_reasoning <= 160.0);
        assert!(tall_tools <= 120.0);
        assert!(tall_reasoning > reasoning);
    }

    #[test]
    fn healthy_server_retries_a_failed_model_list_once() {
        assert!(should_retry_models(true, true, false, false));
        assert!(!should_retry_models(true, true, true, false));
        assert!(!should_retry_models(false, true, false, false));
        assert!(!should_retry_models(true, false, false, false));
        assert!(!should_retry_models(true, true, false, true));
    }
}
