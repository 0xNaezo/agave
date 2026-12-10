//! This module provides [`SlotUpdateService`] that is used to get slot updates using provided
//! stream.
use {
    crate::{
        experiment::{self, LeaderTrackingMode, LegacyRecentLeaderSlots},
        logging::info,
        node_address_service::{RecentLeaderSlots, SlotEvent, SlotReceiver},
    },
    futures::StreamExt,
    solana_clock::Slot,
    std::{pin::pin, time::Instant},
    thiserror::Error,
    tokio::{sync::watch, task::JoinHandle},
    tokio_util::sync::CancellationToken,
};

/// [`SlotUpdateService`] updates the current slot by subscribing to the slot updates using provided
/// stream.
pub struct SlotUpdateService {
    handle: Option<JoinHandle<Result<(), Error>>>,
    cancel: CancellationToken,
}

impl SlotUpdateService {
    /// Run the [`SlotUpdateService`].
    pub fn run(
        initial_current_slot: Slot,
        slot_update_stream: impl StreamExt<Item = SlotEvent> + Send + 'static,
        cancel: CancellationToken,
    ) -> Result<(SlotReceiver, Self), Error> {
        let mut recent_slots = RecentLeaderSlots::new(initial_current_slot, Instant::now());
        let mode = experiment::leader_tracking();
        let mut legacy_slots = LegacyRecentLeaderSlots::default();
        let (slot_sender, slot_receiver) = watch::channel(initial_current_slot);
        let (window_end_sender, window_end_receiver) = watch::channel(None::<Instant>);

        let cancel_clone = cancel.clone();

        let main_loop = async move {
            let mut slot_update_stream = pin!(slot_update_stream);
            let mut cached_estimated_slot = initial_current_slot;
            loop {
                tokio::select! {
                    Some(slot_event) = slot_update_stream.next() => {
                        recent_slots.record(slot_event.clone(), Instant::now());
                        let (estimated_slots, window_end) = match mode {
                            LeaderTrackingMode::Legacy => {
                                legacy_slots.record(slot_event);
                                (legacy_slots.estimate_current_slot(), None)
                            }
                            LeaderTrackingMode::NewNoSkip => (recent_slots.estimate_current_slot(), None),
                            LeaderTrackingMode::New => {
                                (recent_slots.estimate_current_slot(), recent_slots.leader_window_end())
                            }
                        };
                        window_end_sender.send_if_modified(|end| std::mem::replace(end, window_end) != window_end);

                        // Send update only if the estimated slot has advanced.
                        if estimated_slots > cached_estimated_slot && slot_sender.send(estimated_slots).is_err() {
                            info!("Stop SlotUpdateService: all slot receivers have been dropped.");
                            break;
                        }
                        cached_estimated_slot = estimated_slots;
                    }

                    _ = cancel.cancelled() => {
                        info!("LeaderTracker cancelled, exiting slot watcher.");
                        break;
                    }
                }
            }
            Ok(())
        };

        let handle = tokio::spawn(main_loop);

        Ok((
            SlotReceiver::with_leader_window_end(slot_receiver, window_end_receiver),
            Self {
                handle: Some(handle),
                cancel: cancel_clone,
            },
        ))
    }

    /// Shutdown the [`SlotUpdateService`].
    pub async fn shutdown(&mut self) -> Result<(), Error> {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.await??;
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    JoinError(#[from] tokio::task::JoinError),

    #[error("Failed to initialize WebsocketSlotUpdateService.")]
    InitializationFailed,
}

#[cfg(test)]
mod tests {
    use {super::*, futures::stream};

    #[tokio::test]
    async fn test_publishes_leader_window_end() {
        let events = stream::iter([SlotEvent::Start(100), SlotEvent::Start(101)]);
        let (mut receiver, mut service) =
            SlotUpdateService::run(99, events, CancellationToken::new()).unwrap();
        while receiver.slot() < 101 {
            receiver.changed().await.unwrap();
        }
        assert!(receiver.leader_window_end().is_some());
        service.shutdown().await.unwrap();
    }
}
