//! Contract fixtures for the public display schema.
//!
//! These fixtures are checked in so the display repo's `test:contract` can
//! validate the exact documents this repo produces. The tests here assert the
//! mapping from `statistics.json` to `result.json` byte-for-value (order
//! independent) and that the index/preview documents round-trip.

use lmhub_arena::metrics::{map_result, ResultContext};
use lmhub_arena::publish::stats_from_results;
use lmhub_arena::types::{
    AgentStatus, ArenaStatsV2, BuildStatus, DependencyCheck, IndexV2, PreviewManifest, ResultV2,
};
use lmhub_core::events::RunEvent;
use lmhub_core::stats::StatisticsDocument;
use serde_json::Value;

const STATISTICS: &str = include_str!("fixtures/statistics.json");
const EXPECTED_RESULT: &str = include_str!("fixtures/result.json");
const INDEX: &str = include_str!("fixtures/index.json");
const PREVIEW: &str = include_str!("fixtures/preview.json");
const STATS: &str = include_str!("fixtures/stats.json");
const RESULT_SCHEMA: &str = include_str!("fixtures/schema/result.v2.schema.json");
const INDEX_SCHEMA: &str = include_str!("fixtures/schema/index.v2.schema.json");
const PREVIEW_SCHEMA: &str = include_str!("fixtures/schema/preview.v1.schema.json");
const STATS_SCHEMA: &str = include_str!("fixtures/schema/stats.v2.schema.json");

fn fixture_events() -> Vec<RunEvent> {
    let mut events = Vec::new();
    for i in 0..10 {
        events.push(RunEvent::ToolCall {
            ts: format!("2026-12-01T12:00:{i:02}.000Z"),
            turn: 1,
            name: "write_file".into(),
            status: if i == 9 { "failed" } else { "success" }.into(),
            duration_ms: if i == 9 { 300 } else { 100 },
            metadata: serde_json::json!({"path": format!("app/page-{i}.tsx")}),
            error: (i == 9).then(|| "path escapes workspace".to_string()),
        });
    }
    for i in 0..2 {
        events.push(RunEvent::ToolCall {
            ts: format!("2026-12-01T12:01:{i:02}.000Z"),
            turn: 2,
            name: "run_command".into(),
            status: "success".into(),
            duration_ms: 200,
            metadata: serde_json::json!({"argv": ["pnpm", "build"]}),
            error: None,
        });
    }
    events.push(RunEvent::LlmResponse {
        ts: "2026-12-01T12:05:59.000Z".into(),
        turn: 18,
        duration_ms: 1000,
        usage_delta: Default::default(),
        stop_reason: "end_turn".into(),
    });
    events
}

fn fixture_context() -> ResultContext {
    ResultContext {
        export_run_id: "website_2026-12-01T12-00-00-000Z".into(),
        model: "gpt-5.5".into(),
        model_id: "gpt-5.5".into(),
        scenario: "website".into(),
        started_at: "2026-12-01T12:00:00.000Z".into(),
        finished_at: "2026-12-01T12:06:00.000Z".into(),
        max_turns: 30,
        queue_ms: 1_200,
        install_ms: 42_000,
        build_ms: 51_000,
        screenshot_ms: 8_000,
        build_status: BuildStatus::Success,
        build_exit_code: Some(0),
        preview_available: true,
        errors_log: vec![],
        events: fixture_events(),
        dependency_check: DependencyCheck::default(),
    }
}

#[test]
fn statistics_fixture_maps_to_the_expected_result_fixture() {
    let stats: StatisticsDocument = serde_json::from_str(STATISTICS).unwrap();
    let result = map_result(&stats, &fixture_context()).unwrap();
    let actual = serde_json::to_value(&result).unwrap();
    let expected: Value = serde_json::from_str(EXPECTED_RESULT).unwrap();
    assert_eq!(actual, expected);

    assert_eq!(result.status, AgentStatus::Completed);
    assert_eq!(result.agent_status, AgentStatus::Completed);
    assert!(result.success);
    assert_eq!(result.cost_usd, Some(0.42));
    assert_eq!(result.total_tool_calls, 12);
    assert_eq!(result.tools_called.len(), 2);
    assert_eq!(result.tool_stats[0].name, "write_file");
    assert_eq!(result.tool_stats[0].failed, 1);

    // The published document must also parse back into the contract type.
    let parsed: ResultV2 = serde_json::from_str(EXPECTED_RESULT).unwrap();
    assert_eq!(parsed, result);

    // finishedAt is the whole worker pipeline's end, not the agent loop's.
    assert_eq!(
        stats.finished_at.as_deref(),
        Some("2026-12-01T12:04:19.000Z")
    );
    let agent_started: jiff::Timestamp = stats.started_at.parse().unwrap();
    let agent_finished: jiff::Timestamp = stats.finished_at.as_deref().unwrap().parse().unwrap();
    assert_eq!(
        agent_finished.as_millisecond() - agent_started.as_millisecond(),
        stats.duration_ms.unwrap() as i64,
        "the statistics fixture must describe the agent interval it reports"
    );
    assert_eq!(result.finished_at, "2026-12-01T12:06:00.000Z");
    let started: jiff::Timestamp = result.started_at.parse().unwrap();
    let finished: jiff::Timestamp = result.finished_at.parse().unwrap();
    assert_eq!(
        finished.as_millisecond() - started.as_millisecond(),
        result.duration_ms as i64,
        "startedAt + durationMs must equal finishedAt"
    );
}

fn validate_schema(schema_text: &str, instance: &Value) {
    let schema: Value = serde_json::from_str(schema_text).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| error.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "schema validation failed: {errors:#?}\ninstance: {instance}"
    );
}

#[test]
fn fixtures_validate_against_the_checked_in_schema_mirror() {
    let result: Value = serde_json::from_str(EXPECTED_RESULT).unwrap();
    validate_schema(RESULT_SCHEMA, &result);

    let index: Value = serde_json::from_str(INDEX).unwrap();
    validate_schema(INDEX_SCHEMA, &index);

    let preview: Value = serde_json::from_str(PREVIEW).unwrap();
    validate_schema(PREVIEW_SCHEMA, &preview);

    let stats: Value = serde_json::from_str(STATS).unwrap();
    validate_schema(STATS_SCHEMA, &stats);
}

#[test]
fn unknown_pricing_stays_null_in_the_contract_document() {
    let mut stats: StatisticsDocument = serde_json::from_str(STATISTICS).unwrap();
    stats.pricing = lmhub_core::stats::PricingBlock::unavailable();
    let result = map_result(&stats, &fixture_context()).unwrap();
    assert_eq!(result.cost_usd, None);

    let value = serde_json::to_value(&result).unwrap();
    assert!(
        value.as_object().unwrap().contains_key("costUsd"),
        "the field must be present so consumers can distinguish null from absent"
    );
    assert!(value["costUsd"].is_null());
    assert!(!value["costUsd"].is_number());

    // The required null-cost case must remain a valid contract document.
    validate_schema(RESULT_SCHEMA, &value);
}

#[test]
fn index_fixture_round_trips_and_every_entry_has_scenario_ts() {
    let index: IndexV2 = serde_json::from_str(INDEX).unwrap();
    assert_eq!(
        index.runs[0].scenario_ts,
        "website_2026-12-01T12-00-00-000Z"
    );
    assert_eq!(
        index.runs[0].models[0].dir.as_deref(),
        Some("openai/gpt-5.5")
    );
    assert_eq!(
        index.runs[0].models[0].slug.as_deref(),
        Some("openai~gpt-5.5")
    );
    assert_eq!(
        index.runs[0].models[0].build_status,
        Some(BuildStatus::Success)
    );

    let round_trip = serde_json::to_value(&index).unwrap();
    let expected: Value = serde_json::from_str(INDEX).unwrap();
    assert_eq!(round_trip, expected);
}

#[test]
fn preview_fixture_round_trips() {
    let preview: PreviewManifest = serde_json::from_str(PREVIEW).unwrap();
    assert_eq!(preview.schema_version, 1);
    assert_eq!(preview.run_id, "website_2026-12-01T12-00-00-000Z");
    assert!(preview.static_export);
    assert_eq!(preview.build.status, BuildStatus::Success);

    let round_trip = serde_json::to_value(&preview).unwrap();
    let expected: Value = serde_json::from_str(PREVIEW).unwrap();
    assert_eq!(round_trip, expected);
}

#[test]
fn stats_fixture_is_generated_from_results_and_validates() {
    let result: ResultV2 = serde_json::from_str(EXPECTED_RESULT).unwrap();
    let stats = stats_from_results(std::slice::from_ref(&result), "2026-12-01T12:10:00.000Z");
    let actual = serde_json::to_value(&stats).unwrap();
    let expected: Value = serde_json::from_str(STATS).unwrap();
    assert_eq!(actual, expected);

    // The fixture must parse back into the contract type and validate.
    let parsed: ArenaStatsV2 = serde_json::from_str(STATS).unwrap();
    assert_eq!(parsed, stats);
    validate_schema(STATS_SCHEMA, &expected);
    assert_eq!(stats.tps[0].avg_tps, Some(69.4981));
    assert_eq!(result.duration_ms, 360_000);
    assert_eq!(result.phases.agent_ms, 259_000);
}

#[test]
fn stats_schema_allows_null_costs_and_omitted_optional_fields() {
    let result: ResultV2 = serde_json::from_str(EXPECTED_RESULT).unwrap();
    let mut unknown = result.clone();
    unknown.cost_usd = None;
    unknown.success = false;
    unknown.agent_status = AgentStatus::Error;
    unknown.status = AgentStatus::Error;
    let value = serde_json::to_value(stats_from_results(&[unknown], "t")).unwrap();
    assert!(value["cost"][0]["totalCost"].is_null());
    assert!(value["cost"][0]["costPerSuccess"].is_null());
    validate_schema(STATS_SCHEMA, &value);

    let mut no_tps = result;
    no_tps.phases.agent_ms = 0;
    no_tps.token_usage.cache_hit_rate = None;
    let value = serde_json::to_value(stats_from_results(&[no_tps], "t")).unwrap();
    assert!(value["tps"][0].get("avg_tps").is_none());
    assert!(value["tps"][0].get("max_tps").is_none());
    assert!(value["tps"][0].get("avg_cache_hit_rate").is_none());
    validate_schema(STATS_SCHEMA, &value);
}
