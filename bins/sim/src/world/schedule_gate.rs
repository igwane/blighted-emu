// SPDX-License-Identifier: AGPL-3.0-or-later
//! The game data's schedules in the open world. An open world encounter whose spawner names a
//! schedule runs only while that schedule is open ([`nw_content::schedules`]); a game master
//! opens one on this sim for a test with `!schedule <schedule id> <hours>` (0 hours takes the
//! game master's opening back).
//!
//! **Observed** (game paks of build 25810808): each of the 57 world boss spawn group masters
//! holds a schedule constraint on its encounter spawner that names its boss's schedule
//! (`nw_world::level_script::SCHEDULE_CONSTRAINT_TYPE`). Before this gate the sim ran every
//! world boss of a place at once: the 12 encounters of `WorldBoss_SpawnGroup_BRIGHTWOOD_*`
//! stand at one point (9367, 5818), each with `auto_activate`.
//!
//! **Inferred**: an encounter that runs when its schedule closes runs to its end (as one out of
//! its time of day does, [`super::day_night`]); a game master's opening holds on this sim only.

use nw_world::level_script::ScheduleConstraint;

use super::SimWorld;
use crate::server::SERVER_EPOCH_UNIX_MS;

/// Milliseconds in one hour.
const MS_PER_HOUR: u64 = 3_600_000;
/// Milliseconds in one minute.
const MS_PER_MINUTE: u64 = 60_000;

impl SimWorld {
    /// The Unix milliseconds of the last tick's server time (a schedule's clock).
    pub(super) const fn unix_now_ms(&self) -> u64 {
        self.server_ms.saturating_add(SERVER_EPOCH_UNIX_MS)
    }

    /// Whether schedule `id` (any case) is open at `now_ms` (Unix ms): by the game data and the remote
    /// config, or by a game master's opening on this sim.
    pub(super) fn schedule_open(&self, id: &str, now_ms: u64) -> bool {
        if let Some(value) = crate::igw_events::override_of(id) {
            return value.active(now_ms);
        }
        self.content.schedules.is_open(id, now_ms)
            || self
                .schedule_openings
                .get(&id.to_lowercase())
                .is_some_and(|until_ms| now_ms < *until_ms)
    }

    /// Whether a quest of schedule `id` may be taken and kept at `now_ms` (Unix ms): always for
    /// a schedule that limits nothing ([`nw_content::schedules::Schedules::is_limited`], the
    /// cooldown schedules), else while the schedule is open.
    pub(super) fn schedule_admits(&self, id: &str, now_ms: u64) -> bool {
        if let Some(value) = crate::igw_events::override_of(id) {
            return value.active(now_ms);
        }
        !self.content.schedules.is_limited(id) || self.schedule_open(id, now_ms)
    }

    /// Whether a spawner with schedule constraint `constraint` spawns at `now_ms` (Unix ms): always with
    /// none; else while its schedule is open (closed for an inverted one).
    pub(super) fn schedule_allows(
        &self,
        constraint: Option<&ScheduleConstraint>,
        now_ms: u64,
    ) -> bool {
        constraint.is_none_or(|constraint| {
            self.schedule_open(&constraint.schedule, now_ms) != constraint.invert
        })
    }

    /// The `!schedule` answer: schedule `id` is open on this sim for `hours` from `now_ms` (Unix ms; 0:
    /// the game master's opening is taken back), and whether it is open now.
    pub(super) fn open_schedule(&mut self, id: &str, hours: u64, now_ms: u64) -> String {
        if let Some(value) = crate::igw_events::override_of(id) {
            let state = if value.active(now_ms) { "open" } else { "closed" };
            return format!("schedule {id} is {state}; managed by live event settings");
        }
        let key = id.to_lowercase();
        if hours == 0 {
            self.schedule_openings.remove(&key);
        } else {
            let until_ms = now_ms.saturating_add(hours.saturating_mul(MS_PER_HOUR));
            self.schedule_openings.insert(key.clone(), until_ms);
        }
        let open_until = self
            .schedule_openings
            .get(&key)
            .copied()
            .filter(|until_ms| now_ms < *until_ms)
            .or_else(|| {
                self.content
                    .schedules
                    .window(id)
                    .filter(|window| window.holds(now_ms))
                    .map(|window| window.end_ms)
            });
        match open_until {
            Some(until_ms) => format!(
                "schedule {id} is open for {} more minutes",
                until_ms.saturating_sub(now_ms) / MS_PER_MINUTE
            ),
            None => format!("schedule {id} is closed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEDULE: &str = "Admiral2";
    const NOW_MS: u64 = 1_800_000_000_000;
    const TWO_HOURS: u64 = 2;

    fn constraint(invert: bool) -> ScheduleConstraint {
        ScheduleConstraint {
            schedule: SCHEDULE.to_owned(),
            invert,
        }
    }

    /// A world boss spawner spawns only while its schedule is open; a game master opens it for
    /// two hours, and 0 hours takes the opening back. An inverted constraint spawns while the
    /// schedule is closed; a spawner with none always spawns.
    #[test]
    fn a_scheduled_spawner_spawns_only_while_its_schedule_is_open() {
        let mut world = crate::world::tests::world_with_spawns(Vec::new());
        assert!(world.schedule_allows(None, NOW_MS));
        assert!(!world.schedule_allows(Some(&constraint(false)), NOW_MS));
        assert!(world.schedule_allows(Some(&constraint(true)), NOW_MS));
        assert_eq!(
            world.open_schedule("admiral2", TWO_HOURS, NOW_MS),
            "schedule admiral2 is open for 120 more minutes"
        );
        assert!(world.schedule_allows(Some(&constraint(false)), NOW_MS));
        assert!(!world.schedule_allows(Some(&constraint(true)), NOW_MS));
        assert!(
            !world.schedule_allows(Some(&constraint(false)), NOW_MS + TWO_HOURS * MS_PER_HOUR),
            "the opening ends after its hours"
        );
        assert_eq!(
            world.open_schedule(SCHEDULE, 0, NOW_MS),
            "schedule Admiral2 is closed"
        );
        assert!(!world.schedule_allows(Some(&constraint(false)), NOW_MS));
    }
}
