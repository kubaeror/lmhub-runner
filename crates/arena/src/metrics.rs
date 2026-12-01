//! Map the persisted `statistics.json` document to the public `result.json`.
//!
//! Mapping rules that must never drift (see docs/arena.md and the display
//! contract):
//!
//! - `status`/`agentStatus` come from the agent's terminal state
//!   (`statistics.status`), never from the admin run lifecycle.
//! - `success = agentStatus == completed && buildStatus == success`.
//! - `costUsd` is copied from `pricing.totalUsd`; an unknown price stays
//!   `null` (never a fabricated `0`).
//! - `finishedAt` is the worker pipeline's wall-clock end supplied by
//!   [`ResultContext`], not the agent loop's earlier `statistics.finishedAt`.
//!   It must equal `startedAt + durationMs` (queue excluded).
//! - `durationMs` excludes queue wait but includes install/build/screenshot;
//!   `phases` carries the queue wait separately.
//! - Tool statistics are aggregated from `events.jsonl` by tool name. The
//!   event log is the authority for per-tool ok/fail/duration/error samples;
//!   `statistics.json` remains the authority for the total call count.
//! - Error strings are redacted through the core engine and capped at 20.

use crate::types::{
    AgentStatus, BuildStatus, DependencyCheck, ResultBuild, ResultPhases, ResultTokenUsage,
    ResultV2, ToolCallCount, ToolErrorSample, ToolStat, RESULT_SCHEMA_VERSION,
};
use lmhub_core::events::RunEvent;
use lmhub_core::stats::{RunStatus as CoreRunStatus, StatisticsDocument};
use std::collections::BTreeMap;

/// Maximum number of redacted error lines published in `result.json`.
pub const MAX_PUBLISHED_ERRORS: usize = 20;
/// Maximum number of distinct error samples kept per tool.
pub const MAX_TOOL_ERROR_SAMPLES: usize = 20;

/// Worker-side measurements that statistics.json does not contain.
///
/// Queue wait and build/preview outcomes live in the database and worker
/// artifacts; the mapper takes them explicitly instead of guessing.
#[derive(Debug, Clone, Default)]
pub struct ResultContext {
    /// Public export id (`<scenario>_<timestamp>`), not the internal UUID.
    pub export_run_id: String,
    /// Display model name, e.g. `gpt-5.5`.
    pub model: String,
    /// Catalog model id, e.g. `gpt-5.5`.
    pub model_id: String,
    pub scenario: String,
    /// Wall-clock start of the whole worker pipeline. RFC3339 UTC millis.
    /// Together with `finished_at` this pins the public duration arithmetic.
    pub started_at: String,
    /// Wall-clock end of the whole worker pipeline, agent + install + build +
    /// screenshot (queue excluded). RFC3339 UTC millis.
    ///
    /// This is deliberately not `statistics.finishedAt`: the statistics
    /// document is finalized when the agent loop ends, before post-agent
    /// phases run. `startedAt + durationMs` must equal this instant.
    pub finished_at: String,
    pub max_turns: u64,
    pub queue_ms: u64,
    pub install_ms: u64,
    pub build_ms: u64,
    pub screenshot_ms: u64,
    pub build_status: BuildStatus,
    pub build_exit_code: Option<i32>,
    pub preview_available: bool,
    /// Raw `errors.log` lines; redacted and capped by the mapper.
    pub errors_log: Vec<String>,
    pub events: Vec<RunEvent>,
    pub dependency_check: DependencyCheck,
}

impl ResultContext {
    pub fn new(
        export_run_id: impl Into<String>,
        model: impl Into<String>,
        scenario: impl Into<String>,
    ) -> Self {
        let model = model.into();
        Self {
            export_run_id: export_run_id.into(),
            model_id: model.clone(),
            model,
            scenario: scenario.into(),
            ..Self::default()
        }
    }
}

/// Errors that make a public result impossible without inventing data.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum MetricsError {
    #[error("statistics.json is missing {field}; refusing to publish a partial result")]
    IncompleteStatistics { field: &'static str },
}

/// Convert a parsed v2 `statistics.json` into the public result document.
pub fn map_result(
    stats: &StatisticsDocument,
    ctx: &ResultContext,
) -> Result<ResultV2, MetricsError> {
    let started_at = parse_utc_millis(&ctx.started_at)
        .ok_or(MetricsError::IncompleteStatistics { field: "startedAt" })?;
    let finished_at =
        parse_utc_millis(&ctx.finished_at).ok_or(MetricsError::IncompleteStatistics {
            field: "finishedAt",
        })?;
    let agent_ms = stats
        .duration_ms
        .ok_or(MetricsError::IncompleteStatistics {
            field: "durationMs",
        })?;

    let agent_status = map_agent_status(stats.status);
    let build_status = ctx.build_status;
    let duration_ms = agent_ms
        .saturating_add(ctx.install_ms)
        .saturating_add(ctx.build_ms)
        .saturating_add(ctx.screenshot_ms);
    let expected_finish = started_at
        .as_millisecond()
        .saturating_add(i64::try_from(duration_ms).unwrap_or(i64::MAX));
    if finished_at.as_millisecond() != expected_finish {
        return Err(MetricsError::IncompleteStatistics {
            field: "finishedAt",
        });
    }
    let (tools_called, tool_stats) = aggregate_tools(&ctx.events);

    Ok(ResultV2 {
        schema_version: RESULT_SCHEMA_VERSION,
        model: ctx.model.clone(),
        model_id: ctx.model_id.clone(),
        scenario: ctx.scenario.clone(),
        run_id: ctx.export_run_id.clone(),
        started_at: ctx.started_at.clone(),
        finished_at: ctx.finished_at.clone(),
        duration_ms,
        turns_used: stats.performance.llm_requests,
        max_turns: ctx.max_turns,
        total_tool_calls: stats.tool_calls.total,
        tools_called,
        token_usage: ResultTokenUsage {
            prompt: stats.tokens.input,
            completion: stats.tokens.output,
            total: stats.tokens.total,
            cache_read_tokens: stats.tokens.cache_read,
            cache_write_tokens: stats.tokens.cache_write,
            cache_hit_rate: stats.tokens.cache_hit_ratio,
        },
        // Unknown pricing is null. Never coerce to 0.
        cost_usd: stats.pricing.total_usd,
        stop_reason: last_stop_reason(&ctx.events),
        success: ResultV2::compute_success(agent_status, build_status),
        status: agent_status,
        errors: published_errors(&ctx.errors_log),
        warnings_count: stats.warnings_count,
        agent_status,
        build_status,
        preview_available: ctx.preview_available,
        build: ResultBuild {
            install_ms: ctx.install_ms,
            build_ms: ctx.build_ms,
            exit_code: ctx.build_exit_code,
        },
        phases: ResultPhases {
            queue_ms: ctx.queue_ms,
            agent_ms,
            install_ms: ctx.install_ms,
            build_ms: ctx.build_ms,
            screenshot_ms: ctx.screenshot_ms,
            total_ms: duration_ms,
        },
        tool_stats,
        dependency_check: ctx.dependency_check.clone(),
    })
}

fn map_agent_status(status: CoreRunStatus) -> AgentStatus {
    match status {
        CoreRunStatus::Completed => AgentStatus::Completed,
        CoreRunStatus::Error => AgentStatus::Error,
        CoreRunStatus::Timeout => AgentStatus::Timeout,
        CoreRunStatus::Cancelled => AgentStatus::Cancelled,
        CoreRunStatus::LimitExceeded => AgentStatus::LimitExceeded,
    }
}

/// Parse a UTC RFC3339 instant at millisecond precision.
///
/// An empty default context is the dangerous case: publishing `startedAt: ""`
/// or `finishedAt: ""` would silently break the public interval. Sub-millisecond
/// precision is rejected because the public contract is millisecond-based.
fn parse_utc_millis(value: &str) -> Option<jiff::Timestamp> {
    if value.is_empty() || !(value.ends_with('Z') || value.ends_with("+00:00")) {
        return None;
    }
    match value.parse::<jiff::Timestamp>() {
        Ok(timestamp) if timestamp.as_nanosecond() % 1_000_000 == 0 => Some(timestamp),
        _ => None,
    }
}

#[derive(Debug, Default)]
struct ToolAccumulator {
    calls: u64,
    ok: u64,
    failed: u64,
    duration_ms_total: u64,
    duration_ms_max: u64,
    errors: BTreeMap<String, u64>,
}

/// Aggregate `ToolCall` events by tool name, deterministically.
fn aggregate_tools(events: &[RunEvent]) -> (Vec<ToolCallCount>, Vec<ToolStat>) {
    let mut by_name: BTreeMap<String, ToolAccumulator> = BTreeMap::new();
    for event in events {
        if let RunEvent::ToolCall {
            name,
            status,
            duration_ms,
            error,
            ..
        } = event
        {
            let acc = by_name.entry(name.clone()).or_default();
            acc.calls = acc.calls.saturating_add(1);
            if status == "success" {
                acc.ok = acc.ok.saturating_add(1);
            } else {
                acc.failed = acc.failed.saturating_add(1);
            }
            acc.duration_ms_total = acc.duration_ms_total.saturating_add(*duration_ms);
            acc.duration_ms_max = acc.duration_ms_max.max(*duration_ms);
            if let Some(message) = error {
                let scrubbed = lmhub_core::redact::scrub(message);
                let scrubbed = scrubbed.trim();
                if !scrubbed.is_empty() {
                    *acc.errors.entry(scrubbed.to_string()).or_insert(0) += 1;
                }
            }
        }
    }

    let mut tools_called: Vec<ToolCallCount> = by_name
        .iter()
        .map(|(name, acc)| ToolCallCount {
            name: name.clone(),
            count: acc.calls,
        })
        .collect();
    tools_called.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    let mut tool_stats: Vec<ToolStat> = by_name
        .into_iter()
        .map(|(name, acc)| {
            let mut errors: Vec<ToolErrorSample> = acc
                .errors
                .into_iter()
                .map(|(message, count)| ToolErrorSample { message, count })
                .collect();
            errors.sort_by(|a, b| {
                b.count
                    .cmp(&a.count)
                    .then_with(|| a.message.cmp(&b.message))
            });
            errors.truncate(MAX_TOOL_ERROR_SAMPLES);
            ToolStat {
                name,
                calls: acc.calls,
                ok: acc.ok,
                failed: acc.failed,
                duration_ms_total: acc.duration_ms_total,
                duration_ms_max: acc.duration_ms_max,
                errors,
            }
        })
        .collect();
    tool_stats.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));

    (tools_called, tool_stats)
}

fn last_stop_reason(events: &[RunEvent]) -> Option<String> {
    events.iter().rev().find_map(|event| match event {
        RunEvent::LlmResponse { stop_reason, .. } => Some(stop_reason.clone()),
        _ => None,
    })
}

fn published_errors(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|line| lmhub_core::redact::scrub(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .take(MAX_PUBLISHED_ERRORS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmhub_core::stats::{
        CacheBlock, ErrorsBlock, PerformanceBlock, PricingBlock, TokensBlock, ToolCallsBlock,
    };

    fn stats(total_usd: Option<f64>) -> StatisticsDocument {
        StatisticsDocument {
            schema_version: 2,
            status: CoreRunStatus::Completed,
            run_id: "internal-uuid".into(),
            provider: "openai".into(),
            provider_type: "openai".into(),
            family: "GPT".into(),
            model: "gpt-5.5".into(),
            reasoning: "high".into(),
            started_at: "2026-12-01T12:00:00.000Z".into(),
            finished_at: Some("2026-12-01T12:04:19.000Z".into()),
            duration_ms: Some(259_000),
            tokens: TokensBlock {
                input: 1_000,
                output: 100,
                reasoning: None,
                cache_read: Some(500),
                cache_write: None,
                total: 1_100,
                cache_hit_ratio: Some(0.5),
            },
            performance: PerformanceBlock {
                tokens_per_second: Some(12.0),
                llm_requests: 7,
                avg_llm_request_ms: Some(100),
                max_llm_request_ms: Some(200),
            },
            tool_calls: ToolCallsBlock {
                total: 3,
                successful: 2,
                failed: 1,
                success_ratio: Some(0.6667),
                failure_ratio: Some(0.3333),
            },
            cache: CacheBlock {
                enabled: true,
                provider_cache_supported: true,
                provider_cache_used: Some(true),
            },
            pricing: PricingBlock {
                total_usd,
                ..PricingBlock::unavailable()
            },
            errors: ErrorsBlock {
                count: 0,
                log_path: "errors.log".into(),
            },
            warnings_count: 2,
        }
    }

    fn event(name: &str, status: &str, duration_ms: u64, error: Option<&str>) -> RunEvent {
        RunEvent::ToolCall {
            ts: "2026-12-01T12:00:01.000Z".into(),
            turn: 1,
            name: name.into(),
            status: status.into(),
            duration_ms,
            metadata: serde_json::json!({}),
            error: error.map(str::to_string),
        }
    }

    fn context() -> ResultContext {
        let mut ctx = ResultContext::new("run_2026-12-01T12-00-00-000Z", "m", "s");
        ctx.started_at = "2026-12-01T12:00:00.000Z".into();
        ctx.finished_at = "2026-12-01T12:06:00.000Z".into();
        ctx.install_ms = 42_000;
        ctx.build_ms = 51_000;
        ctx.screenshot_ms = 8_000;
        ctx
    }

    #[test]
    fn unknown_pricing_stays_null() {
        let result = map_result(&stats(None), &context()).unwrap();
        assert_eq!(result.cost_usd, None);
        let value = serde_json::to_value(&result).unwrap();
        assert!(value["costUsd"].is_null());
        assert!(!value["costUsd"].is_number());
    }

    #[test]
    fn known_pricing_is_copied_verbatim() {
        let result = map_result(&stats(Some(0.42)), &context()).unwrap();
        assert_eq!(result.cost_usd, Some(0.42));
    }

    #[test]
    fn tool_stats_aggregate_by_name_with_errors_and_durations() {
        let events = vec![
            event("write_file", "success", 100, None),
            event("write_file", "failed", 300, Some("path escapes workspace")),
            event("write_file", "success", 200, None),
            event("run_command", "success", 50, None),
        ];
        let (called, stats) = aggregate_tools(&events);
        assert_eq!(
            called,
            vec![
                ToolCallCount {
                    name: "write_file".into(),
                    count: 3
                },
                ToolCallCount {
                    name: "run_command".into(),
                    count: 1
                }
            ]
        );
        let write = &stats[0];
        assert_eq!(write.name, "write_file");
        assert_eq!((write.calls, write.ok, write.failed), (3, 2, 1));
        assert_eq!(write.duration_ms_total, 600);
        assert_eq!(write.duration_ms_max, 300);
        assert_eq!(
            write.errors,
            vec![ToolErrorSample {
                message: "path escapes workspace".into(),
                count: 1
            }]
        );
    }

    #[test]
    fn duration_excludes_queue_and_sums_worker_phases() {
        let mut ctx = context();
        ctx.queue_ms = 1_200;
        ctx.install_ms = 42_000;
        ctx.build_ms = 51_000;
        ctx.screenshot_ms = 8_000;
        let result = map_result(&stats(Some(0.1)), &ctx).unwrap();
        assert_eq!(result.duration_ms, 360_000);
        assert_eq!(result.phases.total_ms, 360_000);
        assert_eq!(result.phases.queue_ms, 1_200);
        assert_eq!(result.phases.agent_ms, 259_000);
        assert_eq!(result.finished_at, "2026-12-01T12:06:00.000Z");
    }

    #[test]
    fn public_finish_uses_the_pipeline_end_not_the_statistics_end() {
        let doc = stats(Some(0.1));
        let statistics_finished = doc.finished_at.clone().unwrap();
        let ctx = context();
        let result = map_result(&doc, &ctx).unwrap();
        assert_eq!(result.finished_at, ctx.finished_at);
        assert_ne!(
            result.finished_at, statistics_finished,
            "the public finish must include post-agent phases"
        );
    }

    #[test]
    fn errors_are_redacted_and_capped() {
        let lines: Vec<String> = (0..25).map(|i| format!("error {i}")).collect();
        let mut ctx = context();
        ctx.errors_log = lines;
        let result = map_result(&stats(Some(0.1)), &ctx).unwrap();
        assert_eq!(result.errors.len(), MAX_PUBLISHED_ERRORS);
        assert_eq!(result.errors[0], "error 0");
        assert_eq!(result.errors[19], "error 19");
    }

    #[test]
    fn invalid_pipeline_finish_is_rejected() {
        let doc = stats(Some(0.1));
        let err = map_result(&doc, &ResultContext::default()).unwrap_err();
        assert_eq!(
            err,
            MetricsError::IncompleteStatistics { field: "startedAt" },
            "the default context must never publish an empty startedAt"
        );
        for bad in [
            "",
            "not-a-timestamp",
            "2026-12-01T12:06:00.123456Z",
            "2026-12-01T13:06:00+01:00",
        ] {
            let mut ctx = context();
            ctx.finished_at = bad.into();
            let err = map_result(&doc, &ctx).unwrap_err();
            assert_eq!(
                err,
                MetricsError::IncompleteStatistics {
                    field: "finishedAt"
                },
                "finished_at {bad:?} must be rejected"
            );
        }
        let mut ctx = context();
        ctx.started_at = "not-a-timestamp".into();
        assert_eq!(
            map_result(&doc, &ctx).unwrap_err(),
            MetricsError::IncompleteStatistics { field: "startedAt" }
        );
    }

    #[test]
    fn phase_sum_must_match_the_context_interval() {
        let doc = stats(Some(0.1));
        let ctx = context();
        let result = map_result(&doc, &ctx).unwrap();
        assert_eq!(result.started_at, "2026-12-01T12:00:00.000Z");
        assert_eq!(result.finished_at, "2026-12-01T12:06:00.000Z");
        assert_eq!(result.duration_ms, 360_000);
        let started: jiff::Timestamp = result.started_at.parse().unwrap();
        let finished: jiff::Timestamp = result.finished_at.parse().unwrap();
        assert_eq!(
            finished.as_millisecond() - started.as_millisecond(),
            result.duration_ms as i64
        );

        let mut mismatched = context();
        mismatched.finished_at = "2026-12-01T12:06:01.000Z".into();
        assert_eq!(
            map_result(&doc, &mismatched).unwrap_err(),
            MetricsError::IncompleteStatistics {
                field: "finishedAt"
            }
        );
    }

    #[test]
    fn incomplete_statistics_are_rejected_instead_of_guessed() {
        let mut doc = stats(Some(0.1));
        doc.duration_ms = None;
        let err = map_result(&doc, &context()).unwrap_err();
        assert_eq!(
            err,
            MetricsError::IncompleteStatistics {
                field: "durationMs"
            }
        );
    }

    #[test]
    fn stop_reason_is_the_last_llm_response() {
        let mut events = vec![
            RunEvent::LlmResponse {
                ts: "t1".into(),
                turn: 1,
                duration_ms: 10,
                usage_delta: Default::default(),
                stop_reason: "tool_use".into(),
            },
            RunEvent::LlmResponse {
                ts: "t2".into(),
                turn: 2,
                duration_ms: 10,
                usage_delta: Default::default(),
                stop_reason: "end_turn".into(),
            },
        ];
        let result = map_result(
            &stats(Some(0.1)),
            &ResultContext {
                events: events.clone(),
                ..context()
            },
        )
        .unwrap();
        assert_eq!(result.stop_reason.as_deref(), Some("end_turn"));

        events.clear();
        let result = map_result(
            &stats(Some(0.1)),
            &ResultContext {
                events,
                ..context()
            },
        )
        .unwrap();
        assert_eq!(result.stop_reason, None);
    }
}
