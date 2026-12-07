# Contributing

Lumen is Apache-2.0. By contributing you agree that your contributions are
licensed under that license. SPDX headers on new source files are enough:

```
// SPDX-License-Identifier: Apache-2.0
```

## Development

Rust 1.93 or newer is required (libcosmic uses a current toolchain). Ubuntu
24.04's packaged compiler is older; use rustup.

```sh
cargo test
cargo fmt
cargo build --release
```

`cargo test` includes a fake HTTP endpoint that streams reasoning and a tool
call, and a fake ACP agent (`fake_acp`) that completes a tool call. The
`fake_acp` binary is a test double. `install.sh` does not install it.

## Adding a harness

Harnesses are selected from `config.toml` by `kind`. The built-in kinds are:

- `acp` — Agent Client Protocol on stdio
- `plain` — OpenAI-compatible chat, no tool execution

To add a kind, implement `HarnessDriver` and register it in `src/harness/mod.rs`
(`load`). Config files can only name a built-in kind. Lumen does not load
shared libraries from disk.

## Secrets

Do not commit API keys, tokens, passwords, or machine-specific paths.
Credentials belong in environment variables named by `api_key_env`. History
and logs must go through `redact` if they might contain harness output.
Do not add telemetry or calls to hosts the user did not configure.

## Identity

Keep the tree free of personal names, emails, usernames, home directories,
hostnames, and machine-specific values. Use generic examples (`127.0.0.1`,
`~/.config/agent-viewer`).
