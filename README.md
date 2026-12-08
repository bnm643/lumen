# Lumen

![Lumen running Inkling through Grok Build](docs/screenshot.png)

*Lumen's three-column layout: threads on the left, the chat in the middle, and harness, model, and settings on the right.*

Lumen is a small COSMIC desktop app for running and watching **local** AI
agents on one computer. It uses [libcosmic](https://github.com/pop-os/libcosmic),
so it follows the system theme the same way COSMIC Settings does.

The window has three jobs:

- pick a harness and a local model
- show the transcript, live reasoning, and tool calls
- start and stop a local OpenAI-compatible server

Lumen does not phone home. It only connects to endpoints you list in the
config file, and to whatever a harness you start decides to call.

## Install

These commands are for Pop!\_OS 24.04 / Ubuntu 24.04. The distro Rust package
is too old; install rustup first.

```sh
sudo apt update
sudo apt install -y build-essential pkg-config libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libvulkan-dev libegl1-mesa-dev libgl1-mesa-dev libfontconfig1-dev \
  libfreetype6-dev libdbus-1-dev libssl-dev libx11-dev cmake
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
cargo --version   # 1.93 or newer
```

From a clone of this repository:

```sh
./install.sh
```

If you have [`just`](https://github.com/casey/just):

```sh
just install
```

`install.sh` builds the release binary and copies:

| Path | What |
| --- | --- |
| `~/.local/bin/lumen` | the app |
| `~/.local/share/applications/app.lumen.AgentViewer.desktop` | launcher entry |
| `~/.local/share/icons/hicolor/scalable/apps/app.lumen.AgentViewer.svg` | icon |

Log out and back in if the launcher does not list Lumen yet. In COSMIC, open
the app library, find **Lumen**, and pin it to the dock. The desktop id is
`app.lumen.AgentViewer`.

Run from a source tree without installing:

```sh
cargo run --release --
```

Uninstall:

```sh
rm -f ~/.local/bin/lumen
rm -f ~/.local/share/applications/app.lumen.AgentViewer.desktop
rm -f ~/.local/share/icons/hicolor/scalable/apps/app.lumen.AgentViewer.svg
```

## First launch

If `~/.config/agent-viewer/config.toml` does not exist, Lumen writes the
documented example. Edit it before pressing **Start**: the example server
command still contains `/path/to/model.gguf`, and Lumen refuses to launch
that placeholder.

```sh
${EDITOR:-vi} ~/.config/agent-viewer/config.toml
```

When `XDG_CONFIG_HOME` is set, the file is
`$XDG_CONFIG_HOME/agent-viewer/config.toml` instead.

## Config

The full commented example is [`config/config.example.toml`](config/config.example.toml).

```toml
work_dir = ""
auto_stop_server = true
stats_interval_ms = 3000

[server]
endpoint = "inkling"
command = ["llama-server", "--host", "127.0.0.1", "--port", "8080", "-m", "/path/to/model.gguf"]

[[endpoints]]
id = "inkling"
label = "Inkling"
base_url = "http://127.0.0.1:8080/v1"
# api_key_env = "LLAMA_API_KEY"

[[endpoints]]
id = "ollama"
label = "Ollama"
base_url = "http://127.0.0.1:11434/v1"

[[harnesses]]
id = "grok"
label = "Grok Build"
kind = "acp"
always_approve = true
command = ["grok", "agent", "--always-approve", "stdio"]

[[harnesses]]
id = "hermes"
label = "Hermes"
kind = "acp"
always_approve = true
command = ["hermes", "acp"]

[[harnesses]]
id = "plain"
label = "Plain chat"
kind = "plain"
```

`command` values are argv arrays. Lumen does not run them through a shell.

`api_key_env` is the **name** of an environment variable. Lumen reads the
value when it calls that endpoint and sends it as a bearer token. The value
is not written to the config file, the session history, or status text.
Do not put the secret itself in `config.toml`. A dock-launched app only sees
the environment of the desktop session.

The checkbox **Stop the local server when a run finishes** is on by default.
A later click is remembered in `~/.config/agent-viewer/state.toml`. Stop only
affects a process Lumen started. A server that was already running is left
alone, and **Stop** stays disabled for it.

`stats_interval_ms` is how often Lumen reads `/health`, `/metrics`, and
`nvidia-smi` while the window is open. The floor is one second. VRAM is
queried only while the local server looks up, and only if `nvidia-smi` is
on `PATH`. If several GPUs are listed, Lumen shows the one with the largest
total memory. Tokens/sec is the change in `llamacpp:tokens_predicted_total`
(or the underscore form of that counter) between samples.

## Harnesses

The right column is the harness picker. It lists every `[[harnesses]]` entry
(Grok Build, Hermes, Plain chat, and any others in the config). Each entry is
a `[[harnesses]]` table.
`kind` selects a driver:

| kind | Behavior |
| --- | --- |
| `acp` | Speaks the [Agent Client Protocol](https://agentclientprotocol.com) over stdio. One JSON-RPC message per line. |
| `plain` | Streams `POST /v1/chat/completions` on the endpoint selected in the window. No tools are executed. |

New kinds are Rust drivers registered in `src/harness/mod.rs`. A config file
can name one of those kinds and set its command. Lumen does not load plugins
from disk. See [CONTRIBUTING.md](CONTRIBUTING.md).

### Grok Build

[Grok Build](https://github.com/xai-org/grok-build) (Apache-2.0) is an ACP
agent:

```sh
grok agent --always-approve stdio
```

`--always-approve` is for a local session where tool prompts would otherwise
block the window. Deny rules in Grok's own config still apply. Point Grok at
a local server from **its** config (often `~/.grok/config.toml`), for example:

```toml
[model.local]
model = "local"
base_url = "http://127.0.0.1:8080/v1"
name = "Local"
env_key = "LLAMA_API_KEY"
```

Use `env_key` for the variable name. Do not paste a key into that file if
you keep it in a shared dotfiles repo. If Grok asks Lumen to authenticate,
sign in with the `grok` command. Lumen has no key field and will not store one.

The model chosen in the window is sent with `session/set_model` when the
session starts, and again before the next prompt if the selection changes.
The line under the model dropdown shows the id the harness reports for the
session. That does not restart the process. To also pass the id on the
command line, set `model_arg` (for example `--model {model}`). `{endpoint}`
and `{base_url}` are the other placeholders. A trailing `stdio` argument
stays last.

A harness can receive its own environment. The table name is the harness id:

```toml
[harness.grok.env]
GROK_HOME = "/path/to/grok-home"
```

The same `env` table can sit directly on a `[[harnesses]]` entry. Values are
passed only to that process. Do not put secrets here; name a variable the
harness already expects, or point `GROK_HOME` at a directory.

If the harness returns an authentication error, Lumen says that the harness
needs its own login, or a local model in the harness's own settings. There
is no key field and nothing is collected.

### Hermes

Hermes Agent documents an ACP server. These entry points are the ones its
docs describe:

```sh
hermes acp
hermes-acp
python -m acp_adapter
```

The ACP extra is installed from a Hermes checkout with the project's own
tooling (`hermes acp --check` reports whether it imported). Lumen was checked
against those public docs, not against a copy of Hermes on this machine.
Set `command` to the binary you actually have. `always_approve = true` answers
an ACP permission prompt with the allow-once option when the agent still asks.
Set it to false to approve each prompt in the window.

Hermes keeps its own config (the upstream docs use `~/.hermes/config.yaml`).
Lumen does not read that file.

### Plain chat

Plain chat streams the selected model and renders `reasoning_content`,
`reasoning`, or `thinking` deltas in the reasoning panel. Tool-call deltas
are shown in the tool log with status `proposed`. Nothing is executed: there
is no harness behind this mode.

The model dropdown lists every endpoint, grouped as `Label / model`. Choosing
a model selects that endpoint. Lumen calls `GET /v1/models` on each base URL.
Add Ollama, or another OpenAI-compatible server, as another `[[endpoints]]`
entry. Only `http://` URLs are used, and redirects are not followed.

A remote endpoint sets `remote = true`, `ssh_host`, and `remote_command`.
Health is `GET /health` on that host, and the picker shows the round-trip in
milliseconds. If the host cannot be reached, the line is `remote unreachable`.
**Start remote** and **Stop remote** use OpenSSH with the keys already on
this machine (`BatchMode=yes`, no password). Stop signals only the remote
program name (`pkill -TERM -x`), not a shell. The example uses
`media-box.tailnet`.

The same column has **Model settings**. The next-message group (reasoning
effort, show or hide reasoning, temperature, top p, top k, min p, max output
tokens, system prompt) is sent on the following prompt and does not restart
the server. Reasoning effort is sent as `reasoning_effort` and as
`chat_template_kwargs.reasoning_effort`. Off omits both. ACP harnesses receive
the same fields on the prompt `_meta` when the harness reads them. The launch
group (context size, KV cache types, flash attention, GPU layers, CPU expert
offload, threads, parallel slots, speculative decoding, vision projector,
port) rebuilds the llama-server command. Unknown flags in the base command
stay in place. A read-only preview shows the result. When the launch
settings are still the defaults, the form takes a context size from the
server command (`--ctx-size`, `-c`, or a name such as `llama-64k`). If the
form and the command disagree, the panel says which size each one uses.
**Apply and restart**
asks again when a run is active, then stops and relaunches. Named presets
(the example includes Fast 32K and Quality 64K) are stored in `config.toml`.
VRAM and tokens/sec sit beside the controls. At or above 95% of VRAM the line
adds `VRAM over 95%`.

## Window

Three columns:

- **Threads** (left) — **New thread**, then conversations newest first. Each
  row shows the harness and the model. Click a row to switch. A turn in
  progress has to finish or be stopped before the list changes. Threads are
  remembered in `threads.json` next to the session files. `--demo` does not
  write that file.
- **Conversation** (center) — the transcript, the reasoning panel, the tool
  log, and the message box. Replies are rendered as Markdown. Fenced code
  uses a monospace font.
- **Harness** (right) — the harness first (every entry in the config), then
  the model grouped by endpoint, then server start/stop, VRAM, tokens/sec,
  and model settings.

The default window is 1280×800 logical pixels, which fits a 1440p display at
100% scale and shows all three columns. Resize freely; the layout uses the
desktop theme's spacing rather than a fixed font size, including on a
2560×1600 panel. Override the initial size with `lumen --geometry 1440x900`.

At 1280px and wider, **Hide** on a side column closes it and a button in the
conversation opens it again. Below 1100px (a narrow laptop, down to about
480px) the columns collapse to one pane. **Threads**, **Conversation**, and
**Harness** across the top switch panes, so the picker and the thread list
stay reachable. Notices stay on one line until hovered or expanded. Short
windows shrink the reasoning and tool panels so the message box stays on
screen; a tall tile gives the extra height to the conversation.

`--demo` opens a sample transcript with the reasoning panel open. It does not
start a harness or a server.

## Session history

Each launch appends JSONL under:

```
~/.local/share/agent-viewer/sessions/session-YYYYMMDDTHHMMSSZ.jsonl
```

or `$XDG_DATA_HOME/agent-viewer/sessions/` when that variable is set. Lines
are `user`, `reasoning`, `assistant`, `tool`, and `error` records. An
`error` record includes the message and the harness stderr tail, so a failed
run is not stored as only the user's message. The thread list is
`threads.json` in the same `agent-viewer` directory. `--demo` does not write
history.

If a harness exits before it answers, the conversation shows that error and
an expandable block with the last 50 stderr lines. A later "stopped" status
does not replace that text.

Auto-stop runs only after a turn that finishes (`end_turn` and the same
kind of completion). A prompt error or a harness crash leaves the local
server running.

If the selected endpoint is the one named by `[server].endpoint` and it is
not up, Send starts `[server].command` and waits for `/health` before the
harness sees the prompt. When that server cannot be started, Send stops
immediately with "Local server not running" instead of leaving the harness
to retry.

## Privacy

- No telemetry and no update check.
- Network access is the configured `base_url` values, plus whatever the
  harness process does on its own.
- Child process output is not copied to Lumen's stdout. A short redacted
  status line can appear in the window.
- Strings that look like bearer tokens, `sk-` keys, or `api_key=` assignments
  are replaced with `[redacted]` before they are shown.

## Development

```sh
cargo test
cargo build --release
```

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Apache License 2.0. See [LICENSE](LICENSE).
