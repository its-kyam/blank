use std::time::{Duration, Instant};

struct TimerEntry {
    token: u64,
    deadline: Instant,
    rounds: u64,
}

pub(super) struct TimerWheel {
    start: Instant,
    tick: Duration,
    cursor: u64,
    slots: Vec<Vec<TimerEntry>>,
}

impl TimerWheel {
    pub(super) fn new(tick: Duration, slot_count: usize) -> Self {
        let tick = tick.max(Duration::from_nanos(1));
        let slot_count = slot_count.max(1);
        Self {
            start: Instant::now(),
            tick,
            cursor: 0,
            slots: (0..slot_count).map(|_| Vec::new()).collect(),
        }
    }

    pub(super) fn schedule(&mut self, token: u64, deadline: Instant) {
        let target_tick = self
            .tick_at_floor(deadline)
            .max(self.cursor.saturating_add(1));
        let slot_count = self.slots.len() as u64;
        let rounds = target_tick.saturating_sub(self.cursor).saturating_sub(1) / slot_count;
        let entry = TimerEntry {
            token,
            deadline,
            rounds,
        };
        let slot = (target_tick % slot_count) as usize;
        self.slots[slot].push(entry);
    }

    pub(super) fn cancel(&mut self, token: u64) {
        for slot in &mut self.slots {
            slot.retain(|entry| entry.token != token);
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.slots
            .iter()
            .flatten()
            .map(|entry| entry.deadline)
            .min()
    }

    pub(super) fn advance(&mut self, now: Instant) -> Vec<u64> {
        let target_tick = self.tick_at_floor(now);
        let slot_count = self.slots.len() as u64;
        let mut expired = Vec::new();

        while self.cursor < target_tick {
            self.cursor += 1;
            let slot = (self.cursor % slot_count) as usize;
            let entries = std::mem::take(&mut self.slots[slot]);

            for mut entry in entries {
                if entry.rounds > 0 {
                    entry.rounds -= 1;
                    self.slots[slot].push(entry);
                } else if entry.deadline <= now {
                    expired.push(entry.token);
                } else {
                    self.schedule(entry.token, entry.deadline);
                }
            }
        }

        expired
    }

    fn tick_at_floor(&self, instant: Instant) -> u64 {
        let elapsed = instant.saturating_duration_since(self.start);
        (elapsed.as_nanos() / self.tick.as_nanos()).min(u64::MAX as u128) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::TimerWheel;
    use std::time::Duration;

    #[test]
    fn expires_timers_after_their_deadline() {
        let mut wheel = TimerWheel::new(Duration::from_millis(1), 8);
        let start = wheel.start;
        wheel.schedule(7, start + Duration::from_millis(3));

        assert!(wheel.advance(start + Duration::from_millis(2)).is_empty());
        assert_eq!(wheel.advance(start + Duration::from_millis(3)), [7]);
    }

    #[test]
    fn tracks_wheel_revolutions_and_cancellation() {
        let mut wheel = TimerWheel::new(Duration::from_millis(1), 4);
        let start = wheel.start;
        wheel.schedule(11, start + Duration::from_millis(9));
        wheel.schedule(12, start + Duration::from_millis(2));
        wheel.cancel(12);

        assert!(wheel.advance(start + Duration::from_millis(8)).is_empty());
        assert_eq!(wheel.advance(start + Duration::from_millis(9)), [11]);
    }
}
