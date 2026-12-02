//! Interactive terminal UI for lmhub-runner.
//!
//! Elm-style core: [`State`] + [`Action`]s + pure-ish `reduce` returning
//! [`Effect`]s, which the loop here executes (async fetches/launches come
//! back as `UiMsg` actions).
//!
//! Screens:
//! - **Setup** — searchable/grouped provider list, model picker with
//!   multi-select (bulk start across providers), reasoning, system + task
//!   prompt pickers;
//! - **Run** — multiple concurrent sessions, structured transcript, stats;
//! - **History** — previous runs' `statistics.json` (pretty-printed detail).
//!
//! `:` opens the command palette. Mouse clicks focus panes / switch tabs.

mod action;
mod bindings;
mod history;
mod input;
mod keymap;
mod provider_search;
mod reasoning_map;
mod reduce;
mod reducers;
mod state;
mod transcript;
mod view;

#[cfg(test)]
mod goldens;
#[cfg(test)]
mod testutil;

pub use action::Action;
pub use keymap::dispatch;
pub use state::State;

use action::Effect;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyEvent, KeyEventKind, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use lmhub_core::AppConfig;
use lmhub_providers::ProviderRegistry;
use ratatui::{backend::CrosstermBackend, Terminal};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub struct PromptFile {
    pub name: String,
    pub path: PathBuf,
}

/// Messages from background tasks (models fetch, agent runs, connect flows).
#[derive(Clone)]
pub enum UiMsg {
    ModelsReady {
        requested_for: String,
        catalog: Box<lmhub_core::ModelCatalog>,
        snapshot: Option<Arc<lmhub_modelsdev::CatalogSnapshot>>,
    },
    RunEvent {
        run_id: u64,
        event: lmhub_core::RunEvent,
    },
    /// Terminal state of one background run.
    RunFinished {
        run_id: u64,
        result: Result<Box<lmhub_agent::RunOutcome>, String>,
    },
    /// Full Models.dev snapshot for the reasoning map.
    SnapshotLoaded(Arc<lmhub_modelsdev::CatalogSnapshot>),
    /// Transient status line (connect flows etc.).
    Notice(String),
}

pub struct TuiContext {
    pub registry: ProviderRegistry,
    pub modelsdev: Arc<lmhub_modelsdev::ModelsDevClient>,
    pub config: AppConfig,
    pub config_path: PathBuf,
    pub prompts: Vec<PromptFile>,
    pub task_prompts: Vec<PromptFile>,
    pub output_base: PathBuf,
    pub auth_store: Arc<std::sync::Mutex<lmhub_core::AuthStore>>,
    pub sandbox_runtime: lmhub_sandbox::SandboxRuntime,
}

/// UI tick: how often the screen redraws even without input/events.
const TICK_INTERVAL: Duration = Duration::from_millis(200);

/// Minimum time between background redraws (~30 fps). Input and non-delta
/// messages force an immediate draw regardless.
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// Raw terminal-event channel capacity (bursts of pasted/typing events).
const KEY_CHANNEL_CAPACITY: usize = 128;

/// Grace period for cancelled runs to write statistics.json on quit.
const QUIT_GRACE: Duration = Duration::from_secs(5);

/// Streaming text accumulated between UI ticks (per run).
#[derive(Default)]
struct PendingDeltas {
    text: String,
    /// Raw delta count (the UI reports tokens, not flushes).
    count: u64,
    ts: String,
    turn: u32,
}

/// Replay buffered deltas through the reducer as one `LlmDelta` per run.
fn flush_pending_deltas(
    state: &mut State,
    pending: &mut std::collections::HashMap<u64, PendingDeltas>,
) {
    if pending.is_empty() {
        return;
    }
    for (run_id, p) in pending.drain() {
        if p.text.is_empty() {
            continue;
        }
        let effects = state.reduce(Action::UiMsg(UiMsg::RunEvent {
            run_id,
            event: lmhub_core::RunEvent::LlmDelta {
                ts: p.ts,
                turn: p.turn,
                text: p.text,
            },
        }));
        run_effects(state, effects);
        // The reducer counted one event; restore the true delta count.
        let extra = p.count.saturating_sub(1);
        if extra > 0 {
            if let Some(run) = state.runs.find_mut(run_id) {
                run.delta_count += extra;
            }
        }
    }
}

/// RAII terminal state: raw mode, alternate screen, mouse capture and
/// bracketed paste. `Drop` restores all of it — early `?` returns and panics
/// can no longer leave the user with a broken/raw terminal.
struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        use anyhow::Context as _;
        enable_raw_mode()
            .context("TUI requires an interactive terminal (run inside a real tty)")?;
        let mut guard = Self { active: true };
        let mut stdout = std::io::stdout();
        // Bracketed paste: pasted text arrives as a single `Event::Paste`
        // instead of a burst of key events (which would trigger app-level
        // bindings like `q` quit or `x` bulk-run from pasted content).
        if let Err(e) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            guard.restore();
            return Err(anyhow::Error::new(e).context("entering alternate screen failed"));
        }
        Ok(guard)
    }

    /// Idempotent: a second call is a no-op (explicit restore + Drop).
    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut stdout = std::io::stdout();
        // Order matters: disable input modes before leaving the alt screen.
        let _ = execute!(
            stdout,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Restore the terminal *before* the default hook prints the panic, and put
/// the panic into the log file.
///
/// This intentionally also fires for panics the agent loop catches and turns
/// into error results: restoring the terminal early is harmless compared to
/// a corrupted screen, and the run's statistics are still written.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut stdout = std::io::stdout();
        let _ = execute!(
            stdout,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
}

pub async fn run_tui(ctx: TuiContext) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let _guard = TerminalGuard::enter()?;
    install_panic_hook();

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend).context("terminal backend init failed")?;

    // UI channel is owned by the app so handlers can spawn async work.
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiMsg>();
    let (key_tx, mut key_rx) = mpsc::channel::<Event>(KEY_CHANNEL_CAPACITY);

    // Blocking input reader on its own thread; forwards raw events.
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if key_tx.blocking_send(ev).is_err() {
                break;
            }
        }
    });

    let mut state = State::new(ctx, ui_tx);
    // Auto-load models for the initially selected provider.
    let initial_effects = state.request_models(false);
    run_effects(&mut state, initial_effects);

    let mut tick = tokio::time::interval(TICK_INTERVAL);
    // Geometry of the last drawn frame — consumed by mouse click mapping.
    let mut layout = view::RenderInfo::default();

    // Delta coalescing: streaming text is accumulated per run and flushed on
    // the next tick (or when any non-delta message arrives), so a fast
    // provider cannot force a reducer pass + redraw per token.
    let mut pending_deltas: std::collections::HashMap<u64, PendingDeltas> =
        std::collections::HashMap::new();
    // Frame throttle: at most ~30 fps unless input forces an immediate draw.
    let mut last_draw = Instant::now() - MIN_FRAME_INTERVAL;
    let mut force_draw = true;

    let result = loop {
        if force_draw || last_draw.elapsed() >= MIN_FRAME_INTERVAL {
            // ratatui 0.30's draw returns CompletedFrame; the frame's
            // RenderInfo is captured into `layout` for mouse mapping by the
            // closure itself.
            terminal.draw(|f| layout = view::draw(f, &state))?;
            last_draw = Instant::now();
            force_draw = false;
        }
        tokio::select! {
            _ = tick.tick() => {
                flush_pending_deltas(&mut state, &mut pending_deltas);
                force_draw = true;
            }
            ev = key_rx.recv() => match ev {
                Some(event) => {
                    flush_pending_deltas(&mut state, &mut pending_deltas);
                    handle_input(&mut state, &layout, event);
                    force_draw = true;
                }
                None => break Ok(()),
            },
            msg = ui_rx.recv() => match msg {
                Some(UiMsg::RunEvent { run_id, event }) => {
                    match event {
                        lmhub_core::RunEvent::LlmDelta { ts, turn, text } => {
                            let entry = pending_deltas.entry(run_id).or_default();
                            entry.text.push_str(&text);
                            entry.count += 1;
                            entry.ts = ts;
                            entry.turn = turn;
                        }
                        other => {
                            flush_pending_deltas(&mut state, &mut pending_deltas);
                            let effects = state.reduce(Action::UiMsg(UiMsg::RunEvent {
                                run_id,
                                event: other,
                            }));
                            run_effects(&mut state, effects);
                        }
                    }
                }
                Some(m) => {
                    flush_pending_deltas(&mut state, &mut pending_deltas);
                    if matches!(m, UiMsg::RunFinished { .. }) {
                        flush_pending_deltas(&mut state, &mut pending_deltas);
                    }
                    let effects = state.reduce(Action::UiMsg(m));
                    run_effects(&mut state, effects);
                    force_draw = true;
                }
                None => break Ok(()),
            },
        }
        if state.quit {
            break Ok(());
        }
    };

    // Force-quit with runs still winding down: give cancelled runs a short
    // grace period to write statistics.json before the tokio runtime is
    // dropped (dropping it would kill the agent tasks mid-write).
    let unfinished = state
        .runs
        .runs
        .iter()
        .filter(|r| r.status != state::RunSessionStatus::Finished)
        .count();
    if unfinished > 0 {
        let grace = tokio::time::timeout(QUIT_GRACE, async {
            loop {
                let still = state
                    .runs
                    .runs
                    .iter()
                    .filter(|r| r.status != state::RunSessionStatus::Finished)
                    .count();
                if still == 0 {
                    break;
                }
                match ui_rx.recv().await {
                    Some(msg) => {
                        let mut effects = state.reduce(Action::UiMsg(msg));
                        // Never start queued runs while quitting.
                        effects.retain(|e| !matches!(e, Effect::LaunchRun { .. }));
                        run_effects(&mut state, effects);
                    }
                    None => break,
                }
            }
        })
        .await;
        if grace.is_err() {
            tracing::warn!("force-quit: runs did not finish within 5s; dropping tasks");
        }
    }

    state.prefs.save(&state.prefs_path);
    // The TerminalGuard restores raw mode / alt screen / mouse / paste on
    // drop — including the error paths above.
    result
}

fn handle_input(state: &mut State, layout: &view::RenderInfo, event: Event) {
    let action = match event {
        Event::Key(key) => key_action(state, key),
        Event::Paste(text) => Some(Action::Paste(text)),
        Event::Mouse(m) => match m.kind {
            MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                view::mouse_action(state, layout, m.column, m.row)
            }
            MouseEventKind::ScrollUp => view::mouse_wheel_action(state, layout, m.column, m.row, 1),
            MouseEventKind::ScrollDown => {
                view::mouse_wheel_action(state, layout, m.column, m.row, -1)
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(action) = action {
        let effects = state.reduce(action);
        run_effects(state, effects);
    }
}

fn key_action(state: &mut State, key: KeyEvent) -> Option<Action> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    // Quit handling (incl. the q-vs-search decision) lives in
    // `keymap::dispatch` so it stays in one place.
    crate::dispatch(state, key)
}

/// Execute effects: spawn async work (results come back as UiMsg), run
/// fast inline work (history scan, prefs persistence).
fn run_effects(state: &mut State, effects: Vec<Effect>) {
    for effect in effects {
        match effect {
            Effect::FetchModels { provider, force } => {
                let provider = Arc::clone(&provider);
                let mdc = Arc::clone(&state.modelsdev);
                let tx = state.ui_tx.clone();
                let provider_id = provider.id().to_string();
                tokio::spawn(async move {
                    if force {
                        let _ = mdc.refresh().await; // fall back to stale cache below
                    }
                    let catalog =
                        lmhub_providers::resolve_model_catalog(provider.as_ref(), &mdc).await;
                    let snapshot = match mdc.load().await {
                        Ok(s) => Some(Arc::new(s)),
                        Err(e) => {
                            let _ = tx.send(UiMsg::Notice(format!(
                                "models.dev catalog unavailable: {e}"
                            )));
                            None
                        }
                    };
                    let _ = tx.send(UiMsg::ModelsReady {
                        requested_for: provider_id,
                        catalog: Box::new(catalog),
                        snapshot,
                    });
                });
            }
            Effect::LaunchRun { run_id } => {
                if let Some(spec) = build_agent_spec(state, run_id) {
                    spawn_run(state.ui_tx.clone(), run_id, spec);
                }
            }
            Effect::ScanHistory => {
                state.history.rows = crate::history::scan_history(&state.output_base);
                state.history.idx = state
                    .history
                    .idx
                    .min(state.history.rows.len().saturating_sub(1));
            }
            Effect::LoadSnapshot => {
                let mdc = Arc::clone(&state.modelsdev);
                let tx = state.ui_tx.clone();
                tokio::spawn(async move {
                    match mdc.load().await {
                        Ok(snapshot) => {
                            let _ = tx.send(UiMsg::SnapshotLoaded(Arc::new(snapshot)));
                        }
                        Err(e) => {
                            let _ = tx.send(UiMsg::Notice(format!(
                                "models.dev catalog unavailable: {e}"
                            )));
                        }
                    }
                });
            }
            Effect::SavePrefs => state.prefs.save(&state.prefs_path),
            Effect::SaveConfig => {
                let cfg = state.config.clone();
                let path = state.config_path.clone();
                let tx = state.ui_tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = cfg.save(&path) {
                        let _ = tx.send(UiMsg::Notice(format!("✖ could not save config: {e}")));
                    }
                });
            }
            Effect::SaveKey { provider_id, key } => {
                let store = std::sync::Arc::clone(&state.auth_store);
                let tx = state.ui_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let result = {
                        let mut store = store.lock().unwrap_or_else(|e| e.into_inner());
                        store.set_credential(&provider_id, lmhub_core::StoredCredential::api(key));
                        store.save()
                    };
                    let msg = match result {
                        Ok(()) => format!("saved key for {provider_id}"),
                        Err(e) => format!("✖ saving auth.json failed: {e}"),
                    };
                    let _ = tx.send(UiMsg::Notice(msg));
                });
            }
            Effect::RunCopilotFlow => {
                let tx = state.ui_tx.clone();
                let auth_store = std::sync::Arc::clone(&state.auth_store);
                tokio::spawn(async move {
                    let result = lmhub_providers::copilot::run_full_flow(&auth_store, |line| {
                        let _ = tx.send(UiMsg::Notice(line));
                    })
                    .await;
                    if let Err(e) = result {
                        let _ = tx.send(UiMsg::Notice(format!("✖ copilot: {e}")));
                    }
                });
            }
            Effect::OpenOutputDir(dir) => {
                #[cfg(target_os = "macos")]
                let opener = "open";
                #[cfg(not(target_os = "macos"))]
                let opener = "xdg-open";
                // Detached child, no inherited stdio, reaped off-thread so
                // the UI never blocks on the opener.
                match std::process::Command::new(opener)
                    .arg(&dir)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(mut child) => {
                        state.push_notice(format!("opened {}", dir.display()));
                        std::thread::spawn(move || {
                            let _ = child.wait();
                        });
                    }
                    Err(e) => state.push_notice(format!("✖ could not open {}: {e}", dir.display())),
                }
            }
        }
    }
}

/// Assemble the agent `RunSpec` for a session from state + config.
fn build_agent_spec(state: &State, run_id: u64) -> Option<lmhub_agent::RunSpec> {
    let run = state.runs.find(run_id)?;
    let cancel = run.cancel.clone()?;
    Some(lmhub_agent::RunSpec {
        provider: run.provider.clone(),
        family_override: run.model.family.clone(),
        model: run.model.clone(),
        reasoning: run.reasoning_level,
        system_prompt: run.system_prompt.clone(),
        task: run.task.clone(),
        output_base: state.output_base.clone(),
        run_dir: None,
        workspace_dir: None,
        run_id: None,
        pricing: run.pricing_ctx.clone(),
        enable_prompt_cache: true,
        max_turns: state.config.max_turns,
        max_output_tokens: state.config.max_output_tokens,
        max_history_tokens: state.config.max_history_tokens,
        tool_result_max_bytes: state.config.tool_result_max_bytes,
        deadline: state.config.run_timeout(),
        cancel,
        sandbox: lmhub_sandbox::SandboxConfig {
            allowed_commands: state.config.allowed_commands.clone(),
            command_timeout: state.config.command_timeout(),
            read_file_max_bytes: state.config.read_file_max_bytes,
            write_file_max_bytes: state.config.write_file_max_bytes,
            runtime: state.sandbox_runtime.clone(),
            allow_legacy_commands: state.config.legacy_commands_allowed(),
            walk_max_depth: state.config.walk_max_depth as usize,
            walk_max_entries: state.config.walk_max_entries as usize,
            run_as_uid: None,
            run_as_gid: None,
            home_dir: None,
            tmp_dir: None,
            capture_dir: None,
        },
    })
}

/// Bridge one agent run into tagged UI messages.
fn spawn_run(ui_tx: mpsc::UnboundedSender<UiMsg>, run_id: u64, spec: lmhub_agent::RunSpec) {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<lmhub_core::RunEvent>();
    let app_tx = ui_tx.clone();
    tokio::spawn(async move {
        let handle = tokio::spawn(lmhub_agent::execute(spec, Some(event_tx)));
        // Bridge agent events into UI messages, tagged with the run id.
        while let Some(event) = event_rx.recv().await {
            let _ = app_tx.send(UiMsg::RunEvent { run_id, event });
        }
        let outcome = handle.await;
        let result = match outcome {
            Ok(Ok(out)) => Ok(Box::new(out)),
            Ok(Err(e)) => Err(format!("run failed: {e}")),
            Err(join_err) => Err(format!("task panicked: {join_err}")),
        };
        let _ = app_tx.send(UiMsg::RunFinished { run_id, result });
    });
}

#[cfg(test)]
mod terminal_guard_tests {
    use super::*;

    #[test]
    fn restore_is_idempotent_and_deactivates() {
        let mut guard = TerminalGuard { active: true };
        guard.restore();
        assert!(!guard.active);
        // Second restore (e.g. explicit restore followed by Drop) is a no-op.
        guard.restore();
        assert!(!guard.active);
    }

    #[test]
    fn guard_drops_cleanly_while_unwinding() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _guard = TerminalGuard { active: true };
            panic!("simulated reducer panic");
        }));
        assert!(result.is_err(), "panic must propagate after guard drop");
    }
}
