//! Arena backend/worker foundation (Phase 0).
//!
//! Batch 1 ships the CLI surface, domain/contract types, task prompts and the
//! three object-store clients. Batch 2 adds the Phase 0 worker (mock provider),
//! source/manifest export packaging and secret/preview validation. Later
//! batches add the database/queue, Docker lifecycle, LLM proxy and HTTP API.

pub mod cli;
pub mod config;
pub mod export;
pub mod metrics;
pub mod s3;
pub mod secrets;
pub mod tasks;
pub mod types;
pub mod worker;
