//! Arena backend/worker foundation (Phase 0).
//!
//! Batch 1 ships the CLI surface, domain/contract types, task prompts and the
//! three object-store clients. Batch 2 adds the Phase 0 worker (mock provider),
//! source/manifest export packaging and secret/preview validation. Batch 3 adds
//! the Postgres repository, the Docker container lifecycle and the thin queue
//! orchestration. Batch 4 adds the Unix-socket LLM proxy and the worker-side
//! remote provider. Batch 5 adds publication to the three buckets, the public
//! index/stats documents and reindex repair. Batch 5c adds the authenticated
//! admin HTTP API, SSE, source download and the API-backed CLI. The queue
//! dispatcher is deliberately still a follow-up: `arena serve` starts the API
//! and proxy, and runs created through the API stay `queued` until dispatch
//! wiring lands.

pub mod api;
pub mod build;
pub mod cli;
pub mod config;
pub mod db;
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
