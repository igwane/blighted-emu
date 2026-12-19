// SPDX-License-Identifier: AGPL-3.0-or-later
//! The fixed 30 Hz tick (parent spec section 4.4, M4 spec section 7.1). Deadlines are computed
//! from the start time, so they do not drift. A late caller runs every due tick; ticks are never
//! skipped. The due count is computed in one step, so a caller that mixes two clocks gets a large
//! count at once instead of a long loop.

/// Ticks per second.
pub const TICKS_PER_SECOND: u64 = 30;
const MICROS_PER_SECOND: u64 = 1_000_000;

/// Ticks to run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueTicks {
    /// Ticks that are due; 0 before the next deadline.
    pub count: u64,
    /// Microseconds since the deadline of the first due tick; 0 when none is due.
    pub late_us: u64,
}

/// Deadlines of the fixed tick.
#[derive(Debug, Clone)]
pub struct TickClock {
    start_us: u64,
    next_tick: u64,
    /// The half tick ([`TickClock::half_deadline_us`]) that ran last.
    half_ran_us: Option<u64>,
}

impl TickClock {
    /// A clock whose first tick is due at `start_us`.
    pub const fn new(start_us: u64) -> Self {
        Self {
            start_us,
            next_tick: 0,
            half_ran_us: None,
        }
    }

    /// The deadline of tick `tick`: `start + floor(tick * 1 s / 30)`.
    fn deadline_us(&self, tick: u64) -> u64 {
        let offset =
            u128::from(tick) * u128::from(MICROS_PER_SECOND) / u128::from(TICKS_PER_SECOND);
        self.start_us
            .saturating_add(u64::try_from(offset).unwrap_or(u64::MAX))
    }

    /// The deadline of the next tick.
    pub fn next_deadline_us(&self) -> u64 {
        self.deadline_us(self.next_tick)
    }

    /// The half tick: the middle between the deadline of the last tick that ran and the next
    /// one (16.7 ms after a tick); `None` before the first tick.
    pub fn half_deadline_us(&self) -> Option<u64> {
        let last = self.next_tick.checked_sub(1)?;
        let (from, to) = (self.deadline_us(last), self.deadline_us(self.next_tick));
        Some(from + (to - from) / 2)
    }

    /// Whether the half tick is due at `now_us`: it is past and has not run yet. It counts as
    /// run. A caller asks only when no tick is due.
    pub fn half_due(&mut self, now_us: u64) -> bool {
        let half = self
            .half_deadline_us()
            .filter(|half| now_us >= *half && self.half_ran_us != Some(*half));
        self.half_ran_us = half.or(self.half_ran_us);
        half.is_some()
    }

    /// The ticks due at `now_us`; they count as run.
    pub fn due(&mut self, now_us: u64) -> DueTicks {
        let first = self.next_deadline_us();
        if now_us < first {
            return DueTicks {
                count: 0,
                late_us: 0,
            };
        }
        // deadline(n) <= since  <=>  n * 1 s < 30 * (since + 1)  <=>  n <= (30 * (since + 1) - 1) / 1 s
        let since = u128::from(now_us - self.start_us);
        let last_due =
            (u128::from(TICKS_PER_SECOND) * (since + 1) - 1) / u128::from(MICROS_PER_SECOND);
        let last_due = u64::try_from(last_due).unwrap_or(u64::MAX);
        let count = last_due + 1 - self.next_tick;
        self.next_tick = last_due + 1;
        DueTicks {
            count,
            late_us: now_us - first,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 5_000_000;
    const ONE_SECOND: u64 = 1_000_000;
    const ONE_DAY_SECONDS: u64 = 86_400;
    /// About 31 years: what a caller sees when it mixes a Unix-epoch time with a monotonic one.
    const FAR_YEARS_US: u64 = 1_000_000_000_000_000;
    /// Three deadlines (0, 33.3 and 66.7 ms) are past; the fourth (100 ms) is not.
    const LATE: u64 = 99_000;

    #[test]
    fn thirty_ticks_fall_in_each_second_without_drift() {
        let mut clock = TickClock::new(START);
        let mut total = 0;
        for step in 0..=ONE_SECOND / 1000 {
            total += clock.due(START + step * 1000).count;
        }
        assert_eq!(total, TICKS_PER_SECOND + 1);
        assert_eq!(clock.next_deadline_us(), START + ONE_SECOND + 33_333);
    }

    #[test]
    fn a_tick_on_time_is_not_late_and_a_day_has_no_drift() {
        let mut clock = TickClock::new(START);
        assert_eq!(
            clock.due(START),
            DueTicks {
                count: 1,
                late_us: 0
            }
        );
        let day = START + ONE_DAY_SECONDS * ONE_SECOND;
        assert_eq!(clock.due(day).count, TICKS_PER_SECOND * ONE_DAY_SECONDS);
        assert_eq!(clock.next_deadline_us(), day + 33_333);
    }

    #[test]
    fn a_far_time_from_another_clock_returns_at_once() {
        let mut clock = TickClock::new(START);
        let far = START + FAR_YEARS_US;
        let due = clock.due(far);
        assert!(due.count > TICKS_PER_SECOND * ONE_DAY_SECONDS);
        assert!(clock.next_deadline_us() > far);
    }

    #[test]
    fn the_half_tick_lies_between_the_last_tick_and_the_next() {
        const HALF_TICK_US: u64 = 16_666;
        let mut clock = TickClock::new(START);
        assert_eq!(clock.half_deadline_us(), None, "before the first tick");
        clock.due(START);
        assert_eq!(clock.half_deadline_us(), Some(START + HALF_TICK_US));
        clock.due(START + LATE);
        let next = clock.next_deadline_us();
        assert_eq!(clock.half_deadline_us(), Some(next - HALF_TICK_US - 1));
    }

    #[test]
    fn the_half_tick_runs_once_between_two_ticks() {
        const HALF_TICK_US: u64 = 16_666;
        let mut clock = TickClock::new(START);
        assert!(!clock.half_due(START), "before the first tick");
        clock.due(START);
        assert!(!clock.half_due(START + HALF_TICK_US - 1), "not yet");
        assert!(clock.half_due(START + HALF_TICK_US));
        assert!(!clock.half_due(START + HALF_TICK_US + 1), "it ran");
        clock.due(clock.next_deadline_us());
        assert!(
            clock.half_due(clock.next_deadline_us() - 1),
            "the next half tick"
        );
    }

    #[test]
    fn a_late_caller_runs_every_due_tick() {
        let mut clock = TickClock::new(START);
        assert_eq!(clock.due(START - 1).count, 0);
        let late = clock.due(START + LATE);
        assert_eq!(late.count, 3);
        assert_eq!(late.late_us, LATE);
        assert_eq!(clock.due(START + LATE + 1).count, 0);
    }
}
