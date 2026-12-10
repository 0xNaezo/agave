//! This module provides [`SlotReceiver`] structure.
use {solana_clock::Slot, std::time::Instant, thiserror::Error, tokio::sync::watch};

/// Receiver for slot updates from slot update services.
#[derive(Clone)]
pub struct SlotReceiver {
    slot: watch::Receiver<Slot>,
    leader_window_end: watch::Receiver<Option<Instant>>,
}

impl SlotReceiver {
    pub fn new(receiver: watch::Receiver<Slot>) -> Self {
        Self::with_leader_window_end(receiver, watch::channel(None).1)
    }

    pub(crate) fn with_leader_window_end(
        slot: watch::Receiver<Slot>,
        leader_window_end: watch::Receiver<Option<Instant>>,
    ) -> Self {
        Self {
            slot,
            leader_window_end,
        }
    }

    pub fn slot(&self) -> Slot {
        *self.slot.borrow()
    }

    /// Returns the estimated end of the current leader window, if known.
    pub fn leader_window_end(&self) -> Option<Instant> {
        *self.leader_window_end.borrow()
    }

    /// Waits for the slot to change. Leader window end updates do not wake it.
    pub async fn changed(&mut self) -> Result<(), SlotReceiverError> {
        self.slot
            .changed()
            .await
            .map_err(|_| SlotReceiverError::ChannelClosed)
    }
}

#[derive(Debug, Error)]
pub enum SlotReceiverError {
    #[error("Unexpectedly dropped a channel.")]
    ChannelClosed,
}
