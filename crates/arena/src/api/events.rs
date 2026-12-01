//! Server-sent events for the admin API.
//!
//! The hub is deliberately a plain `tokio::sync::broadcast` channel: the
//! queue/worker slice will publish here when a run changes, and tests can
//! publish directly. The API itself publishes arena/cancel/retry changes so
//! the SSE contract is exercised before the dispatcher lands.
//!
//! Payloads are identical to the JSON sent over the wire; the `type` field is
//! duplicated as the SSE event name so both `EventSource` and a generic
//! `fetch` stream can dispatch on it.

use crate::types::ArenaStatus;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::Serialize;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast;

/// Default broadcast backlog. Slow clients receive a `lagged` comment and can
/// fall back to polling; the API never grows an unbounded per-client queue.
pub const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Heartbeat interval for idle SSE connections.
pub const SSE_HEARTBEAT: Duration = Duration::from_secs(15);

/// Reconnection delay sent as the first SSE frame.
pub const SSE_RETRY_MS: u64 = 3000;

/// Totals carried by `arena.updated`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SseTotals {
    pub runs: u64,
    pub finished: u64,
}

/// One event on the arena bus.
///
/// `arena_id` on log/finished variants is intentionally not serialized; it is
/// only used to route an event to the correct arena stream. The other two
/// variants carry `arenaId` as part of their public payload.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum ApiEvent {
    #[serde(rename = "arena.updated")]
    ArenaUpdated {
        #[serde(rename = "arenaId")]
        arena_id: String,
        status: ArenaStatus,
        totals: SseTotals,
    },
    #[serde(rename = "run.updated")]
    RunUpdated {
        #[serde(rename = "runId")]
        run_id: String,
        #[serde(rename = "arenaId")]
        arena_id: String,
        status: crate::types::RunStatus,
        #[serde(rename = "agentStatus")]
        agent_status: Option<crate::types::AgentStatus>,
        #[serde(rename = "buildStatus")]
        build_status: Option<crate::types::BuildStatus>,
        #[serde(rename = "previewAvailable")]
        preview_available: bool,
    },
    #[serde(rename = "run.log")]
    RunLog {
        #[serde(rename = "runId")]
        run_id: String,
        line: String,
        #[serde(skip)]
        arena_id: Option<String>,
    },
    #[serde(rename = "run.finished")]
    RunFinished {
        #[serde(rename = "runId")]
        run_id: String,
        status: crate::types::RunStatus,
        #[serde(skip)]
        arena_id: Option<String>,
    },
}

impl ApiEvent {
    /// Arena this event belongs to, when the payload needs filtering.
    pub fn arena_id(&self) -> Option<&str> {
        match self {
            Self::ArenaUpdated { arena_id, .. } | Self::RunUpdated { arena_id, .. } => {
                Some(arena_id)
            }
            Self::RunLog { arena_id, .. } | Self::RunFinished { arena_id, .. } => {
                arena_id.as_deref()
            }
        }
    }

    /// SSE event name (`arena.updated`, `run.log`, …).
    pub fn name(&self) -> &'static str {
        match self {
            Self::ArenaUpdated { .. } => "arena.updated",
            Self::RunUpdated { .. } => "run.updated",
            Self::RunLog { .. } => "run.log",
            Self::RunFinished { .. } => "run.finished",
        }
    }
}

/// Fan-out hub cloned into `ApiState` and shared with the future dispatcher.
#[derive(Clone)]
pub struct EventHub {
    sender: broadcast::Sender<ApiEvent>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new(EVENT_CHANNEL_CAPACITY)
    }
}

impl EventHub {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Subscribe to all future events. Used by the SSE handler and tests.
    pub fn subscribe(&self) -> broadcast::Receiver<ApiEvent> {
        self.sender.subscribe()
    }

    /// Publish an event. A missing subscriber is not an error.
    pub fn publish(&self, event: ApiEvent) {
        let _ = self.sender.send(event);
    }

    /// Number of live subscribers (health/test introspection).
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// Build the SSE response for one arena.
///
/// The first frame is `retry: 3000`; idle connections get an Axum keep-alive
/// comment every `heartbeat`. Events for other arenas — and malformed events
/// without an arena id — are dropped rather than broadcast to every stream.
pub fn arena_event_stream(
    hub: &EventHub,
    arena_id: String,
    heartbeat: Duration,
    request_id: String,
) -> Response {
    let receiver = hub.subscribe();
    let intro = futures::stream::once(async {
        Ok::<Event, Infallible>(Event::default().retry(Duration::from_millis(SSE_RETRY_MS)))
    });
    let stream = intro.chain(futures::stream::unfold(
        (receiver, arena_id, request_id),
        |(mut receiver, arena_id, request_id)| async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        match event.arena_id() {
                            Some(id) if id != arena_id => continue,
                            None => {
                                tracing::warn!(
                                    request_id = %request_id,
                                    event = event.name(),
                                    "dropping SSE event without an arena id"
                                );
                                continue;
                            }
                            Some(_) => {}
                        }
                        let payload = match serde_json::to_string(&event) {
                            Ok(payload) => payload,
                            Err(error) => {
                                tracing::error!(
                                    request_id = %request_id,
                                    %error,
                                    "arena SSE event is not serializable"
                                );
                                continue;
                            }
                        };
                        let frame = Event::default().event(event.name()).data(payload);
                        return Some((
                            Ok::<Event, Infallible>(frame),
                            (receiver, arena_id, request_id),
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        // A slow client missed events. A comment keeps the
                        // connection alive; the client polls for a full state
                        // snapshot instead of receiving stale deltas.
                        tracing::warn!(
                            request_id = %request_id,
                            skipped,
                            "arena SSE client lagged behind the event hub"
                        );
                        let frame = Event::default().comment("lagged");
                        return Some((
                            Ok::<Event, Infallible>(frame),
                            (receiver, arena_id, request_id),
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ));
    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(heartbeat.max(Duration::from_millis(1)))
            .text("keep-alive"),
    );
    let mut response = sse.into_response();
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    headers.insert(
        axum::http::header::HeaderName::from_static("x-accel-buffering"),
        axum::http::HeaderValue::from_static("no"),
    );
    headers.insert(
        axum::http::header::HeaderName::from_static("x-content-type-options"),
        axum::http::HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BuildStatus, RunStatus};

    #[test]
    fn arena_updated_serializes_to_the_public_shape() {
        let event = ApiEvent::ArenaUpdated {
            arena_id: "a1".into(),
            status: ArenaStatus::Running,
            totals: SseTotals {
                runs: 4,
                finished: 2,
            },
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "arena.updated");
        assert_eq!(value["arenaId"], "a1");
        assert_eq!(value["status"], "running");
        assert_eq!(value["totals"]["runs"], 4);
        assert_eq!(value["totals"]["finished"], 2);
    }

    #[test]
    fn run_updated_uses_null_for_unknown_statuses() {
        let event = ApiEvent::RunUpdated {
            run_id: "r1".into(),
            arena_id: "a1".into(),
            status: RunStatus::Running,
            agent_status: None,
            build_status: Some(BuildStatus::Success),
            preview_available: false,
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "run.updated");
        assert_eq!(value["status"], "running");
        assert!(value["agentStatus"].is_null());
        assert_eq!(value["buildStatus"], "success");
        assert_eq!(value["previewAvailable"], false);
    }

    #[test]
    fn run_log_and_finished_do_not_leak_the_internal_arena_id() {
        let log = ApiEvent::RunLog {
            run_id: "r1".into(),
            line: "hello".into(),
            arena_id: Some("a1".into()),
        };
        let value = serde_json::to_value(&log).unwrap();
        assert_eq!(value["type"], "run.log");
        assert_eq!(value["runId"], "r1");
        assert_eq!(value["line"], "hello");
        assert!(value.get("arenaId").is_none());

        let finished = ApiEvent::RunFinished {
            run_id: "r1".into(),
            status: RunStatus::Finished,
            arena_id: Some("a1".into()),
        };
        let value = serde_json::to_value(&finished).unwrap();
        assert_eq!(value["type"], "run.finished");
        assert_eq!(value["status"], "finished");
        assert!(value.get("arenaId").is_none());
    }

    #[test]
    fn event_names_match_serde_tags() {
        let events = [
            (
                ApiEvent::ArenaUpdated {
                    arena_id: "a".into(),
                    status: ArenaStatus::Queued,
                    totals: SseTotals {
                        runs: 0,
                        finished: 0,
                    },
                },
                "arena.updated",
            ),
            (
                ApiEvent::RunUpdated {
                    run_id: "r".into(),
                    arena_id: "a".into(),
                    status: RunStatus::Queued,
                    agent_status: None,
                    build_status: None,
                    preview_available: false,
                },
                "run.updated",
            ),
            (
                ApiEvent::RunLog {
                    run_id: "r".into(),
                    line: "l".into(),
                    arena_id: None,
                },
                "run.log",
            ),
            (
                ApiEvent::RunFinished {
                    run_id: "r".into(),
                    status: RunStatus::Finished,
                    arena_id: None,
                },
                "run.finished",
            ),
        ];
        for (event, name) in events {
            assert_eq!(event.name(), name);
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(value["type"], name);
        }
    }
}
