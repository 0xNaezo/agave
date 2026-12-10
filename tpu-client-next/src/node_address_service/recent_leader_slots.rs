//! This module provides [`RecentLeaderSlots`] to track recent leader slots.
use {
    crate::node_address_service::{
        SlotEvent,
        leader_window::{LeaderWindowProfile, SLOTS_PER_WINDOW},
    },
    solana_clock::Slot,
    std::{
        collections::BTreeMap,
        time::{Duration, Instant},
    },
};

const WINDOW: u64 = SLOTS_PER_WINDOW as u64;
/// Shortest plausible slot duration, used to reject slots too far in the future.
const MIN_SLOT_DURATION: Duration = Duration::from_millis(100);
/// Number of slots before the current one to keep events for.
const MAX_TRACKED_SLOTS: u64 = 64;
/// Consistent rejected events with increasing slots required to resync the current slot.
const RESYNC_EVENTS: usize = 3;
/// Time without the current slot advancing before a resync can trigger; longer than a skipped
/// leader window.
const RESYNC_AFTER: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct RecentLeaderSlots {
    starts: BTreeMap<Slot, Instant>,
    ends: BTreeMap<Slot, Instant>,
    current: (Slot, Instant),
    /// The highest slot of the current run of rejected events, when it was seen and the run length.
    rejected: Option<(Slot, Instant, usize)>,
    profile: LeaderWindowProfile,
}

impl RecentLeaderSlots {
    pub fn new(initial_slot: Slot, now: Instant) -> Self {
        Self {
            starts: BTreeMap::new(),
            ends: BTreeMap::new(),
            current: (initial_slot, now),
            rejected: None,
            profile: LeaderWindowProfile::default(),
        }
    }
}

impl RecentLeaderSlots {
    pub fn record(&mut self, slot_event: SlotEvent, at: Instant) {
        let cur = self.current.0;
        if !self.accept(slot_event.slot(), at) {
            return;
        }

        match slot_event {
            SlotEvent::Start(slot) => {
                if self.starts.contains_key(&slot) {
                    return;
                }

                self.starts.insert(slot, at);
                self.starts = self
                    .starts
                    .split_off(&cur.saturating_sub(MAX_TRACKED_SLOTS));

                if slot > self.current.0 {
                    self.current = (slot, at);
                    self.rejected = None;
                }
            }
            SlotEvent::End(slot) => {
                if self.ends.contains_key(&slot) {
                    return;
                }

                self.ends.insert(slot, at);

                if slot % WINDOW == WINDOW.saturating_sub(1) {
                    let w = slot.saturating_sub(WINDOW.saturating_sub(1));
                    let window = self.window_starts(w);
                    if window.iter().all(Option::is_some) {
                        let prev_window_end = self.prev_window_end(w);
                        self.profile
                            .learn(window.map(Option::unwrap), at, prev_window_end);
                    }
                }

                self.ends = self.ends.split_off(&cur.saturating_sub(MAX_TRACKED_SLOTS));

                let next_slot = slot.saturating_add(1);
                if next_slot > self.current.0 {
                    self.current = (next_slot, at);
                    self.rejected = None;
                }
            }
        }
    }

    /// Rejects a slot too far ahead of the current one to have started since, unless the stream
    /// stays ahead for at least [`RESYNC_EVENTS`] increasing slots and [`RESYNC_AFTER`] without
    /// the current slot advancing (e.g. a stale initial slot or a pause with slots shorter than
    /// [`MIN_SLOT_DURATION`]). Early shreds from a future leader cannot trigger this while the
    /// live stream keeps advancing the current slot within [`RESYNC_AFTER`].
    fn accept(&mut self, slot: Slot, at: Instant) -> bool {
        if is_reachable(self.current, slot, at) {
            return true;
        }
        let count = match self.rejected {
            Some((rejected_slot, rejected_at, count))
                if slot.saturating_add(WINDOW) >= rejected_slot
                    && is_reachable((rejected_slot, rejected_at), slot, at) =>
            {
                // Ignore duplicates or late completions without breaking the run.
                if slot <= rejected_slot {
                    return false;
                }
                count.saturating_add(1)
            }
            _ => 1,
        };
        if count >= RESYNC_EVENTS && at.saturating_duration_since(self.current.1) >= RESYNC_AFTER {
            return true;
        }
        self.rejected = Some((slot, at, count));
        false
    }

    fn window_starts(&self, first_slot: Slot) -> [Option<Instant>; SLOTS_PER_WINDOW] {
        std::array::from_fn(|k| {
            self.starts
                .get(&first_slot.saturating_add(k as u64))
                .copied()
        })
    }

    fn prev_window_end(&self, first_slot: Slot) -> Option<Instant> {
        self.ends.get(&first_slot.checked_sub(1)?).copied()
    }

    /// Estimates when the leader window containing the current slot ends.
    pub fn leader_window_end(&self) -> Option<Instant> {
        let first_slot = self.current.0.saturating_sub(self.current.0 % WINDOW);
        self.profile.window_end(
            &self.window_starts(first_slot),
            self.prev_window_end(first_slot),
        )
    }

    /// Returns the estimated current slot.
    pub fn estimate_current_slot(&self) -> Slot {
        self.current.0
    }
}

/// Returns whether `slot` could have started by `at` if `from.0` was current at `from.1`.
fn is_reachable(from: (Slot, Instant), slot: Slot, at: Instant) -> bool {
    let elapsed_slots = at
        .saturating_duration_since(from.1)
        .as_nanos()
        .checked_div(MIN_SLOT_DURATION.as_nanos())
        .and_then(|slots| u64::try_from(slots).ok())
        .unwrap_or(u64::MAX);
    slot <= from.0.saturating_add(WINDOW).saturating_add(elapsed_slots)
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    const NOMINAL: [u64; SLOTS_PER_WINDOW] = [150, 200, 200, 200];

    fn record(slots: &mut RecentLeaderSlots, base: Instant, events: Vec<(SlotEvent, u64)>) {
        for (event, at_ms) in events {
            slots.record(event, base + Duration::from_millis(at_ms));
        }
    }

    /// Milliseconds since `base`, rounded to hide floating point error of the pace.
    fn ms(base: Instant, instant: Option<Instant>) -> Option<u64> {
        instant.map(|instant| (instant.duration_since(base).as_secs_f64() * 1000.0).round() as u64)
    }

    /// Events of a leader window starting at `start_ms` with given slot durations. As observed on
    /// mainnet, each slot except the last one completes right after the next slot starts.
    fn window_events(
        first_slot: Slot,
        start_ms: u64,
        durations_ms: [u64; SLOTS_PER_WINDOW],
    ) -> Vec<(SlotEvent, u64)> {
        let mut events = vec![];
        let mut at = start_ms;
        for (k, duration) in durations_ms.into_iter().enumerate() {
            let slot = first_slot + k as u64;
            events.push((SlotEvent::Start(slot), at));
            at += duration;
            let completion_delay = u64::from(k + 1 < SLOTS_PER_WINDOW);
            events.push((SlotEvent::End(slot), at + completion_delay));
        }
        events.sort_by_key(|(_, at)| *at);
        events
    }

    #[test]
    fn test_nominal_window() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        assert_eq!(slots.estimate_current_slot(), 100);
        assert_eq!(slots.leader_window_end(), None);

        let expected = [
            (SlotEvent::Start(100), 1000, 100, 1750),
            (SlotEvent::Start(101), 1150, 101, 1750),
            // Slot completion arrives after the next slot starts and must not move the slot back.
            (SlotEvent::End(100), 1151, 101, 1750),
            (SlotEvent::Start(102), 1350, 102, 1750),
            (SlotEvent::End(101), 1351, 102, 1750),
            (SlotEvent::Start(103), 1550, 103, 1750),
            (SlotEvent::End(102), 1551, 103, 1750),
            // Completion of the last slot switches to the next leader window before it starts, and
            // its end is estimated from the end of the previous window.
            (SlotEvent::End(103), 1750, 104, 1750 + 50 + 750),
        ];
        for (event, at_ms, expected_slot, expected_end) in expected {
            let description = format!("{event:?} at {at_ms}");
            slots.record(event, base + Duration::from_millis(at_ms));
            assert_eq!(
                slots.estimate_current_slot(),
                expected_slot,
                "{description}"
            );
            assert_eq!(
                ms(base, slots.leader_window_end()),
                Some(expected_end),
                "{description}"
            );
        }
    }

    #[test]
    fn test_duplicate_events_are_ignored() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        record(
            &mut slots,
            base,
            vec![
                (SlotEvent::Start(100), 1000),
                (SlotEvent::Start(101), 1150),
                (SlotEvent::Start(101), 1300),
            ],
        );
        assert_eq!(slots.estimate_current_slot(), 101);
        assert_eq!(ms(base, slots.leader_window_end()), Some(1150 + 600));

        record(
            &mut slots,
            base,
            vec![(SlotEvent::End(100), 1151), (SlotEvent::End(100), 1400)],
        );
        assert_eq!(
            slots.ends.get(&100),
            Some(&(base + Duration::from_millis(1151)))
        );
    }

    #[test]
    fn test_far_future_slot_is_rejected() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        record(&mut slots, base, vec![(SlotEvent::Start(101), 100)]);

        record(&mut slots, base, vec![(SlotEvent::Start(200), 110)]);
        assert_eq!(slots.estimate_current_slot(), 101);
        assert!(!slots.starts.contains_key(&200));

        record(&mut slots, base, vec![(SlotEvent::Start(102), 300)]);
        assert_eq!(slots.estimate_current_slot(), 102);

        // After a long silence, for example a reconnect, the same jump is plausible. It is accepted
        // because the rejected event was not stored.
        record(&mut slots, base, vec![(SlotEvent::Start(200), 10_300)]);
        assert_eq!(slots.estimate_current_slot(), 200);
    }

    #[test]
    fn test_resync_to_stream_ahead() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(0, base);
        // Unrelated far future slots and repeated events for one slot do not confirm each other.
        record(
            &mut slots,
            base,
            vec![
                (SlotEvent::Start(1000), 10),
                (SlotEvent::Start(2000), 20),
                (SlotEvent::Start(3000), 30),
                (SlotEvent::End(3000), 40),
                (SlotEvent::Start(3000), 50),
            ],
        );
        assert_eq!(slots.estimate_current_slot(), 0);

        // A stream ahead moves the current slot once it has not advanced for RESYNC_AFTER. A
        // completion arriving after the next slot starts neither confirms nor breaks the run.
        let resync_ms = RESYNC_AFTER.as_millis() as u64;
        let mut slot = 5000;
        let mut at_ms = 100;
        while at_ms < resync_ms {
            record(
                &mut slots,
                base,
                vec![
                    (SlotEvent::Start(slot), at_ms),
                    (SlotEvent::End(slot - 1), at_ms + 1),
                ],
            );
            assert_eq!(slots.estimate_current_slot(), 0, "slot {slot} at {at_ms}");
            slot += 1;
            at_ms += 200;
        }
        record(&mut slots, base, vec![(SlotEvent::Start(slot), at_ms)]);
        assert_eq!(slots.estimate_current_slot(), slot);
    }

    #[test]
    fn test_live_stream_blocks_resync() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        // A future leader sends shreds for its slots early, between the events of a live stream.
        let windows = 2 * RESYNC_AFTER.as_millis() as u64 / 800;
        for window in 0..windows {
            let start_ms = 1000 + 800 * window;
            let mut events = window_events(100 + WINDOW * window, start_ms, NOMINAL);
            events.extend((0..WINDOW).map(|k| (SlotEvent::Start(20_000 + k), start_ms + 10)));
            events.sort_by_key(|(_, at)| *at);
            record(&mut slots, base, events);
        }
        assert_eq!(slots.estimate_current_slot(), 100 + WINDOW * windows);
        assert!(slots.starts.keys().all(|&slot| slot < 20_000));
    }

    #[test]
    fn test_resync_with_short_slots_after_pause() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        // With slots shorter than MIN_SLOT_DURATION, the stream outruns the guard after a pause.
        let mut at_ms = 0;
        for slot in 100..110 {
            record(&mut slots, base, vec![(SlotEvent::Start(slot), at_ms)]);
            at_ms += 50;
        }
        assert_eq!(slots.estimate_current_slot(), 109);

        let resync_ms = at_ms - 50 + RESYNC_AFTER.as_millis() as u64;
        at_ms += 2000;
        let mut slot = 150;
        while at_ms < resync_ms {
            record(&mut slots, base, vec![(SlotEvent::Start(slot), at_ms)]);
            assert_eq!(slots.estimate_current_slot(), 109, "slot {slot} at {at_ms}");
            slot += 1;
            at_ms += 50;
        }
        record(&mut slots, base, vec![(SlotEvent::Start(slot), at_ms)]);
        assert_eq!(slots.estimate_current_slot(), slot);
    }

    #[test]
    fn test_learn_window_profile() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        let durations = [150, 200, 200, 280];
        let handoff = 80;
        let mut start_ms = 1000;
        for window in 0..9 {
            let mut events = window_events(100 + WINDOW * window, start_ms, durations);
            let rest = events.split_off(1);
            record(&mut slots, base, events);
            // The defaults are used until 8 windows are learned.
            let expected_duration = if window < 8 { 750 } else { 830 };
            assert_eq!(
                ms(base, slots.leader_window_end()),
                Some(start_ms + expected_duration)
            );
            record(&mut slots, base, rest);
            start_ms += 830 + handoff;
        }

        // The handoff is learned from the end of the previous window, so it needs one more window.
        assert_eq!(slots.estimate_current_slot(), 136);
        let prev_window_end = start_ms - handoff;
        assert_eq!(
            ms(base, slots.leader_window_end()),
            Some(prev_window_end + handoff + 830)
        );
    }

    #[test]
    fn test_old_slots_are_pruned() {
        let base = Instant::now();
        let mut slots = RecentLeaderSlots::new(100, base);
        for window in 0..20 {
            let start_ms = 1000 + 800 * window;
            record(
                &mut slots,
                base,
                window_events(100 + WINDOW * window, start_ms, NOMINAL),
            );
        }
        assert_eq!(slots.estimate_current_slot(), 180);
        // Pruning lags the current slot by at most one window.
        let oldest = 180 - MAX_TRACKED_SLOTS - WINDOW;
        assert!(
            slots
                .starts
                .keys()
                .chain(slots.ends.keys())
                .all(|&slot| slot >= oldest)
        );

        record(&mut slots, base, vec![(SlotEvent::Start(100), 20_000)]);
        assert!(!slots.starts.contains_key(&100));
        assert_eq!(slots.estimate_current_slot(), 180);
    }
}
