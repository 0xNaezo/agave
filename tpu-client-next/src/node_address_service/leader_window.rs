//! This module provides [`LeaderWindowProfile`] to estimate when the current leader window ends.
use {
    solana_leader_schedule::NUM_CONSECUTIVE_LEADER_SLOTS,
    std::{
        collections::VecDeque,
        time::{Duration, Instant},
    },
};

pub(crate) const SLOTS_PER_WINDOW: usize = NUM_CONSECUTIVE_LEADER_SLOTS.get();

const MAX_SAMPLES: usize = 32;
const MIN_SAMPLES: usize = 8;

// Typical mainnet slot durations and inter-window handoff, used until enough windows are learned.
const DEFAULT_FIRST_SLOT_DURATION: Duration = Duration::from_millis(150);
const DEFAULT_SLOT_DURATION: Duration = Duration::from_millis(200);
const DEFAULT_HANDOFF: Duration = Duration::from_millis(50);

// Shortest slot duration to learn; shorter ones come from burst delivery after a stall or
// reconnect.
const MIN_LEARNED_SLOT_DURATION: Duration = Duration::from_millis(10);

const MIN_PACE: f64 = 0.8;
const MAX_PACE: f64 = 2.5;

#[derive(Debug)]
pub struct LeaderWindowProfile {
    slot_samples: [VecDeque<Duration>; SLOTS_PER_WINDOW],
    handoff_samples: VecDeque<Duration>,
    slot_durations: [Duration; SLOTS_PER_WINDOW],
    handoff: Duration,
}

impl Default for LeaderWindowProfile {
    fn default() -> Self {
        Self {
            slot_samples: std::array::from_fn(|_| VecDeque::with_capacity(MAX_SAMPLES)),
            handoff_samples: VecDeque::with_capacity(MAX_SAMPLES),
            slot_durations: std::array::from_fn(|k| {
                if k == 0 {
                    DEFAULT_FIRST_SLOT_DURATION
                } else {
                    DEFAULT_SLOT_DURATION
                }
            }),
            handoff: DEFAULT_HANDOFF,
        }
    }
}

impl LeaderWindowProfile {
    pub fn learn(
        &mut self,
        slot_starts: [Instant; SLOTS_PER_WINDOW],
        window_end: Instant,
        prev_window_end: Option<Instant>,
    ) {
        let slot_ends = slot_starts.iter().skip(1).chain([&window_end]);
        let durations: Vec<Duration> = slot_starts
            .iter()
            .zip(slot_ends)
            .map(|(start, end)| end.saturating_duration_since(*start))
            .collect();
        if durations
            .iter()
            .any(|duration| *duration < MIN_LEARNED_SLOT_DURATION)
        {
            return;
        }

        for (samples, duration) in self.slot_samples.iter_mut().zip(durations) {
            push_sample(samples, duration);
        }
        if let Some(handoff) = prev_window_end
            .map(|prev_end| slot_starts[0].saturating_duration_since(prev_end))
            .filter(|handoff| !handoff.is_zero())
        {
            push_sample(&mut self.handoff_samples, handoff);
        }

        if self.slot_samples[0].len() >= MIN_SAMPLES {
            for (duration, samples) in self.slot_durations.iter_mut().zip(&self.slot_samples) {
                *duration = median(samples);
            }
        }
        if self.handoff_samples.len() >= MIN_SAMPLES {
            self.handoff = median(&self.handoff_samples);
        }
    }

    pub fn window_end(
        &self,
        slot_starts: &[Option<Instant>; SLOTS_PER_WINDOW],
        prev_window_end: Option<Instant>,
    ) -> Option<Instant> {
        let Some(last) = slot_starts.iter().rposition(Option::is_some) else {
            return prev_window_end?.checked_add(self.handoff.saturating_add(self.remaining(0)));
        };
        let pace = self.pace(slot_starts, last);
        let estimate = |k: usize| slot_starts[k]?.checked_add(self.remaining(k).mul_f64(pace));

        // Ignore slot 0 once a later slot starts because its duration is the least stable.
        // Slot updates can only be delayed, so the earliest estimate is the most accurate.
        (1..=last)
            .filter_map(estimate)
            .min()
            .or_else(|| estimate(last))
    }

    fn pace(&self, slot_starts: &[Option<Instant>; SLOTS_PER_WINDOW], last: usize) -> f64 {
        let (Some((first, Some(first_start))), Some(last_start)) = (
            slot_starts
                .iter()
                .enumerate()
                .take(last)
                .skip(1)
                .find(|(_, start)| start.is_some()),
            slot_starts[last],
        ) else {
            return 1.0;
        };
        let observed = last_start.saturating_duration_since(*first_start);
        let learned: Duration = self.slot_durations[first..last].iter().sum();
        (observed.as_secs_f64() / learned.as_secs_f64()).clamp(MIN_PACE, MAX_PACE)
    }

    fn remaining(&self, first: usize) -> Duration {
        self.slot_durations[first..].iter().sum()
    }
}

fn push_sample(samples: &mut VecDeque<Duration>, sample: Duration) {
    if samples.len() == MAX_SAMPLES {
        samples.pop_front();
    }
    samples.push_back(sample);
}

// Lower median: an early window end estimate is cheaper than a late one.
fn median(samples: &VecDeque<Duration>) -> Duration {
    let mut sorted: Vec<Duration> = samples.iter().copied().collect();
    sorted.sort_unstable();
    sorted[sorted.len().saturating_sub(1) / 2]
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    const NOMINAL: [u64; SLOTS_PER_WINDOW] = [150, 200, 200, 200];

    fn window(
        base: Instant,
        start_ms: u64,
        durations_ms: [u64; SLOTS_PER_WINDOW],
    ) -> ([Instant; SLOTS_PER_WINDOW], Instant) {
        let mut at = start_ms;
        let starts = durations_ms.map(|duration| {
            let start = base + Duration::from_millis(at);
            at += duration;
            start
        });
        (starts, base + Duration::from_millis(at))
    }

    fn observed(
        starts: [Instant; SLOTS_PER_WINDOW],
        last: usize,
    ) -> [Option<Instant>; SLOTS_PER_WINDOW] {
        std::array::from_fn(|k| (k <= last).then_some(starts[k]))
    }

    fn ms(base: Instant, instant: Option<Instant>) -> Option<u64> {
        instant.map(|instant| (instant.duration_since(base).as_secs_f64() * 1000.0).round() as u64)
    }

    #[test]
    fn test_nominal_window() {
        let base = Instant::now();
        let profile = LeaderWindowProfile::default();
        let (starts, _) = window(base, 1000, NOMINAL);
        for last in 0..SLOTS_PER_WINDOW {
            let end = profile.window_end(&observed(starts, last), None);
            assert_eq!(ms(base, end), Some(1750), "last observed slot {last}");
        }

        let prev_end = Some(base + Duration::from_millis(950));
        let end = profile.window_end(&[None; SLOTS_PER_WINDOW], prev_end);
        assert_eq!(ms(base, end), Some(1750));
        assert_eq!(profile.window_end(&[None; SLOTS_PER_WINDOW], None), None);
    }

    #[test]
    fn test_stretched_window() {
        let base = Instant::now();
        let profile = LeaderWindowProfile::default();
        let (starts, _) = window(base, 1000, [195, 260, 260, 260]);
        let expected = [1750, 1795, 1975, 1975];
        for (last, expected) in expected.into_iter().enumerate() {
            let end = profile.window_end(&observed(starts, last), None);
            assert_eq!(ms(base, end), Some(expected), "last observed slot {last}");
        }
    }

    #[test]
    fn test_long_first_slot_does_not_affect_pace() {
        let base = Instant::now();
        let profile = LeaderWindowProfile::default();
        let (starts, _) = window(base, 1000, [300, 200, 200, 200]);
        let expected = [1750, 1900, 1900, 1900];
        for (last, expected) in expected.into_iter().enumerate() {
            let end = profile.window_end(&observed(starts, last), None);
            assert_eq!(ms(base, end), Some(expected), "last observed slot {last}");
        }
    }

    #[test]
    fn test_missing_slot_start() {
        let base = Instant::now();
        let profile = LeaderWindowProfile::default();
        let (starts, _) = window(base, 1000, [150, 260, 260, 260]);
        let mut slot_starts = observed(starts, 3);
        slot_starts[1] = None;
        let end = profile.window_end(&slot_starts, None);
        assert_eq!(ms(base, end), Some(1930));

        slot_starts[3] = None;
        let end = profile.window_end(&slot_starts, None);
        assert_eq!(ms(base, end), Some(1810));
    }

    #[test]
    fn test_pace_is_clamped() {
        let base = Instant::now();
        let profile = LeaderWindowProfile::default();
        let (starts, _) = window(base, 1000, [150, 1000, 200, 200]);
        let end = profile.window_end(&observed(starts, 2), None);
        assert_eq!(ms(base, end), Some(1150 + 1500));

        let (starts, _) = window(base, 1000, [150, 50, 200, 200]);
        let end = profile.window_end(&observed(starts, 2), None);
        assert_eq!(ms(base, end), Some(1200 + 320));
    }

    #[test]
    fn test_learn_profile() {
        let base = Instant::now();
        let mut profile = LeaderWindowProfile::default();
        let durations = [150, 200, 200, 280];
        let mut prev_end = None;
        let mut start_ms = 1000;
        for _ in 0..MIN_SAMPLES {
            let (starts, end) = window(base, start_ms, durations);
            let estimate = profile.window_end(&observed(starts, 0), None);
            assert_eq!(ms(base, estimate), Some(start_ms + 750));
            profile.learn(starts, end, prev_end);
            prev_end = Some(end);
            start_ms += 830 + 80;
        }

        // Handoff has one sample less because the first window had no prev_end.
        let (starts, end) = window(base, start_ms, durations);
        let estimate = profile.window_end(&observed(starts, 0), None);
        assert_eq!(ms(base, estimate), Some(start_ms + 830));
        let estimate = profile.window_end(&[None; SLOTS_PER_WINDOW], prev_end);
        assert_eq!(ms(base, estimate), Some(start_ms - 80 + 50 + 830));

        profile.learn(starts, end, prev_end);
        let estimate = profile.window_end(&[None; SLOTS_PER_WINDOW], Some(end));
        assert_eq!(ms(base, estimate), Some(start_ms + 830 + 80 + 830));
    }

    #[test]
    fn test_learn_ignores_invalid_windows() {
        let base = Instant::now();
        let mut profile = LeaderWindowProfile::default();
        for i in 0..MIN_SAMPLES as u64 {
            let (mut starts, end) = window(base, 1000 * i, [150, 200, 200, 280]);
            starts[2] = starts[1];
            profile.learn(starts, end, None);
            // Events delivered in a burst.
            let (starts, end) = window(base, 1000 * i + 500, [1, 1, 1, 1]);
            profile.learn(starts, end, None);
        }
        let (starts, _) = window(base, 10_000, NOMINAL);
        let end = profile.window_end(&observed(starts, 0), None);
        assert_eq!(ms(base, end), Some(10_750));
    }

    #[test]
    fn test_median() {
        let samples = |values: &[u64]| -> VecDeque<Duration> {
            values.iter().copied().map(Duration::from_millis).collect()
        };
        assert_eq!(median(&samples(&[9, 1, 5])), Duration::from_millis(5));
        assert_eq!(median(&samples(&[10, 1, 3, 2])), Duration::from_millis(2));
    }
}
