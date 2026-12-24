//! Which of the readings in nlclient's log (motion.rs) go to Home Assistant,
//! and when. nlclient logs the light every few seconds while awake and the
//! backplate's power about every 30, and both flicker by a count or a
//! hundredth of a volt; each message costs the unit its radio and the time
//! awake for the broker's answer. So a reading goes out as it moves enough
//! to mean something, and both go out again on each connection to the broker
//! (Bridge::connected), which may have missed the last.

use std::time::Duration;

/// The input has moved once it is this far from the last published, in
/// hundredths of a volt.
const INPUT_MOVED: i32 = 15;
/// The light has moved once either count is this far from the last
/// published, and this share of it.
const LIGHT_MOVED: u32 = 3;
const LIGHT_MOVED_PERCENT: u32 = 15;
/// The light goes out at most this often,
const LIGHT_EVERY: Duration = Duration::from_secs(10);
/// and what it came to rest at, however small the move, within this long.
const LIGHT_SETTLES: Duration = Duration::from_secs(60);

/// The backplate's power: whether the unit has external power, and the
/// voltage on its terminals.
#[derive(Debug, Default)]
pub struct Power {
    last: Option<(bool, f32)>,
    published: Option<(bool, f32)>,
}

impl Power {
    /// Takes a reading; whether it is to be published (as `again` gives it).
    pub fn take(&mut self, external: bool, input: f32) -> bool {
        let hundredths = |volts: f32| (volts * 100.0).round() as i32;
        self.last = Some((external, input));
        let moved = self.published.is_none_or(|(was, at)| {
            was != external || (hundredths(at) - hundredths(input)).abs() >= INPUT_MOVED
        });
        if moved {
            self.published = self.last;
        }
        moved
    }

    /// The last reading, for a broker that may not have it.
    pub fn again(&mut self) -> Option<(bool, f32)> {
        self.published = self.last;
        self.last
    }
}

/// The ambient light sensor: visible and infrared, in its own counts.
/// Times are since boot, counting sleep.
#[derive(Debug, Default)]
pub struct Light {
    last: Option<(u32, u32)>,
    published: Option<((u32, u32), Duration)>,
    /// Since when the last reading has been other than the one published.
    adrift: Option<Duration>,
}

impl Light {
    /// Takes a reading at `now`; the one to publish, if any.
    pub fn take(&mut self, reading: (u32, u32), now: Duration) -> Option<(u32, u32)> {
        self.last = Some(reading);
        self.due(now)
    }

    /// The reading held back that is due at `now`, if any.
    pub fn due(&mut self, now: Duration) -> Option<(u32, u32)> {
        let last = self.last?;
        if let Some((published, at)) = self.published {
            if published == last {
                self.adrift = None;
                return None;
            }
            let adrift = *self.adrift.get_or_insert(now);
            let moved = moved(published.0, last.0) || moved(published.1, last.1);
            let settled = now.saturating_sub(adrift) >= LIGHT_SETTLES;
            if !settled && (!moved || now.saturating_sub(at) < LIGHT_EVERY) {
                return None;
            }
        }
        self.again(now)
    }

    /// The last reading, for a broker that may not have it.
    pub fn again(&mut self, now: Duration) -> Option<(u32, u32)> {
        let last = self.last?;
        self.published = Some((last, now));
        self.adrift = None;
        Some(last)
    }
}

/// Whether a count of light has moved from `from` by enough to say so.
fn moved(from: u32, to: u32) -> bool {
    let by = from.abs_diff(to);
    by >= LIGHT_MOVED && u64::from(by) * 100 >= u64::from(from) * u64::from(LIGHT_MOVED_PERCENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn the_input_goes_out_as_it_moves_and_external_power_at_once() {
        let mut power = Power::default();
        assert_eq!(power.again(), None);
        assert!(power.take(true, 10.97), "the first reading");
        for held in [11.01, 11.11, 10.83, 10.97] {
            assert!(!power.take(true, held), "{held} V");
        }
        assert!(power.take(true, 11.12));
        assert!(!power.take(true, 10.98), "from the last published, not the first");
        assert!(power.take(false, 10.98), "power lost, whatever the input says");
        assert!(power.take(false, 0.33));
        assert!(!power.take(false, 0.24));
        assert_eq!(power.again(), Some((false, 0.24)), "the last read, not the last sent");
        assert!(!power.take(false, 0.33), "and it counts as sent");
    }

    #[test]
    fn light_moves_by_three_counts_and_fifteen_percent() {
        for (from, to, want) in [(0, 2, false), (0, 3, true), (12, 14, false), (12, 15, true), (20, 17, true), (100, 114, false),
                                 (100, 115, true), (100, 85, true), (100, 86, false), (0, u32::MAX, true), (u32::MAX, 0, true)] {
            assert_eq!(moved(from, to), want, "{from} to {to}");
        }
    }

    #[test]
    fn light_goes_out_as_it_moves_at_most_every_ten_seconds() {
        let mut light = Light::default();
        assert_eq!(light.due(s(0)), None, "nothing read");
        assert_eq!(light.take((12, 19), s(100)), Some((12, 19)));
        assert_eq!(light.take((12, 19), s(105)), None);
        assert_eq!(light.take((40, 60), s(106)), None, "too soon after the last");
        assert_eq!(light.due(s(109)), None);
        assert_eq!(light.due(s(110)), Some((40, 60)), "with no new reading");
        assert_eq!(light.due(s(200)), None);
        assert_eq!(light.take((40, 80), s(201)), Some((40, 80)), "either count");
    }

    #[test]
    fn what_the_light_settles_at_goes_out_within_a_minute() {
        let mut light = Light::default();
        light.take((100, 100), s(0));
        assert_eq!(light.take((104, 100), s(20)), None, "too small to say at once");
        assert_eq!(light.take((105, 101), s(60)), None);
        assert_eq!(light.due(s(79)), None);
        assert_eq!(light.due(s(80)), Some((105, 101)), "a minute after it left what was sent");
        // Back at what was sent: nothing to say, and the minute starts over.
        assert_eq!(light.take((106, 101), s(100)), None);
        assert_eq!(light.take((105, 101), s(120)), None);
        assert_eq!(light.take((106, 101), s(170)), None);
        assert_eq!(light.due(s(229)), None);
        assert_eq!(light.due(s(230)), Some((106, 101)));
    }

    #[test]
    fn a_new_connection_gets_the_last_light() {
        let mut light = Light::default();
        assert_eq!(light.again(s(0)), None);
        light.take((100, 100), s(0));
        light.take((104, 100), s(20));
        assert_eq!(light.again(s(30)), Some((104, 100)));
        assert_eq!(light.due(s(500)), None, "and it counts as sent");
    }
}
