//! Arena backend/worker foundation (Phase 0).
//!
//! Batch 1 ships the CLI surface, domain/contract types, task prompts and the
//! three object-store clients. Later batches add the database/queue, Docker
//! lifecycle, LLM proxy, worker pipeline and HTTP API.

pub mod cli;
pub mod config;
pub mod metrics;
pub mod s3;
pub mod tasks;
pub mod types;
