//! Switches for comparing leader tracking modes on a live cluster. Not for production use.
//!
//! - `TPU_CLIENT_NEXT_LEADER_TRACKING` selects the [`LeaderTrackingMode`]: `legacy`,
//!   `new-no-skip` or `new` (default).
//! - `TPU_CLIENT_NEXT_SEND_MARGIN_MS` sets the margin of the skip rule in milliseconds (default
//!   100).
//!
//! Both are read once, on first use, and logged.
use {
    crate::{logging::info, node_address_service::SlotEvent},
    solana_clock::Slot,
    std::{collections::VecDeque, sync::LazyLock, time::Duration},
};

pub const LEADER_TRACKING_ENV: &str = "TPU_CLIENT_NEXT_LEADER_TRACKING";
pub const SEND_MARGIN_ENV: &str = "TPU_CLIENT_NEXT_SEND_MARGIN_MS";
const DEFAULT_SEND_MARGIN: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaderTrackingMode {
    /// Slot estimate as on master: the median of recent slot events. The current leader is never
    /// skipped.
    Legacy,
    /// New slot tracking without the window end estimate, so the current leader is never skipped.
    NewNoSkip,
    /// New slot tracking, and the current leader is skipped near the estimated end of its window.
    New,
}

static LEADER_TRACKING: LazyLock<LeaderTrackingMode> = LazyLock::new(|| {
    let mode = parse_leader_tracking(std::env::var(LEADER_TRACKING_ENV).ok().as_deref());
    info!("{LEADER_TRACKING_ENV}: {mode:?}");
    mode
});

static SEND_MARGIN: LazyLock<Duration> = LazyLock::new(|| {
    let margin = parse_send_margin(std::env::var(SEND_MARGIN_ENV).ok().as_deref());
    info!("{SEND_MARGIN_ENV}: {margin:?}");
    margin
});

pub fn leader_tracking() -> LeaderTrackingMode {
    *LEADER_TRACKING
}

pub fn send_margin() -> Duration {
    *SEND_MARGIN
}

// An invalid value panics, so a run never records data in a mode other than the requested one.
fn parse_leader_tracking(value: Option<&str>) -> LeaderTrackingMode {
    match value {
        None | Some("new") => LeaderTrackingMode::New,
        Some("new-no-skip") => LeaderTrackingMode::NewNoSkip,
        Some("legacy") => LeaderTrackingMode::Legacy,
        Some(other) => {
            panic!("{LEADER_TRACKING_ENV}={other}: expected legacy, new-no-skip or new")
        }
    }
}

fn parse_send_margin(value: Option<&str>) -> Duration {
    value.map_or(DEFAULT_SEND_MARGIN, |ms| {
        Duration::from_millis(ms.parse().unwrap_or_else(|_| {
            panic!("{SEND_MARGIN_ENV}={ms}: expected a number of milliseconds")
        }))
    })
}

// 48 chosen because it's unlikely that 12 leaders in a row will miss their slots
const MAX_SLOT_SKIP_DISTANCE: u64 = 48;

const RECENT_LEADER_SLOTS_CAPACITY: usize = 48;

/// `RecentLeaderSlots` as on master, used by [`LeaderTrackingMode::Legacy`].
#[derive(Debug, Default)]
pub(crate) struct LegacyRecentLeaderSlots(VecDeque<SlotEvent>);

impl LegacyRecentLeaderSlots {
    pub(crate) fn record(&mut self, slot_event: SlotEvent) {
        while self.0.len() > RECENT_LEADER_SLOTS_CAPACITY.saturating_sub(1) {
            self.0.pop_front();
        }
        self.0.push_back(slot_event);
    }

    // Estimate the current slot from recent slot notifications.
    #[allow(clippy::arithmetic_side_effects)]
    pub(crate) fn estimate_current_slot(&self) -> Slot {
        let mut recent_slots: Vec<SlotEvent> = self.0.iter().cloned().collect();
        assert!(
            !recent_slots.is_empty(),
            "method must be called after at least one record."
        );
        recent_slots.sort_by(|a, b| {
            a.slot()
                .cmp(&b.slot())
                .then_with(|| b.is_start().cmp(&a.is_start())) // true before false
        });

        // Validators can broadcast invalid blocks that are far in the future so check if the
        // current slot is in line with the recent progression.
        let max_index = recent_slots.len() - 1;
        let median_index = max_index / 2;
        let median_recent_slot = recent_slots[median_index].slot();
        let expected_current_slot = median_recent_slot + (max_index - median_index) as u64;
        let max_reasonable_current_slot = expected_current_slot + MAX_SLOT_SKIP_DISTANCE;

        let idx = recent_slots
            .iter()
            .rposition(|e| e.slot() <= max_reasonable_current_slot)
            .expect("no reasonable slot");

        let slot_event = &recent_slots[idx];
        if slot_event.is_start() {
            slot_event.slot()
        } else {
            slot_event.slot().saturating_add(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse() {
        assert_eq!(parse_leader_tracking(None), LeaderTrackingMode::New);
        assert_eq!(parse_leader_tracking(Some("new")), LeaderTrackingMode::New);
        assert_eq!(
            parse_leader_tracking(Some("new-no-skip")),
            LeaderTrackingMode::NewNoSkip
        );
        assert_eq!(
            parse_leader_tracking(Some("legacy")),
            LeaderTrackingMode::Legacy
        );
        assert!(std::panic::catch_unwind(|| parse_leader_tracking(Some("old"))).is_err());

        assert_eq!(parse_send_margin(None), DEFAULT_SEND_MARGIN);
        assert_eq!(parse_send_margin(Some("75")), Duration::from_millis(75));
        assert!(std::panic::catch_unwind(|| parse_send_margin(Some("75ms"))).is_err());
    }

    fn legacy(slots: &[Slot]) -> Slot {
        let mut recent = LegacyRecentLeaderSlots::default();
        for &slot in slots {
            recent.record(SlotEvent::Start(slot));
            recent.record(SlotEvent::End(slot));
        }
        recent.estimate_current_slot()
    }

    // The test of `RecentLeaderSlots` on master.
    #[test]
    fn test_legacy_recent_leader_slots() {
        let mut recent_slots: Vec<Slot> = (1..=12).collect();
        assert_eq!(legacy(&recent_slots), 13);
        recent_slots.reverse();
        assert_eq!(legacy(&recent_slots), 13);

        let mut recent_slots = LegacyRecentLeaderSlots::default();
        recent_slots.record(SlotEvent::Start(13));
        assert_eq!(recent_slots.estimate_current_slot(), 13);
        recent_slots.record(SlotEvent::Start(14));
        assert_eq!(recent_slots.estimate_current_slot(), 14);
        recent_slots.record(SlotEvent::Start(15));
        assert_eq!(recent_slots.estimate_current_slot(), 15);

        assert_eq!(
            legacy(&[0, 1 + MAX_SLOT_SKIP_DISTANCE]),
            2 + MAX_SLOT_SKIP_DISTANCE
        );
        assert_eq!(
            legacy(&[0, 2 + MAX_SLOT_SKIP_DISTANCE]),
            3 + MAX_SLOT_SKIP_DISTANCE
        );
        assert_eq!(legacy(&[1, 100]), 2);
        assert_eq!(legacy(&[1, 2, 100]), 3);
        assert_eq!(legacy(&[1, 2, 3, 100]), 4);
        assert_eq!(legacy(&[1, 2, 3, 99, 100]), 4);
    }
}
