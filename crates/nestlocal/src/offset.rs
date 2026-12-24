//! Temperature offset: a Nest that reads warm or cold where it hangs (a
//! draught behind it, its own heat, the sun) regulates from its backplate's
//! reading plus an offset. The sum goes to nlclient the way a room
//! thermometer's reading does, as the stand-in sensor's (sensor/), so it
//! takes the -external-temperature option. At 0, the default, nothing is fed
//! and nlclient regulates as if this weren't here.
//!
//! This steers the heating, so what is fed is only ever:
//! - the backplate's own reading, from the "temp message" nlclient logs as
//!   each comes in, about one a minute (motion.rs). That is upstream of the
//!   stand-in, so an offset can't be added to its own sum; what the Nest
//!   shows is the stand-in's reading while that is selected. Nor is it the
//!   device bucket's backplate_temperature, which nlclient only reports as it
//!   crosses a half degree, hours apart in a steady room;
//! - a reading under -external-temperature-timeout (30 minutes) old, by when
//!   it was logged. Each counts anew, moved or not; when they stop, the last
//!   ages as a silent thermometer's does and nlclient goes back to the
//!   backplate by itself;
//! - while no thermometer outside the Nest gives readings (Home Assistant's,
//!   Zigbee's or Matter's): one that has within that same time goes first,
//!   and after a start it gets FIRST to be heard.
//!
//! A unit whose log has no such readings gets no offset (unheard).

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::logf;

/// Where it is kept on the unit.
const FILE: &str = "/media/data/fledge-temperature-offset";
/// The furthest offset either way, °C.
pub const MOST: f64 = 5.0;
/// What a backplate reads indoors, °C: anything else isn't fed.
const INDOORS: std::ops::RangeInclusive<f64> = 0.0..=45.0;
/// How long after nestlocal's start a room thermometer is waited for: Home
/// Assistant sends its reading at least every 10 minutes.
const FIRST: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Kept {
    offset: f64,
}

/// What to do with the stand-in sensor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Act {
    /// Give it this reading, °C, taken at this time since boot.
    Feed(f64, Duration),
    /// Take away the reading it has, and nlclient's choice of it.
    Stop,
}

#[derive(Debug, Default)]
struct Inner {
    offset: f64,
    /// When nestlocal started, since boot.
    started: Option<Duration>,
    /// The backplate's last reading, and when it was taken.
    backplate: Option<(f64, Duration)>,
    /// When a thermometer outside the Nest last gave a reading.
    outside: Option<Duration>,
    /// The stand-in's reading is from here.
    fed: bool,
    /// Said that the backplate's readings aren't in the log.
    said: bool,
}

pub struct Offset {
    file: Mutex<PathBuf>,
    inner: Mutex<Inner>,
}

impl Default for Offset {
    fn default() -> Offset {
        Offset::at(PathBuf::from(FILE))
    }
}

/// An offset as Home Assistant sends it: a number of °C within MOST.
fn parse(arg: &str) -> Result<f64, String> {
    arg.trim().parse::<f64>().ok().filter(|v| v.is_finite() && v.abs() <= MOST)
        .map(|v| (v * 100.0).round() / 100.0 + 0.0)
        .ok_or_else(|| format!("expected -{MOST} to {MOST} °C"))
}

impl Offset {
    /// Kept at `file`, as found there; 0 without one, or with one that can't
    /// be read or holds no such offset.
    pub fn at(file: PathBuf) -> Offset {
        let kept = crate::durable::read_json::<Kept>(&file).and_then(|kept| match kept {
            Some(Kept { offset }) => parse(&offset.to_string()).map_err(|e| format!("{}: {offset}: {e}", file.display())),
            None => Ok(0.0),
        });
        let offset = kept.unwrap_or_else(|e| {
            logf!("temperature offset: {e}: none until it is set again");
            0.0
        });
        Offset { file: Mutex::new(file), inner: Mutex::new(Inner { offset, ..Default::default() }) }
    }

    /// Kept at `file` from now on, as found there (tests: never the unit's).
    #[cfg(test)]
    pub fn move_to(&self, file: PathBuf) {
        *self.inner.lock().unwrap() = Offset::at(file.clone()).inner.into_inner().unwrap();
        *self.file.lock().unwrap() = file;
    }

    /// As if FIRST had passed since the start.
    #[cfg(test)]
    pub fn waited(&self) {
        self.inner.lock().unwrap().started = None;
    }

    /// The offset, °C.
    pub fn get(&self) -> f64 {
        self.inner.lock().unwrap().offset
    }

    /// nestlocal started at `now`.
    pub fn start(&self, now: Duration) {
        self.inner.lock().unwrap().started = Some(now);
    }

    /// Home Assistant set the offset: the backplate's last reading is fed
    /// anew with it, no younger for that.
    pub fn set(&self, arg: &str, now: Duration, timeout: Duration) -> Result<Option<Act>, String> {
        let offset = parse(arg)?;
        let bytes = serde_json::to_vec(&Kept { offset }).map_err(|e| e.to_string())?;
        crate::durable::replace(&self.file.lock().unwrap(), &bytes, 0o600).map_err(|e| e.to_string())?;
        let mut i = self.inner.lock().unwrap();
        i.offset = offset;
        if offset == 0.0 {
            return Ok(std::mem::take(&mut i.fed).then_some(Act::Stop));
        }
        Ok(i.feed(now, timeout))
    }

    /// The backplate read `celsius`, `at` since boot.
    pub fn backplate(&self, celsius: f64, at: Duration, now: Duration, timeout: Duration) -> Option<Act> {
        let mut i = self.inner.lock().unwrap();
        i.backplate = Some((celsius, at));
        i.feed(now, timeout)
    }

    /// A thermometer outside the Nest gave a reading: the stand-in's now.
    pub fn outside(&self, now: Duration) {
        let mut i = self.inner.lock().unwrap();
        i.outside = Some(now);
        i.fed = false;
    }

    /// Whether there is an offset but, FIRST after the start, no reading of
    /// the backplate's to add it to: true once.
    pub fn unheard(&self, now: Duration) -> bool {
        let mut i = self.inner.lock().unwrap();
        let waited = i.started.is_some_and(|at| now.saturating_sub(at) >= FIRST);
        let unheard = waited && i.offset != 0.0 && i.backplate.is_none() && !i.said;
        i.said |= unheard;
        unheard
    }
}

impl Inner {
    /// The feed there is to be at `now`, if any.
    fn feed(&mut self, now: Duration, timeout: Duration) -> Option<Act> {
        let recent = |at: Duration, within: Duration| now.saturating_sub(at) < within;
        let (celsius, at) = self.backplate.filter(|(celsius, at)| INDOORS.contains(celsius) && recent(*at, timeout))?;
        let outside = match self.outside {
            Some(at) => recent(at, timeout),
            None => self.started.is_some_and(|at| recent(at, FIRST)),
        };
        if self.offset == 0.0 || outside {
            return None;
        }
        self.fed = true;
        Some(Act::Feed(celsius + self.offset, at))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(1800);

    pub fn temp_file() -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("nestlocal-offset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("offset{}", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
    }

    /// Minutes since boot.
    fn m(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    /// Started at boot with `offset` set, past the wait for a thermometer.
    fn with(offset: &str) -> Offset {
        let o = Offset::at(temp_file());
        o.set(offset, m(0), TIMEOUT).unwrap();
        o
    }

    /// The backplate reads `celsius` at `at` minutes, and it's heard at once.
    fn read(o: &Offset, celsius: f64, at: u64) -> Option<Act> {
        o.backplate(celsius, m(at), m(at), TIMEOUT)
    }

    /// Fed `celsius`, taken `at` minutes after boot.
    fn fed(act: Option<Act>, celsius: f64, at: u64) -> bool {
        matches!(act, Some(Act::Feed(c, t)) if (c - celsius).abs() < 1e-9 && t == m(at))
    }

    #[test]
    fn without_an_offset_nothing_is_fed() {
        let o = Offset::at(temp_file());
        assert_eq!(o.get(), 0.0);
        for (celsius, at) in [(20.0, 60), (20.1, 61), (25.0, 62)] {
            assert_eq!(read(&o, celsius, at), None);
        }
        assert_eq!(o.set("0", m(63), TIMEOUT), Ok(None), "and nothing taken away");
    }

    #[test]
    fn the_offset_is_kept_and_what_is_no_offset_refused() {
        let file = temp_file();
        let o = Offset::at(file.clone());
        for (arg, want) in [("-1.5", -1.5), ("5", 5.0), ("-5.0", -5.0), ("0.56", 0.56), (" 0.3 ", 0.3), ("-0", 0.0)] {
            o.set(arg, m(0), TIMEOUT).unwrap();
            assert_eq!((o.get(), Offset::at(file.clone()).get()), (want, want), "{arg}");
        }
        o.set("0.7", m(0), TIMEOUT).unwrap();
        for bad in ["5.01", "-5.1", "nan", "inf", "-inf", "", "warm", "1,5"] {
            assert!(o.set(bad, m(0), TIMEOUT).is_err(), "{bad}");
        }
        assert_eq!((o.get(), Offset::at(file.clone()).get()), (0.7, 0.7), "as it was");
        for broken in [r#"{"offset": 0."#, r#"{"offset": 50}"#, r#"{"offset": null}"#, ""] {
            std::fs::write(&file, broken).unwrap();
            assert_eq!(Offset::at(file.clone()).get(), 0.0, "{broken}");
        }
    }

    #[test]
    fn each_reading_of_the_backplate_is_fed_with_the_offset_moved_or_not() {
        let o = with("-1.5");
        for (celsius, at) in [(21.71, 60), (21.71, 61), (21.69, 62), (20.21, 63), (21.71, 200)] {
            assert!(fed(read(&o, celsius, at), celsius - 1.5, at), "{celsius} at {at}");
        }
    }

    #[test]
    fn a_reading_counts_from_when_it_was_taken() {
        let o = with("1");
        assert!(fed(o.backplate(20.0, m(60), m(89), TIMEOUT), 21.0, 60), "read late, no younger for it");
        assert_eq!(o.backplate(20.0, m(60), m(90), TIMEOUT), None, "too old to feed");
        assert_eq!(o.set("2", m(91), TIMEOUT), Ok(None), "however the offset is set");
    }

    #[test]
    fn what_no_room_reads_is_not_fed() {
        let o = with("2");
        for bad in [f64::NAN, f64::INFINITY, -0.1, 45.1, -40.0] {
            assert_eq!(read(&o, bad, 60), None, "{bad}");
        }
        assert!(fed(read(&o, 20.0, 61), 22.0, 61));
    }

    #[test]
    fn a_room_thermometer_goes_first() {
        let o = with("1");
        // After a start it has a quarter of an hour to be heard.
        o.start(m(100));
        assert_eq!(read(&o, 20.0, 114), None);
        assert_eq!(o.set("1", m(114), TIMEOUT), Ok(None));
        assert!(fed(read(&o, 20.0, 115), 21.0, 115));
        o.outside(m(116));
        assert_eq!(read(&o, 20.2, 117), None);
        assert_eq!(o.set("2", m(118), TIMEOUT), Ok(None));
        o.outside(m(126));
        assert_eq!(read(&o, 20.3, 155), None);
        assert_eq!(o.set("0", m(155), TIMEOUT), Ok(None), "its reading isn't this one's to take away");
        o.set("2", m(155), TIMEOUT).unwrap();
        assert!(fed(read(&o, 20.4, 156), 22.4, 156), "silent for as long as its last reading counts");
    }

    #[test]
    fn a_new_offset_applies_at_once_and_none_takes_the_reading_away() {
        let o = with("1");
        read(&o, 20.0, 60);
        assert!(fed(o.set("2", m(61), TIMEOUT).unwrap(), 22.0, 60));
        assert_eq!(o.set("0", m(61), TIMEOUT), Ok(Some(Act::Stop)));
        assert_eq!(o.set("0", m(61), TIMEOUT), Ok(None), "once");
        assert_eq!(read(&o, 20.1, 62), None);
    }

    #[test]
    fn an_offset_with_no_reading_to_add_it_to_is_told_once() {
        let o = Offset::at(temp_file());
        o.start(m(1));
        assert!(!o.unheard(m(60)), "no offset, nothing to tell");
        o.set("1", m(60), TIMEOUT).unwrap();
        assert!(o.unheard(m(60)));
        assert!(!o.unheard(m(61)));

        let o = with("1");
        o.start(m(1));
        assert!(!o.unheard(m(15)), "one may come yet");
        read(&o, 20.0, 16);
        assert!(!o.unheard(m(60)));
    }

    /// Through the stand-in sensor as the unit has it, a line a minute.
    #[test]
    fn a_steady_room_keeps_its_offset_and_silence_ends_it() {
        let dir = temp_file().with_extension("sensor");
        std::fs::create_dir_all(&dir).unwrap();
        let sensor = crate::sensor::Sensor::open(&dir.join("sensor.json"), "S", &dir.join("none"), TIMEOUT).unwrap();
        let o = with("-1.5");
        let second = Duration::from_secs(1);
        let (mut beacons, mut news) = (vec![], 0);
        for minute in 60..240 {
            // Within the tenth, as a steady room's readings are.
            let celsius = [21.71, 21.69, 21.66][minute as usize % 3];
            let Some(Act::Feed(celsius, at)) = read(&o, celsius, minute) else { panic!("minute {minute}") };
            news += u32::from(sensor.take(celsius, at, m(minute)).unwrap());
            for s in 0..60 {
                let now = m(minute) + second * s;
                assert_eq!(sensor.reading_at(now), Some(20.2), "minute {minute}");
                beacons.extend(sensor.next_report(now).map(|_| now));
            }
        }
        assert_eq!(news, 1, "the rest only renew it");
        assert_eq!(beacons.len(), 180, "one a minute, whatever the lines");
        assert!(beacons.windows(2).all(|w| w[1] - w[0] == second * 60));
        // The last line was minute 239's.
        assert_eq!(sensor.reading_at(m(268)), Some(20.2));
        assert!(sensor.next_report(m(268)).is_some());
        assert_eq!(sensor.reading_at(m(269)), None);
        assert!(sensor.next_report(m(269)).is_none(), "silent: nlclient goes back to the backplate");
        assert!(sensor.take(20.2, m(270), m(270)).unwrap(), "heard again: news");
        assert!(sensor.next_report(m(270)).is_some());
    }
}
