# lmhub-runner

Independent AI runner in Rust: models act as **coding agents** — they receive
a public system prompt plus a controlled set of tools and work inside their
own sandboxed workspace under `output/`. Every run is fully recorded
(`statistics.json`, `events.jsonl`, `errors.log`), so tokens, cost, tool
behavior and failures stay auditable after the fact.

## Features

- **327 providers** from the models.dev catalog (the same set opencode ships),
  with native adapters for OpenAI, Anthropic, Google Gemini, Azure OpenAI,
  Amazon Bedrock (SigV4), Vertex AI, Cohere, GitLab Duo, GitHub Copilot
  (device flow) and watsonx/SAP AI Core pre-auth flows.
- **Ratatui TUI**: setup, concurrent live runs, bulk runs across providers, a
  reasoning-level map and a run-history browser — with command palette and
  mouse support.
- **Sandboxed execution**: filesystem jail, allowlisted commands, resource
  limits and timeouts; commands run under bubblewrap namespaces when
  available, and are refused in legacy mode unless explicitly opted in.
- **Streaming** (SSE) with automatic retries, `Retry-After` support and
  graceful reasoning-level degradation.
- **Honest accounting**: unknown prices and ratios stay `null` with a warning
  — never guessed. Reasoning tokens are reported separately and never billed
  twice.

## Quick start

```bash
cargo run
```

The interactive TUI starts — no CLI flags. The tabs are:

1. **Setup** — searchable provider list (just type to filter; grouped
   local / native / routed, `F` stars favorites) → models auto-load (source
   shown) → pick a model → reasoning level (`d` pins the current level as the
   model's persistent default, shown with ★) → system prompt (`d` sets the
   default) → task prompt (the user instruction, selected from a list —
   `Ctrl+Enter` runs the run).
2. **Run** — multiple concurrent sessions (`[`/`]` switch) with a structured
   transcript of turns and tool calls, live token/cache/cost counters. Runs
   beyond the concurrency cap (`max_concurrent_runs`, default 2, in
   `~/.config/lmhub/ui.json`) queue as pending and auto-start when a slot
   frees; queued sessions are cancellable.
3. **Bulk runs** — `m` enables multi-select in the models pane, `Space`
   checks models **across providers** (selection survives switching), `x` on
   the task prompt launches them all after a confirmation modal. Each run
   uses its model's pinned default reasoning level when one exists (clamped
   to what the model supports); otherwise the currently selected reasoning
   level is used — that choice **survives navigating between models and
   providers**, so what you set is what bulk runs get. The confirmation
   modal shows the reasoning each run will actually use.
4. **Reasoning** — every model across all 327 providers with its supported
   reasoning levels (type to filter, `D` cycles the ★ default on the
   selected model, `F5` reloads the snapshot).
5. **History** — previous runs; `Enter` opens their `statistics.json`
   pretty-printed (tokens, performance, tool calls, pricing — not raw JSON).

`:` opens the command palette (run, bulk run, cancel all, rescan history,
open output dir, quit); `?` opens the keybinding help overlay. Mouse clicks
focus panes, select list rows and switch tabs; the mouse wheel scrolls
lists and the transcript. Last selections, favorites, per-model reasoning
defaults, the last task prompt and the concurrency cap persist in
`~/.config/lmhub/ui.json`.

### Keybindings

| Screen    | Keys                                                                                  |
|-----------|---------------------------------------------------------------------------------------|
| Global    | `Ctrl-C`/`Ctrl-Q` always quit (first press cancels runs, second forces), `?` help, `:` palette, `Tab` next tab, mouse click + wheel |
| Setup     | `←`/`→` pane, type=search providers (`q` is a filter char here; `Backspace` deletes), `↑`/`↓` select, `Enter` connect/key, `F` favorite, `m` multi-select, `Space` toggle bulk, `C` clear bulk, `x` bulk-run, `F5` force-reload models, `r` reload models, `d` pin reasoning default / default prompt / default task prompt |
| Task      | `↑`/`↓` select task prompt, `Ctrl+Enter` run, `d` set default task prompt, `x` bulk-run |
| Run       | `[`/`]` previous/next session, `↑`/`↓` scroll transcript, `c` cancel session, `C` cancel all, `R` rerun, `v` raw feed, `Enter` run detail |
| History   | `↑`/`↓` select, `Enter` detail (scrollable with `↑`/`↓`/wheel), `F5` rescan  |
| Reasoning | type=filter (`q` is a filter char), `↑`/`↓` select, `D` cycle ★ default, `Esc` clear, `F5` reload snapshot   |

### Credentials & prompts

Providers need a credential: store it in the TUI (`Enter` on a provider →
type the key) or set the env var the provider expects (`OPENAI_API_KEY`,
`ANTHROPIC_API_KEY`, …). Keys live in `~/.config/lmhub/auth.json` (created
mode `0600`, atomic writes), and credentials resolve **per request** in the
order **auth.json → environment → none**, so a key entered in the TUI works
immediately without a restart. `[key ok]` badges use the same rule. The
catalog's `key_envs` list (not its full `env` list) decides which env vars
count as credentials — e.g. `AZURE_RESOURCE_NAME` is never sent as a key.
`LMHUB_GITHUB_CLIENT_ID` overrides the Copilot OAuth client id and
`LMHUB_COPILOT_EDITOR_VERSION` the editor-version header.

Local runtimes need no key: `ollama` (`http://localhost:11434/v1`),
`llamacpp` (`http://localhost:8080/v1`), `vllm` (`http://localhost:8000/v1`),
`localai` (`http://localhost:8080/v1`), `lmstudio`, `qvac` — all
OpenAI-compatible and resolved even when models.dev does not list them.

Custom providers live in [`providers/`](providers/) as TOML files — see
[`providers/example.toml.example`](providers/example.toml.example). Adding one
requires **no changes to the runner core**, and a custom entry overrides a
bundled provider with the same `id`. Plain-`http` base URLs are refused for
non-local hosts unless `allow_insecure = true` is set explicitly.

Models.dev behavior: the catalog is fetched at startup, cached with a TTL and
served stale (with a warning) when the network fails. A cache blob that no
longer parses is reported as an error instead of silently yielding an empty
provider list.

Prompts are markdown files split into two lists, both discovered across
`prompts/` (+ `~/.config/lmhub/prompts`, + cache) and deduped by name:

- **System prompts** — files at the root of each `prompts/` dir (backward
  compatible with the old layout) plus `prompts/system-prompts/`;
  `default.md` is materialized on first run.
- **Task prompts** — the user instruction sent as the first message, in
  `prompts/task-prompts/`; a `default.md` is materialized there on first
  run. The old free-text task editor is gone: pick a task prompt from the
  list (or write your own `*.md`).

## Output layout

Every run writes exactly this structure:

```text
output/
  {family}/            # e.g. Claude, GPT, GLM, DeepSeek…
    {model}/
      {reasoning}/     # off | minimal | low | medium | high | xhigh | max
        {start}-{runid8}/   # unique per run — reruns never clobber
          model-output/    # ONLY files generated by the model
          statistics.json  # written for every terminal state the runner sees
          events.jsonl     # tool calls, LLM turns, errors, warnings
          errors.log       # human-readable error lines
```

The family is decided by: explicit override → models.dev metadata → an
id-prefix heuristic.

- **`statistics.json`** (camelCase, `schemaVersion: 2`): `status` (completed/
  error/timeout/cancelled/limit_exceeded — written for **every** terminal
  state, including panics), `runId` (traceable to the directory suffix),
  provider/model/family/reasoning, `tokens` (input, output, reasoning,
  cacheRead/cacheWrite, total, cacheHitRatio), `performance`
  (tokensPerSecond, llmRequests, avg/max request ms), `toolCalls`
  (total/successful/failed + ratios), `cache` (`enabled` = caching was
  requested; `providerCacheSupported`; `providerCacheUsed`), `pricing`
  (source, fetchedAt, snapshotVersion, prices and computed USD — all `null`
  when unknown), `errors.count` + `errors.logPath`, `warningsCount`.
  **v2 migration**: `schemaVersion` was added and the duplicate
  `performance.turns` (= `llmRequests`) was dropped; a missing version means
  v1 and readers ignore unknown fields.
- **`events.jsonl`** — one JSON object per line (`run_started`,
  `turn_started`, `llm_response`, `tool_call`, `sandbox_violation`,
  `warning`, `error`, `run_finished`). Streaming deltas are UI-only and never
  persisted, so the schema stays stable.
- **`errors.log`** — tab-separated `{timestamp}\t{kind}\t{message}` lines;
  kinds are stable machine-readable strings (`provider_api`,
  `http_transport`, `missing_api_key`, `response_parsing`,
  `sandbox_violation`, `timeout`, `cancelled`, `limit_exceeded`, `io`,
  `other`).

## Tools

The agent gets 15 tools, executed inside the workspace jail:

| Tool                  | Behavior                                                            |
|-----------------------|---------------------------------------------------------------------|
| `list_directory`      | directory listing (dirs as `name/`, files with size); capped at 500 entries |
| `read_file`           | paged reads (`offset_line`, `max_bytes`), server-enforced cap, truncated-marker on overflow |
| `read_files`          | first page of up to 10 files in one call (per-file cap)             |
| `write_file`          | full-content writes (byte cap), parent dirs auto-created            |
| `append_file`         | append (created if missing), newline-aligned by default, size-capped |
| `edit_file`           | exact-substring replacement; must match uniquely unless `replace_all` |
| `create_directory`    | `mkdir -p` inside the workspace                                    |
| `move_file`           | rename a file/dir inside the workspace (parents auto-created)       |
| `copy_file`           | copy a file inside the workspace (size-capped)                      |
| `get_file_info`       | type/size/mtime/permissions of one path                             |
| `find_files`          | glob name search (`**/*.test.ts` works)                             |
| `search_files`        | substring content search (`path:line: content`, case flag, capped)  |
| `read_workspace_tree` | recursive tree (depth/entry-capped) for orientation                 |
| `run_command`         | allowlisted command as an **argv array** (no shell), optional `cwd`, per-command timeout |
| `read_command_output` | captured stdout/stderr of a recent command (`command_id` — last 5 retained) |

`run_command` is argv-only — no shell, so pipes, redirects, globs and `&&`
do not work. Violations are blocked, logged and counted as failures.

## Sandbox

The model can only affect its `model-output/` directory:

- **Path jail**: all file tools go through path canonicalization + prefix
  checks; `..` traversal is rejected outright, symlink escapes are detected
  (including dangling symlinks on write paths), absolute paths are re-based
  onto the workspace.
- **Commands**: only allowlisted binaries (default: `node`, `npm`, `npx`,
  `pnpm`, `pwd`, `python3`, `git`, `make`, `grep`, `sed`, `awk`, `cat`, `ls`,
  `find`, `wc`, `sort`, `head`, `tail`, `cut`, `uniq`, `diff`, `tar`,
  `curl`, `wget`, `jq`, `echo`, `mkdir`, `rm`, `cp`, `mv`, `touch`, `tee`,
  `xargs`, `which`, `chmod`),
  resolved manually via `PATH` and passed as argv arrays — no shell.
- **Process hygiene**: empty environment (`PATH`/`HOME`/`TMPDIR` inside the
  workspace only, `C.UTF-8` locale), per-command timeout, hard resource
  limits (2 GiB address space, CPU, 64 MiB file size, 1024 fds), process-group
  termination on expiry (SIGTERM → 2 s grace → SIGKILL). `RLIMIT_NPROC` is
  deliberately **not** set: it counts tasks per real UID (globally), so on a
  machine whose user already runs hundreds of tasks it makes even bwrap's
  namespace `clone` fail; fork bombs are contained by the process-group kill
  and the address-space/CPU limits instead.
- **Violations** land in `errors.log` and `events.jsonl`; the runner never
  logs API keys or environment secrets (values are scrubbed at every sink).
  A missing/unresolvable binary is *not* a violation: it is reported as
  `sandbox_unavailable` so `toolCalls.failed` and violation counts stay
  honest.

### OS-level isolation

**File tools are always jailed**: every path goes through `PathJail`, so the
model can only read/write inside the run workspace (canonicalization + prefix
check, `..` rejected).

**Commands are only isolated under bubblewrap.** When `bwrap` is installed —
auto-detected at startup — `run_command` runs inside user/pid/ipc/uts
namespaces with a read-only view of the system (`/usr`, `/bin`, `/lib`,
`/lib64`, `/etc`) and the model workspace as the only writable directory.
`/proc` and `/dev` are fresh namespaces, so the command cannot see host
processes or devices. **Network stays allowed** so `npm install` works.

When bwrap is missing (or user namespaces are blocked — e.g. Ubuntu 24.04's
`apparmor_restrict_unprivileged_userns`), the runner enters **legacy mode**:

- `run_command` is **refused by default** (a `sandbox_violation` recorded in
  `errors.log`/`events.jsonl`) — the model is told to install bubblewrap or
  ask you to opt in;
- set `legacy_commands = "allow"` in `~/.config/lmhub/config.toml` to run
  commands **unsandboxed** anyway: they execute directly as your user, with
  only rlimits, a per-command timeout, process-group termination and a seccomp
  deny-list (ptrace, cross-process memory access, mounts, kernel module
  loading, bpf, userfaultfd, io_uring, `unshare`/`setns`, namespace-flag
  `clone`). Use this only with providers you trust: the model can read/write
  anywhere you can.

Legacy mode logs a loud startup warning and the TUI status line always shows
the mode (`[cmd: bwrap]`, `[cmd: legacy/unsandboxed]`, `[cmd: disabled]`).
Seccomp cannot apply to the bwrap wrapper itself (bwrap needs those very
syscalls), so under bwrap the namespace split carries that protection. Tune
with `sandbox = "auto" | "bwrap" | "legacy"` and `legacy_commands = "deny" |
"allow"` in `~/.config/lmhub/config.toml` (or `LMHUB_BWRAP` to point at a
bwrap binary).

Note: this is still application-level sandboxing (no full OS
virtualisation). Run only with providers you trust accordingly.

## Models, pricing & provenance

Models resolve through a fallback chain, always labeled in the TUI:

1. **Provider API** (`/models`) — native OpenAI/Anthropic and custom TOML
   providers with a `models_path`, plus routed OpenAI-compatible providers
   with a base URL.
2. **Models.dev** (<https://models.dev/api.json>, cached in `~/.cache/lmhub`
   with a TTL; a sha256 prefix is recorded as snapshot version; stale cache
   serves offline with a warning).
3. **Local provider config** (`[[models]]` in the custom TOML).

Prices come from Models.dev tied to the concrete provider+model route. If no
price exists, cost fields stay `null` and a warning is logged — never
guessed. Cost conventions: billed plain input = `input − cacheRead −
cacheWrite`; `cacheHitRatio = cacheRead / input`; reasoning tokens are
reported but never billed twice.

### Context management

Before every request the agent loop checks the estimated request size
(`chars / 4` tokens) against the model's context window from Models.dev,
always reserving room for the reply (`max_output_tokens`, capped at half the
window). When a request would not fit it degrades deterministically:

1. **trim** old tool results to `tool_result_max_bytes` (default 8 KB),
   oldest first;
2. **drop** the oldest assistant turn and its tool results;
3. if the task message itself cannot fit, the run fails fast with status
   `limit_exceeded` and a clear `errors.log` entry instead of sending a
   doomed request.

Every trim/drop is recorded as a `warning` event naming what was dropped.
`max_history_tokens` in `config.toml` adds an optional cap on history
tokens; unset, the budget is derived from the model window.

### Thinking budgets

When Models.dev declares a thinking-budget range for the model
(`reasoning_options.budget_tokens`), the runner derives the per-level budget
from it — `min` for minimal/low, the midpoint for medium and `max` for
high/xhigh/max — and sends it as the provider's budget field. Models without
a declared range keep the adapters' per-level constants. `off` never enables
thinking (Gemini sends an explicit `thinkingBudget: 0`).

## Providers (the full opencode catalog)

The runner ships a bundled snapshot of **models.dev** — all 327 providers
opencode supports are available out of the box, routed through dedicated
adapters per protocol:

- **OpenAI-compatible long tail** (155+): groq, mistral, xai, perplexity,
  together, deepinfra, cerebras, openrouter, fireworks, …
- **Native adapters**: OpenAI, Anthropic, Google Gemini, Azure OpenAI,
  Amazon Bedrock (bearer + SigV4), Vertex AI (Gemini & Claude variants),
  Cohere, GitLab Duo, GitHub Copilot (device flow), watsonx/SAP pre-auth.

The Setup pane shows `[key ok]` / `[no key]` / `[local]` badges per provider
and the source of each model list. Regenerate the catalog snapshot after
models.dev updates:

```bash
cargo run -p xtask -- gen-providers
```

## Streaming & resilience

Model responses stream token-by-token (SSE) for OpenAI-compatible providers,
Anthropic (incl. Vertex-Anthropic), and Gemini (incl. Vertex-Gemini); the
TUI shows a live tail of the current turn plus a delta counter. Protocols
without SSE support (Bedrock, Cohere) transparently fall back to
non-streaming — `statistics.json`, `events.jsonl` and the tool protocol are
identical in both modes (streaming deltas are UI-only and never persisted).

### Reasoning levels

Models declare their supported reasoning levels via models.dev
`reasoning_options` (the same source opencode uses) — a plain on/off toggle
maps to `off/high`, `budget_tokens` to `high/max`, effort lists map 1:1
(`off / minimal / low / medium / high / xhigh / max`). The TUI only offers
the levels a model actually supports, and the agent clamps the requested
level before sending anything, logging a warning when it had to adjust.
Models with no declaration get all levels; custom TOML models can pin theirs
with `reasoning_levels = ["off", "high"]`. Providers that reject a level at
request time degrade once: when the error names a valid level ("please use
low, high, or max") the request is retried with that level, otherwise once
without reasoning — never a hard failure.

### Retries

Transient failures (408/425/429/5xx/connect/timeouts) retry automatically:
**6 attempts**, exponential backoff 0.5 s → 30 s cap with ±14% jitter,
honoring `Retry-After` (hard-capped at 10 minutes). Retries never apply once
stream bytes started flowing. Tune in `~/.config/lmhub/config.toml`:

```toml
max_retries = 6
retry_base_ms = 500
retry_cap_ms = 30000
```

## Configuration

`~/.config/lmhub/config.toml` (all optional; a broken file refuses to start
until fixed, zero/absurd values are clamped with a warning):

```toml
default_prompt = "default"
default_task_prompt = "build"
run_timeout_secs = 900        # wall-clock deadline per run
max_turns = 30                # agent loop cap
command_timeout_secs = 90     # per run_command invocation
allowed_commands = ["node", "npm", "npx", "pnpm", "pwd", "python3", "git", "make", "grep", "sed", "awk", "cat", "ls", "find", "wc", "sort", "head", "tail", "cut", "uniq", "diff", "tar", "curl", "wget", "jq", "echo", "mkdir", "rm", "cp", "mv", "touch", "tee", "xargs", "which", "chmod"]
modelsdev_ttl_secs = 86400
max_output_tokens = 16384
read_file_max_bytes = 48000
write_file_max_bytes = 1000000
sandbox = "auto"              # auto | bwrap | legacy (command isolation backend)
legacy_commands = "deny"      # deny | allow — run_command without bubblewrap (see Sandbox)
# max_history_tokens = 60000  # optional cap; unset derives it from the model window
tool_result_max_bytes = 8192  # trim oversized tool results when over the context budget
stream_idle_timeout_secs = 120 # stalled SSE stream detection (not a total deadline)
walk_max_depth = 12           # find_files/search_files walk depth below the root
walk_max_entries = 10000      # entry cap; hitting it is reported in the tool summary
max_retries = 6
retry_base_ms = 500
retry_cap_ms = 30000
```

UI preferences (last selections, favorites, per-model reasoning defaults,
last task prompt, concurrency cap) live separately in
`~/.config/lmhub/ui.json`:

```json
{
  "last_provider": "anthropic",
  "last_model": "claude-3-7-sonnet",
  "last_reasoning": "high",
  "last_prompt": "default",
  "last_task_prompt": "refactor",
  "favorites": ["openai"],
  "model_defaults": { "gpt-4o": "medium", "claude-3-7-sonnet": "high" },
  "max_concurrent_runs": 2
}
```

Paths default to the project directory and OS config/cache dirs; every path
is overridable via environment: `LMHUB_CONFIG_DIR`, `LMHUB_CACHE_DIR`,
`LMHUB_OUTPUT_DIR`, `LMHUB_PROVIDERS_DIR` (plus `LMHUB_BWRAP` for the bwrap
binary). Structured logs go to `<cache>/runner.log` (10 MiB cap, scrubbed of
secrets; filter via `RUST_LOG`).

## CI & releases

GitHub Actions on every push/PR: `cargo fmt --check`, `clippy -D warnings`,
the full test suite (`--locked`), a release build smoke, `cargo audit`
(advisories), `cargo deny` (licenses/bans/sources), plus the models.dev
snapshot and prompt-file drift checks. A separate scheduled workflow runs
the catalog-drift check monthly and a weekly `cargo outdated
--root-deps-only` report for every workspace member (stale deps never block
PRs). Tagging `v*` builds release binaries for linux (x86_64, aarch64-musl
via cross) and macOS (x86_64, aarch64); tarballs ship the binary plus
`prompts/*.md`, `prompts/system-prompts/`, `prompts/task-prompts/` and
`providers/example.toml.example`. Manual `workflow_dispatch` runs build and
package the matrix without publishing.

## Architecture

```text
crates/core        domain types, Provider trait, statistics/event schemas,
                   auth store, redaction engine, config
crates/modelsdev   models.dev client + local cache + pricing lookup
crates/providers   native + routed adapters (327-provider catalog), model
                   resolution chain, SigV4/JWT/device-flow helpers
crates/sandbox     path jail, allowlisted process runner, the 15 tools,
                   bwrap/seccomp runtime detection
crates/agent       agent loop, event sink, cost computation
crates/tui         ratatui interface — Elm-style State/Action/reduce core,
                   command palette, multi-run sessions, bulk start
xtask              `gen-providers` catalog snapshot regeneration
src/main.rs        wiring
```

Design invariants worth knowing before extending:

- **Never guess**: prices, ratios and cache costs are `null`/warning when
  unknown; capabilities default fail-safe (all-false) so an adapter never
  over-claims.
- **Durable by construction**: `statistics.json` is written for every
  terminal state (even panics); `auth.json`, the models.dev cache and run
  artifacts are written atomically; run directories are unique per run, so
  reruns never reuse a dirty workspace.
- **Secrets never leave**: API keys and env secrets are registered with the
  redaction engine and scrubbed at every sink — tests assert the run
  artifacts contain none.

Add a provider = implement `lmhub_core::Provider` (async-trait), drop a TOML
into `providers/`, or just set its env key — the catalog already knows it.
