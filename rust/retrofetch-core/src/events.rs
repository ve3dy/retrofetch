//! Typed download/orchestrator progress events and broadcast event bus.

use tokio::sync::broadcast;

/// Default channel buffer capacity for [`EventBus`].
pub const DEFAULT_BUS_CAPACITY: usize = 1024;

/// Typed progress and lifecycle events emitted during catalog, verification, and download runs.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadEvent {
    GameStart {
        game: String,
        source: String,
        console: String,
        item_id: Option<String>,
    },
    GameBytes {
        game: String,
        downloaded: u64,
        total: u64,
        item_id: Option<String>,
        speed_bps: Option<u64>,
        eta_seconds: Option<u64>,
        seeds: Option<u32>,
        peers: Option<u32>,
    },
    GameStage {
        game: String,
        stage: String,
        detail: Option<String>,
        item_id: Option<String>,
    },
    GameDone {
        game: String,
        source: String,
        size: u64,
        sha1: Option<String>,
        item_id: Option<String>,
    },
    GameUnverified {
        game: String,
        source: String,
        reason: Option<String>,
        item_id: Option<String>,
    },
    GameFailed {
        game: String,
        reason: String,
        item_id: Option<String>,
    },
    GameSkipped {
        game: String,
        reason: String,
        filename: Option<String>,
        item_id: Option<String>,
    },
    GameCancelled {
        game: String,
        reason: Option<String>,
        item_id: Option<String>,
    },
    SourceDead {
        source: String,
        reason: String,
    },
    RateLimit {
        source: String,
        retry_after: f64,
    },
    CloudflareBlock {
        source: String,
        status: u16,
    },
    DatLoadStart {
        console: String,
        dat_name: String,
    },
    DatLoadDone {
        console: String,
        games_loaded: usize,
        status: String,
        detail: Option<String>,
    },
    ExtractionStart {
        filename: String,
        format: String,
    },
    ExtractionDone {
        filename: String,
        extracted_to: String,
    },
}

/// Broadcast-backed event bus supporting both async receivers and synchronous emission.
#[derive(Clone, Debug)]
pub struct EventBus {
    tx: broadcast::Sender<DownloadEvent>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// Create a new event bus with [`DEFAULT_BUS_CAPACITY`].
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_BUS_CAPACITY)
    }

    /// Create a new event bus with an explicit broadcast buffer capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Self { tx }
    }

    /// Subscribe to future events emitted on this bus.
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadEvent> {
        self.tx.subscribe()
    }

    /// Synchronously emit an event to all active subscribers.
    ///
    /// Returns the number of active receivers that received the event (0 if none).
    /// Never blocks or returns an error when there are no subscribers.
    pub fn emit(&self, event: DownloadEvent) -> usize {
        self.tx.send(event).unwrap_or(0)
    }

    /// Alias for [`EventBus::emit`].
    pub fn publish(&self, event: DownloadEvent) -> usize {
        self.emit(event)
    }

    /// Return the current number of active subscribers.
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_emit_delivers_to_multiple_subscribers() {
        let bus = EventBus::new();
        // Emitting with no subscribers is a safe no-op.
        assert_eq!(
            bus.emit(DownloadEvent::SourceDead {
                source: "archive_org".into(),
                reason: "503".into(),
            }),
            0
        );

        let mut rx1 = bus.subscribe();
        let mut rx2 = bus.subscribe();
        assert_eq!(bus.receiver_count(), 2);

        let ev = DownloadEvent::GameStart {
            game: "Super Mario Bros.".into(),
            source: "archive_org".into(),
            console: "nes".into(),
            item_id: Some("item-1".into()),
        };
        assert_eq!(bus.emit(ev.clone()), 2);
        assert_eq!(rx1.try_recv().unwrap(), ev);
        assert_eq!(rx2.try_recv().unwrap(), ev);
    }
}
