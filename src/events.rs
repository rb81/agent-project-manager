//! In-process event bus for real-time Web UI updates and in-app notifications.

use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

/// A state-change event delivered to connected Web UI clients via SSE.
#[derive(Debug, Clone, Serialize)]
pub struct UiEvent {
    pub kind: String,
    pub project_path: Option<String>,
    pub title: String,
    pub detail: String,
    pub timestamp_ms: u64,
}

/// Broadcast channel for live workspace updates.
#[derive(Clone)]
pub struct EventBus {
    sender: broadcast::Sender<UiEvent>,
}

impl EventBus {
    /// Create a new event bus with a bounded buffer.
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(128);
        Self { sender }
    }

    /// Emit an event to all currently connected subscribers.
    pub fn emit(
        &self,
        kind: impl Into<String>,
        project_path: Option<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let _ = self.sender.send(UiEvent {
            kind: kind.into(),
            project_path,
            title: title.into(),
            detail: detail.into(),
            timestamp_ms,
        });
    }

    /// Subscribe to future events.
    pub fn subscribe(&self) -> broadcast::Receiver<UiEvent> {
        self.sender.subscribe()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}
