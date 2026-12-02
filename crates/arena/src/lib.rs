//! Arena backend/worker foundation (Phase 0).
//!
//! Batch 1 ships the CLI surface, domain/contract types, task prompts and the
//! three object-store clients. Batch 2 adds the Phase 0 worker (mock provider),
//! source/manifest export packaging and secret/preview validation. Batch 3 adds
//! the Postgres repository, the Docker container lifecycle and the thin queue
//! orchestration. Batch 4 adds the Unix-socket LLM proxy and the worker-side
//! remote provider. Batch 5 adds publication to the three buckets, the public
//! index/stats documents and reindex repair. Batch 5c adds the authenticated
//! admin HTTP API, SSE, source download and the API-backed CLI. Batch 6 wires
//! the queue dispatcher: `arena serve` starts the API, proxy, startup recovery
//! and the worker loops that claim queued runs, publish their exports and
//! terminalize them.

pub mod api;
pub mod build;
pub mod cli;
pub mod config;
pub mod db;
pub mod dispatcher;
pub mod docker;
pub mod export;
pub mod llm_proxy;
pub mod metrics;
pub mod preview;
pub mod publish;
pub mod queue;
pub mod remote_provider;
pub mod s3;
pub mod secrets;
pub mod tasks;
pub mod types;
pub mod worker;
