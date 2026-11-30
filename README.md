# osbx-kits — `relay` Cross-Harness Session Manager & Kit v3 Suite

Portable coding-agent environments for [`osbx`](https://github.com/lazarnerd/osbx) built on **Kit spec v3**:

- **`relay` (`crates/relay-core`, `crates/relay-cli`)**: a lightweight Ratatui TUI + CLI session manager and canonical session/memory/instruction/skill/MCP compiler.
- **Workload kit (`kits/workload/relay/`)**: Ubuntu 24.04 dev base running `relay` as the sandbox entrypoint with a persistent `host-mount@1` canonical store (`/home/agent/.local/share/relay`).
- **Harness mixin kits (`kits/mixins/{claude,codex,gemini,opencode,agy}/`)**: isolated `/opt/harnesses/<name>` OCI overlays with `/etc/relay/harnesses.d/<name>.yaml` discovery manifests, `network-policy@1`, and `credential@1` rules.
- **Windows mixin kits (`kits/mixins/gh-windows/`)**: `windows/amd64` OCI images for Windows sandboxes (`osbx create --template <windows-template> --kit .../gh-windows`). Content is staged relative to `C:\` and the descriptor at `ProgramData/sandbox/kit/<name>/kit.yaml`; osbx layers it onto the template. They build on any host with buildx (no Windows needed) and must be pushed: `./scripts/build-kits.sh --registry <registry> --push gh-windows`.

## How Cross-Harness Resume Works

`relay` maintains a two-tier canonical store under `$RELAY_HOME` (`~/.local/share/relay`):

1. **Same-harness resume (`A → A`):** restores the untouched native snapshot from `sessions/<id>/raw/<harness>/` for **100% lossless** resume (keeping encrypted/signed thinking blocks, exact tool schemas, and checkpoints).
2. **Cross-harness resume (`A → B`):** compiles `sessions/<id>/session.json` into harness `B`'s native session format:
   - Strips provider-bound signed/encrypted reasoning blocks (`thinking` signatures, `redacted_thinking`, `encrypted_content`, `thoughtSignature`).
   - Maps core tools (`read_file`, `edit_file`, `write_file`, `shell`, `search`, `web`) into `B`'s native tool schema and degrades unknown tools into safe text summaries.
   - For Antigravity CLI (`agy`), compiles turns into a native SQLite trajectory database (`~/.gemini/antigravity-cli/conversations/<id>.db`) and resumes with `agy --conversation <id>`.

## Quick Start

```bash
# Build and run tests
cargo test --workspace

# Run the interactive TUI locally
cargo run -p relay-cli --bin relay

# Or use scriptable CLI subcommands
relay harnesses
relay import claude ~/.claude/projects/.../<uuid>.jsonl
relay export <session-id> codex
relay inspect <session-id> --handoff

# Validate all Kit v3 descriptors and osbx-compose.yml
osbx kit validate kits/workload/relay/relay.yaml kits/mixins/*/*.yaml
osbx compose plan

# Build the OCI kit images locally and boot inside osbx
./scripts/build-kits.sh
osbx compose up
```

## Multiple Subscriptions / Accounts

Configure multiple subscriptions per harness (e.g. several Claude Max/Pro accounts) with isolated auth and state directories (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GEMINI_CLI_HOME`, `XDG_DATA_HOME`, `AGY_ACCOUNT`) stored under `$RELAY_ACCOUNTS_HOME/<harness>/<name>/` (registry: `$RELAY_ACCOUNTS_HOME/accounts.json`; falls back to `$RELAY_HOME/accounts/` when unset).

Inside osbx the accounts root (`/home/agent/.local/share/relay-accounts`) is its own `host-mount@1`, separate from the per-project relay store. Without a compose override it lands in `$OSBX_HOME/kit-mounts/relay/…` and every sandbox shares it, so logins, onboarding and answered prompts (such as Claude's "use this API key?") survive deleting the sandbox and its `.relay` folder. The harness mixins mount their default state dirs (`~/.claude`, `~/.codex`, `~/.gemini`, `~/.local/share/opencode`, `~/.gemini/antigravity`) host-globally in the same way. Accounts left in an older `$RELAY_HOME/accounts.json` are migrated once (the legacy copy is renamed `*.migrated`).

```bash
relay accounts add claude personal --label "Claude Max Personal" --default
relay accounts add claude work     --label "Claude Max Work"
relay accounts list

# Resume an existing session under a different Claude subscription (compiles cleanly from
# canonical IR, stripping org/account-bound `session-owner` and `thinking` signatures):
relay resume <session-id> --harness claude --account work
```

- **Same harness & same subscription (`claude:personal → claude:personal`):** restores the untouched raw snapshot (**100% lossless**).
- **Different subscription on the same harness (`claude:personal → claude:work`):** compiles from canonical IR into `work`'s `CLAUDE_CONFIG_DIR` and syncs all shared memories, skills, instructions, and MCP servers.

## TUI Keybindings

| Key | Action |
|---|---|
| `j` / `k` or `↑` / `↓` | Select session |
| `n` | Start a new session (picks harness → subscription if configured) |
| `Enter` | Resume in last harness & subscription (lossless native snapshot when present) |
| `s` | Switch subscription on the current harness and resume |
| `r` | Resume in any harness & subscription (cross-compile IR / handoff-seed) |
| `a` | Manage subscriptions/accounts (`+` add, `*` set default, `d` delete) |
| `e` | Rename session |
| `d` | Delete session (with confirmation) |
| `i` | Inspect compiled canonical handoff preview |
| `/` | Filter sessions by title, harness, subscription, or branch (`Esc` to clear) |
| `q` | Quit |
