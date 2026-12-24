//! Whether the battery is running low: a unit whose base charges it slower
//! than a lit screen drains it (a long screen time-out, Keep screen on, the
//! Focus card's hold) would go down to where nlclient turns Wi-Fi off, near
//! 3.6 V, and out of Home Assistant's reach. Low, it is sooner dark
//! (ui::machine::Machine::battery_low) until it has charged.
//!
//! nlclient's log gives the voltage about every 30 s while awake ("vb
//! 3.92V", motion.rs), seen on the gen 3. Where the log has none, the device
//! bucket's battery_level is read as nlclient reports it. With neither,
//! nothing is known and nothing changes.

use std::time::Duration;

/// Low under this many volts,
pub const LOW: f64 = 3.75;
/// and no longer low over this many: in between, it stays what it was.
pub const CHARGED: f64 = 3.85;
/// How many readings in a row must agree: a load (the radio, the screen
/// lighting) pulls one down for a moment.
pub const AGREE: u8 = 3;
/// What a battery in a running unit can read; anything else is no reading.
const PLAUSIBLE: std::ops::RangeInclusive<f64> = 2.5..=5.0;
/// A bucket whose battery_level stands counts as another reading of it this
/// long after the last: it changes for many other reasons.
const STANDS: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub struct Battery {
    low: Option<bool>,
    /// What the last readings said, and how many in a row.
    saying: Option<(bool, u8)>,
    /// The log gives readings: the bucket's are left alone.
    logged: bool,
    /// The bucket's last reading counted, and when (since boot).
    bucket: Option<(f64, Duration)>,
}

impl Battery {
    /// Whether it is low; None before enough readings.
    pub fn low(&self) -> Option<bool> {
        self.low
    }

    /// A reading from nlclient's log, in volts; what `low` becomes, if that
    /// changes it.
    pub fn logged(&mut self, volts: f64) -> Option<bool> {
        if !PLAUSIBLE.contains(&volts) {
            return None;
        }
        self.logged = true;
        self.take(volts)
    }

    /// The device bucket's battery_level as the bucket changed at `now`.
    pub fn reported(&mut self, volts: f64, now: Duration) -> Option<bool> {
        if self.logged || !PLAUSIBLE.contains(&volts)
            || self.bucket.is_some_and(|(last, at)| last == volts && now.saturating_sub(at) < STANDS) {
            return None;
        }
        self.bucket = Some((volts, now));
        self.take(volts)
    }

    fn take(&mut self, volts: f64) -> Option<bool> {
        let says = if volts < LOW {
            true
        } else if volts > CHARGED || self.low.is_none() {
            false
        } else {
            // In between: as it was, and no step towards the other.
            self.saying = None;
            return None;
        };
        let agree = match self.saying {
            Some((said, n)) if said == says => n.saturating_add(1),
            _ => 1,
        };
        self.saying = Some((says, agree));
        if agree < AGREE || self.low == Some(says) {
            return None;
        }
        self.low = Some(says);
        self.low
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(readings: &[f64]) -> Option<bool> {
        let mut battery = Battery::default();
        for &volts in readings {
            battery.logged(volts);
        }
        battery.low()
    }

    #[test]
    fn low_and_charged_each_take_a_few_readings_in_a_row() {
        for (readings, want) in [
            (&[][..], None),
            (&[3.6, 3.6], None),
            (&[3.6, 3.6, 3.6], Some(true)),
            (&[3.9, 3.9, 3.9], Some(false)),
            (&[3.8, 3.8, 3.8], Some(false)),
            (&[3.9, 3.9, 3.9, 3.7, 3.9, 3.7, 3.7, 3.8, 3.7], Some(false)), // dips
            (&[3.9, 3.9, 3.9, 3.74, 3.74, 3.74], Some(true)),
            (&[3.75, 3.75, 3.75], Some(false)),
            (&[3.6, 3.6, 3.6, 3.8, 3.85, 3.8, 3.8], Some(true)), // not charged yet
            (&[3.6, 3.6, 3.6, 3.86, 3.86, 3.85, 3.86, 3.86], Some(true)),
            (&[3.6, 3.6, 3.6, 3.86, 3.86, 3.86], Some(false)),
        ] {
            assert_eq!(after(readings), want, "{readings:?}");
        }
    }

    #[test]
    fn it_says_only_as_it_changes() {
        let mut battery = Battery::default();
        let said: Vec<_> = [3.9, 3.9, 3.9, 3.9, 3.7, 3.7, 3.7, 3.7, 3.9, 3.9, 3.9].iter().filter_map(|&v| battery.logged(v)).collect();
        assert_eq!(said, [false, true, false]);
    }

    #[test]
    fn what_no_battery_reads_changes_nothing() {
        assert_eq!(after(&[0.0, 0.0, 0.0, 0.0]), None);
        assert_eq!(after(&[f64::NAN, f64::INFINITY, -3.7, 37.0]), None);
        assert_eq!(after(&[3.6, 0.0, 3.6, f64::NAN, 3.6]), Some(true), "nor breaks a run");
    }

    #[test]
    fn the_bucket_counts_where_the_log_says_nothing() {
        let s = Duration::from_secs;
        let mut battery = Battery::default();
        for (volts, at) in [(3.7, 0), (3.7, 1), (3.7, 29)] {
            assert_eq!(battery.reported(volts, s(at)), None, "one reading, however often the bucket changes");
        }
        battery.reported(3.69, s(5));
        assert_eq!(battery.reported(3.69, s(35)), Some(true), "it stands");

        battery.logged(3.9);
        for at in [100, 200, 300, 400] {
            assert_eq!(battery.reported(3.9, s(at)), None, "the log's readings from now on");
        }
        assert_eq!(battery.low(), Some(true));
    }
}
