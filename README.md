# osbx-kits — `relay` Cross-Harness Session Manager & Kit v3 Suite

Portable coding-agent environments for [`osbx`](https://github.com/lazarnerd/osbx) built on **Kit spec v3**:

- **`relay` (`crates/relay-core`, `crates/relay-cli`)**: a lightweight Ratatui TUI + CLI session manager and canonical session/memory/instruction/skill/MCP compiler.
- **Workload kits (`kits/workload/{relay,t3code}/`)**:
  - `relay`: Ubuntu 24.04 dev base running `relay` as the sandbox entrypoint with a persistent `host-mount@1` canonical store (`/home/agent/.local/share/relay`).
  - `t3code`: Ubuntu 24.04 + Node 22 dev base running [T3 Code](https://github.com/pingdotgg/t3code) (`t3 serve`) on port `3773` with persistent `host-mount@1` state at `~/.t3` (`/home/agent/.t3`), automatic `PATH` discovery of `/opt/harnesses/*` binaries, and startup pairing URL/code output.
- **Harness mixin kits (`kits/mixins/{claude,codex,gemini,opencode,agy}/`)**: isolated `/opt/harnesses/<name>` OCI overlays with `/etc/relay/harnesses.d/<name>.yaml` discovery manifests, `network-policy@1`, and `credential@1` rules.
- **`qwen` mixin (`kits/mixins/qwen/`)**: [Qwen Code](https://github.com/QwenLM/qwen-code) in `/opt/harnesses/qwen` plus a `qwen` launcher on `PATH`, pointed at an OpenAI-compatible endpoint (default `https://litellm.lazarnet.com/v1`, model `qwen4-35b-a3b`). See [Qwen Code via LiteLLM](#qwen-code-via-litellm).
- **Tool & memory mixin kits (`kits/mixins/{gh,flow-brain,gortex}/`)**:
  - `gh`: GitHub CLI mixin.
  - `flow-brain`: [Flow Brain](https://github.com/DaRealHansForSure/flow) local semantic memory & embeddings daemon on port `3774` with isolated persistent `host-mount@1` state at `~/.flow` (`/home/agent/.flow`) and `~/.flow-brain` (`/home/agent/.flow-brain`), an offline pre-baked `embeddinggemma-300M` (`embeddinggemma-300M-Q8_0.gguf`) model seeded into cache on startup, and idempotent `flow setup --harness all` integration (without auto-creating or auto-binding a Brain).
  - `gortex`: [Gortex](https://github.com/zzet/gortex) code-intelligence daemon & CLI on port `7411` with persistent `host-mount@1` state at `~/.gortex` (`/home/agent/.gortex`), configurable `hook_mode` kit arg defaulting to `enrich` (`enrich`, `deny`, `consult-unlock`, `nudge`, `none`), user-level `gortex install`, and automatic `gortex track /workspace` on startup (never runs `gortex init`).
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
osbx kit validate kits/workload/*/*.yaml kits/mixins/*/*.yaml
osbx compose plan
osbx compose --profile t3code plan

# Build the OCI kit images locally and boot inside osbx
./scripts/build-kits.sh --registry localhost/osbx-kits --tag 0.1.0

# Default `relay` workload sandbox (pulls from GHCR unless --arg registry=... is passed)
osbx compose up

# Opt-in `t3code` workload sandbox (pre-wired with claude, agy, flow-brain, and gortex)
osbx compose --profile t3code up t3code
# Or with locally built images:
osbx compose --profile t3code --arg registry=localhost/osbx-kits --arg tag=0.1.0 up t3code
```

## T3 Code + Flow Brain + Gortex Profile

The opt-in `t3code` compose profile (`sandboxes.t3code` in [osbx-compose.yml](osbx-compose.yml)) pairs the `t3code` workload kit with `claude`, `agy`, `flow-brain`, and `gortex` using completely isolated ports and persistent host-mounted state directories:

| Kit | Kind | Guest Port | Persistent State (`host-mount@1`) | Notes |
|---|---|---|---|---|
| `t3code` | workload | `3773` | `~/.t3` (`/home/agent/.t3`) | Runs `t3 serve` in the foreground, prints local URL & pairing code, puts `/opt/harnesses/*` on `PATH` |
| `flow-brain` | mixin | `3774` | `~/.flow`, `~/.flow-brain` | Isolated from `~/.t3` / `3773`; seeds offline pre-baked `embeddinggemma-300M` GGUF and runs `flow setup --harness all` |
| `gortex` | mixin | `7411` | `~/.gortex` (`/home/agent/.gortex`) | `hook_mode` kit arg defaults to `enrich`; installs hooks and auto-tracks `/workspace` (never runs `gortex init`) |

Override Gortex's `hook_mode` kit arg in `osbx-compose.override.yml` (valid values: `enrich`, `deny`, `consult-unlock`, `nudge`, `none`):

```yaml
sandboxes:
  t3code:
    kits:
      - source: "${registry}/t3code:${tag}"
      - source: "${registry}/claude:${tag}"
      - source: "${registry}/agy:${tag}"
      - source: "${registry}/flow-brain:${tag}"
      - source: "${registry}/gortex:${tag}"
        args:
          hook_mode: nudge
```

## Qwen Code via LiteLLM

The `qwen` mixin has no relay adapter yet, so a sandbox boots straight into Qwen Code with `command: [qwen]` on top of the `relay` workload (which supplies Node 22):

```yaml
secrets:
  litellm: {}            # once on the host: osbx secret set litellm  (paste a LiteLLM virtual key)

sandboxes:
  qwen:
    agent: relay
    command: [qwen]      # not `entrypoint:`, which osbx 0.0.18 splices into the sbx@1 launch wrapper wrongly
    workspace: { path: "${OSBX_PROJECT_DIR}", mode: direct }
    kits:
      - source: ghcr.io/lazarnerd/osbx-kits/relay:latest
      - source: ghcr.io/lazarnerd/osbx-kits/qwen:latest
        args:            # all optional
          host: litellm.lazarnet.com
          model: qwen4-35b-a3b
          context_window: "131072"
          approval_mode: yolo
    secrets: [litellm]
```

The launcher writes these settings as Qwen Code *system defaults* (the lowest layer), so `~/.qwen/settings.json` (host-mounted, kept across sandboxes) and project settings still override them. The key is a proxy sentinel inside the guest; the osbx proxy injects the real `litellm` secret as `Authorization: Bearer …` for `host` only.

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
