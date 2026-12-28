//! The unit's hot water schedule as Home Assistant reads and writes it: per
//! day, the periods hot water is on.
//!
//! nlclient keeps it as a custom schedule (cloud.rs gives it its bucket,
//! custom_schedule.<id>, with "mode": "hotwater") whose "intervals" list
//! the on periods: start and end as a day (0 Monday to 6 Sunday) and
//! seconds after midnight. A repeat list shares an interval between days.
//! A write replaces the whole list of intervals, preserving the periods
//! on every day the command leaves out.

use serde_json::Value;

use crate::fields;
use crate::json::{num, number, sprint, Fields};

const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Marks the periods a command writes as the owner's, as the schedule's
/// setpoints are (schedule.rs).
const TOUCHED_BY_LOCAL: i64 = 4;

const DAY: i64 = 24 * 3600;
const WEEK: i64 = 7 * DAY;

/// Whether a custom schedule bucket is the hot water one.
pub fn is_hot_water(bucket: &Fields) -> bool {
    sprint(bucket.get("mode")).eq_ignore_ascii_case("hotwater")
}

fn hhmm(seconds: i64) -> String {
    let m = seconds.rem_euclid(DAY) / 60;
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// Weekdays are Monday-based. Accept whole JSON numbers only.
fn weekday(value: &Value) -> Option<i64> {
    let d = value.as_f64()?;
    (d.fract() == 0.0 && (0.0..7.0).contains(&d)).then_some(d as i64)
}

/// A repeated interval is anchored on one of its start days. Keep the
/// day offset of its end, including a Sunday-to-Monday wrap.
fn occurrences(i: &Value) -> Option<Vec<(i64, i64)>> {
    let start = weekday(i.get("start_day")?)?;
    let end = weekday(i.get("end_day")?)?;
    let offset = (end - start).rem_euclid(7);
    let mut days = vec![(start, end)];
    if let Some(repeat) = i.get("repeat") {
        let repeat = repeat.as_array()?;
        if !repeat.is_empty() && !repeat.iter().any(|d| weekday(d) == Some(start)) {
            return None;
        }
        for value in repeat {
            let day = weekday(value)?;
            let pair = (day, (day + offset) % 7);
            if !days.contains(&pair) {
                days.push(pair);
            }
        }
    }
    Some(days)
}

/// (start day, start s, end day, end s) of each occurrence, in week order.
fn periods(bucket: &Fields) -> Vec<(i64, i64, i64, i64)> {
    let mut v = Vec::new();
    if let Some(list) = bucket.get("intervals").and_then(Value::as_array) {
        for i in list {
            let n = |k| number(i.get(k)).map(|x| x as i64);
            let (Some(st), Some(et)) = (n("start_time"), n("end_time")) else { continue };
            if let Some(days) = occurrences(i) {
                v.extend(days.into_iter().map(|(sd, ed)| (sd, st, ed, et)));
            } else if let (Some(sd), Some(ed)) = (i.get("start_day").and_then(weekday), i.get("end_day").and_then(weekday)) {
                // Unknown repeat encoding: show just the original anchor.
                v.push((sd, st, ed, et));
            }
        }
    }
    v.sort();
    v
}

/// The schedule as Home Assistant reads it: by day, the on periods in time
/// order as {"on": "HH:MM", "off": "HH:MM"}; one that runs past midnight
/// is listed under the day it starts, with an "off" before its "on".
pub fn simple(bucket: &Fields) -> Value {
    let periods = periods(bucket);
    let mut days = Fields::new();
    for (i, name) in DAYS.iter().enumerate() {
        let list: Vec<Value> = periods.iter().copied()
            .filter(|(sd, ..)| *sd == i as i64)
            .map(|(_, st, _, et)| Value::Object(fields!{"on" => hhmm(st), "off" => hhmm(et)}))
            .collect();
        days.insert((*name).into(), Value::Array(list));
    }
    Value::Object(fields!{"days" => Value::Object(days)})
}

/// Start and end seconds from Monday, in start order. An overnight
/// period starting on Sunday ends in the following week.
fn spans(bucket: &Fields) -> Vec<(i64, i64)> {
    periods(bucket).into_iter().map(|(sd, st, ed, et)| {
        let start = sd * DAY + st;
        let end = ed * DAY + et;
        (start, if end <= start { end + WEEK } else { end })
    }).collect()
}

/// Whether the schedule has hot water on at `day` (0 Monday), `now` seconds
/// after midnight, and when that next changes ("HH:MM"), in the week ahead.
pub fn now_and_next(bucket: &Fields, day: usize, now: i64) -> (bool, Option<String>) {
    let at = day as i64 * DAY + now;
    let spans = spans(bucket);
    // Compare edges on a circular week. When Sunday runs into Monday,
    // the next edge may belong to a period that began last week.
    let active = |t: i64| spans.iter().any(|(s, e)| (t - s).rem_euclid(WEEK) < e - s);
    let on = active(at);
    let next = spans.iter().flat_map(|&(s, e)| [s, e])
        .map(|t| (t - at).rem_euclid(WEEK))
        .filter(|&delta| delta > 0 && active(at + delta) != on)
        .min().map(|delta| hhmm(at + delta));
    (on, next)
}

/// "HH:MM" as seconds after midnight.
fn seconds(s: &str) -> Option<i64> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    ((0..24).contains(&h) && (0..60).contains(&m) && s.len() == 5).then_some(h * 3600 + m * 60)
}

/// One day's new on periods: its index from Monday, and (on s, off s) in
/// time order, off after on (an off at or before its on is the next day's).
type DayChange = (usize, Vec<(i64, i64)>);

/// The days a command names, as new on periods.
fn parse(arg: &str) -> Result<Vec<DayChange>, String> {
    let bad = |e: &str| Err(format!("expected {{\"mon\": [{{\"on\": \"06:00\", \"off\": \"08:00\"}}], ...}}: {e}"));
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(arg) else {
        return bad("not a JSON object");
    };
    let mut out = Vec::new();
    for (name, list) in &o {
        let Some(day) = DAYS.iter().position(|d| d == name) else {
            return bad(&format!("unknown day {name}"));
        };
        let Some(list) = list.as_array() else {
            return bad(&format!("{name} is not a list"));
        };
        let mut v = Vec::new();
        for p in list {
            let t = |k| p.get(k).and_then(Value::as_str).and_then(seconds);
            let (Some(on), Some(off)) = (t("on"), t("off")) else {
                return bad(&format!("{name}: each period needs an on and an off, HH:MM"));
            };
            v.push((on, if off > on { off } else { off + DAY }));
        }
        out.push((day, v));
    }
    Ok(out)
}

/// The bucket fields a command writes: every interval, with the days it
/// names replaced.
pub fn write(bucket: &Fields, arg: &str, now: i64) -> Result<Fields, String> {
    let changes = parse(arg)?;
    let replaced = |day: i64| changes.iter().any(|(d, _)| *d == day as usize);
    let mut intervals = Vec::new();
    if let Some(raw) = bucket.get("intervals") {
        for i in raw.as_array().ok_or("invalid hot water intervals")? {
            let days = occurrences(i).ok_or("unrecognised hot water repeat or day")?;
            if !days.iter().any(|&(d, _)| replaced(d)) {
                intervals.push(i.clone());
                continue;
            }
            // Only detach the edited starts. Preserve metadata and keep
            // the original anchor unless that day was itself replaced.
            let mut remaining = days.into_iter().filter(|&(d, _)| !replaced(d)).peekable();
            if let Some(&(sd, ed)) = remaining.peek() {
                let mut kept = i.clone();
                kept["start_day"] = num(sd as f64);
                kept["end_day"] = num(ed as f64);
                kept["repeat"] = Value::Array(remaining.map(|(d, _)| num(d as f64)).collect());
                intervals.push(kept);
            }
        }
    }
    for (day, list) in &changes {
        for (on, off) in list {
            let end_day = (*day as i64 + off / DAY) % 7;
            intervals.push(Value::Object(fields!{
                "start_day" => num(*day as f64),
                "start_time" => num(*on as f64),
                "end_day" => num(end_day as f64),
                "end_time" => num((off % DAY) as f64),
                "repeat" => vec![num(*day as f64)],
                "touched_at" => num(now as f64),
                "touched_by" => num(TOUCHED_BY_LOCAL as f64),
                "touched_tzo" => 0,
            }));
        }
    }
    let at = |i: &Value| (number(i.get("start_day")).unwrap_or(0.0) as i64, number(i.get("start_time")).unwrap_or(0.0) as i64);
    intervals.sort_by_key(at);
    // Check the resulting week, including repeats left on unedited days.
    let result = fields!{"intervals" => Value::Array(intervals)};
    let week = spans(&result);
    let wraps = week.last().zip(week.first()).is_some_and(|(last, first)| last.1 > WEEK + first.0);
    if wraps || week.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err("hot water periods overlap".into());
    }
    Ok(result)
}

/// Call for hot water: Home Assistant keeps the hot water on for as long
/// as it wants, through the Nest's own boost.
///
///   set/call_for_hot_water  ON, OFF or {"on": true, "lease": 600}
///
/// ON moves the boost's end to `lease` seconds from now; the Fledge
/// integration sends it again every 2 minutes while its switch is on, and
/// it is written once less than two thirds of the lease are left: not at
/// every ask, and early enough that one lost leaves no gap in the boost,
/// even from a sender that asks every 4 minutes. If the asks stop
/// (Home Assistant, the broker or the network gone) the boost simply runs
/// out: the Nest's own timer is the safety net, and its schedule carries
/// on as before. A longer boost already running is left as it is. OFF
/// ends the boost, whoever started it: the integration sends it once, as
/// its switch is turned off.
#[derive(Debug, PartialEq)]
pub struct Ask {
    pub on: bool,
    pub lease: i64,
}

/// A lease, seconds: the default and the range an ask may name.
pub const LEASE: i64 = 600;
const LEASE_RANGE: (i64, i64) = (120, 3600);

impl Ask {
    pub fn parse(arg: &str) -> Result<Ask, String> {
        let arg = arg.trim();
        match arg.to_ascii_uppercase().as_str() {
            "ON" | "1" | "TRUE" => return Ok(Ask { on: true, lease: LEASE }),
            "OFF" | "0" | "FALSE" => return Ok(Ask { on: false, lease: LEASE }),
            _ => {}
        }
        let bad = |e: &str| Err(format!("expected ON, OFF or {{\"on\": true, \"lease\": 600}}: {e}"));
        let Ok(Value::Object(o)) = serde_json::from_str::<Value>(arg) else {
            return bad("not ON, OFF or a JSON object");
        };
        let Some(on) = o.get("on").and_then(Value::as_bool) else {
            return bad("on must be true or false");
        };
        let lease = match o.get("lease") {
            None | Some(Value::Null) => LEASE,
            Some(v) => match crate::json::number(Some(v)) {
                Some(s) if (LEASE_RANGE.0 as f64..=LEASE_RANGE.1 as f64).contains(&s) => s as i64,
                _ => return bad(&format!("lease must be {}-{} seconds", LEASE_RANGE.0, LEASE_RANGE.1)),
            },
        };
        Ok(Ask { on, lease })
    }

    /// The boost end (seconds since 1970, 0 for none) to write at `now`,
    /// with the boost now ending at `end`; None when what's there will do.
    pub fn boost_end(&self, end: i64, now: i64) -> Option<i64> {
        if !self.on {
            return (end > now).then_some(0);
        }
        (end < now + self.lease * 2 / 3).then_some(now + self.lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bucket() -> Fields {
        // As nlclient uploaded it: Monday 06:00-08:00 and 17:00-20:00,
        // Friday 15:30-16:30.
        let i = |sd, st, et| json!({"start_day": sd, "start_time": st, "end_day": sd, "end_time": et,
            "repeat": [sd], "touched_at": 1694618279, "touched_by": 1, "touched_tzo": -25200});
        let v = json!({"mode": "hotwater", "name": "HOTWATER", "is_built_in": true, "version": "1",
            "intervals": [i(0, 61200, 72000), i(0, 21600, 28800), i(4, 55800, 59400)]});
        v.as_object().unwrap().clone()
    }

    fn repeated_schedule() -> Fields {
        let mut b = bucket();
        b.insert("intervals".into(), json!([
            {"start_day":0,"start_time":26100,"end_day":0,"end_time":27900,"repeat":[0,1,3,5]},
            {"start_day":1,"start_time":69300,"end_day":1,"end_time":72900,"repeat":[1,3,5]}
        ]));
        b
    }

    #[test]
    fn repeated_periods_are_shown_on_each_day_in_order() {
        let s = simple(&repeated_schedule());
        let both = json!([{"on":"07:15","off":"07:45"},{"on":"19:15","off":"20:15"}]);
        assert_eq!(s["days"]["mon"], json!([{"on":"07:15","off":"07:45"}]));
        for d in ["tue", "thu", "sat"] {
            assert_eq!(s["days"][d], both, "{d}");
        }
        for d in ["wed", "fri", "sun"] {
            assert_eq!(s["days"][d], json!([]), "{d}");
        }
    }

    #[test]
    fn repeated_periods_drive_the_next_change_too() {
        let b = repeated_schedule();
        assert_eq!(now_and_next(&b, 5, 19 * 3600 + 900), (true, Some("20:15".into())));
        assert_eq!(now_and_next(&b, 5, 20 * 3600 + 900), (false, Some("07:15".into())));
    }

    #[test]
    fn clearing_an_anchor_keeps_the_other_days() {
        let mut b = repeated_schedule();
        let before = simple(&b);
        b.extend(write(&b, r#"{"mon":[]}"#, 99).unwrap());
        let after = simple(&b);
        assert_eq!(after["days"]["mon"], json!([]));
        for d in &DAYS[1..] {
            assert_eq!(after["days"][*d], before["days"][*d], "{d}");
        }
        assert_eq!(b["intervals"][0]["start_day"], 1);
        assert_eq!(b["intervals"][0]["start_time"], 26100);
        assert_eq!(b["intervals"][0]["repeat"], json!([1,3,5]));
    }

    #[test]
    fn changing_a_non_anchor_day_removes_only_its_old_occurrences() {
        let mut b = repeated_schedule();
        let before = simple(&b);
        b.extend(write(&b, r#"{"sat":[{"on":"11:00","off":"12:00"}]}"#, 99).unwrap());
        let after = simple(&b);
        assert_eq!(after["days"]["sat"], json!([{"on":"11:00","off":"12:00"}]));
        for d in ["mon","tue","wed","thu","fri","sun"] {
            assert_eq!(after["days"][d], before["days"][d], "{d}");
        }
        assert_eq!(b["intervals"][0]["repeat"], json!([0,1,3]));
    }

    #[test]
    fn overnight_repeat_survives_sunday_wrap_and_anchor_edit() {
        let mut b = bucket();
        b.insert("intervals".into(), json!([{"start_day":5,"end_day":6,"start_time":82800,
            "end_time":3600,"repeat":[5,6],"touched_by":1}]));
        let at_midnight = (true, Some("01:00".into()));
        assert_eq!(now_and_next(&b, 0, 0), at_midnight);
        b.extend(write(&b, r#"{"sat":[]}"#, 99).unwrap());
        assert_eq!(b["intervals"][0]["end_day"], 0);
        assert_eq!(b["intervals"][0]["touched_by"], 1);
        assert_eq!(now_and_next(&b, 0, 0), at_midnight);
        assert_eq!(now_and_next(&b, 0, 3600), (false, Some("23:00".into())));
    }

    #[test]
    fn a_repeated_overnight_period_can_touch_but_not_overlap_the_next_day() {
        let mut b = bucket();
        b.insert("intervals".into(), json!([{"start_day":2,"end_day":3,"start_time":82800,
            "end_time":3600,"repeat":[2,6]}]));
        assert!(write(&b, r#"{"mon":[{"on":"00:30","off":"01:30"}]}"#, 1).is_err());
        assert!(write(&b, r#"{"thu":[{"on":"00:30","off":"01:30"}]}"#, 1).is_err());
        let joined = write(&b, r#"{"mon":[{"on":"01:00","off":"02:00"}]}"#, 1).unwrap();
        assert_eq!(now_and_next(&joined, 6, 23 * 3600), (true, Some("02:00".into())));
        assert_eq!(now_and_next(&joined, 0, 3600), (true, Some("02:00".into())));
    }

    #[test]
    fn absent_empty_and_duplicate_repeat_lists_do_not_duplicate_periods() {
        let mut b = bucket();
        b.insert("intervals".into(), json!([
            {"start_day":0,"end_day":0,"start_time":3600,"end_time":7200},
            {"start_day":1,"end_day":1,"start_time":3600,"end_time":7200,"repeat":[]},
            {"start_day":2,"end_day":2,"start_time":3600,"end_time":7200,"repeat":[2,2,3,3]}
        ]));
        let s = simple(&b);
        for d in &DAYS[..4] {
            assert_eq!(s["days"][*d], json!([{"on":"01:00","off":"02:00"}]));
        }
        assert_eq!(write(&b, r#"{"fri":[]}"#, 99).unwrap()["intervals"], b["intervals"]);
    }

    #[test]
    fn unknown_repeat_formats_are_not_rewritten() {
        let mut b = bucket();
        b.get_mut("intervals").unwrap()[0]["repeat"] = json!([0,7]);
        assert!(write(&b, r#"{"mon":[]}"#, 99).is_err());
    }

    #[test]
    fn reads_the_on_periods_by_day_in_time_order() {
        let s = simple(&bucket());
        assert_eq!(s["days"]["mon"], json!([{"on": "06:00", "off": "08:00"}, {"on": "17:00", "off": "20:00"}]));
        assert_eq!(s["days"]["fri"], json!([{"on": "15:30", "off": "16:30"}]));
        assert_eq!(s["days"]["sun"], json!([]));
        assert!(is_hot_water(&bucket()));
    }

    #[test]
    fn a_write_replaces_the_days_it_names_and_keeps_the_rest() {
        let f = write(&bucket(), r#"{"fri": [{"on": "18:00", "off": "19:00"}], "sat": [{"on": "23:00", "off": "01:00"}]}"#, 1_800_000_000).unwrap();
        let mut b = bucket();
        b.extend(f);
        let s = simple(&b);
        assert_eq!(s["days"]["mon"].as_array().unwrap().len(), 2, "untouched");
        assert_eq!(s["days"]["fri"], json!([{"on": "18:00", "off": "19:00"}]));
        assert_eq!(s["days"]["sat"], json!([{"on": "23:00", "off": "01:00"}]));
        let sat = b["intervals"].as_array().unwrap().iter().find(|i| i["start_day"] == json!(5)).unwrap();
        assert_eq!((&sat["end_day"], &sat["end_time"], &sat["touched_by"]), (&json!(6), &json!(3600), &json!(4)));
        // An empty list turns a day's hot water off.
        let f = write(&bucket(), r#"{"mon": []}"#, 0).unwrap();
        assert_eq!(f["intervals"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_bad_command_is_refused() {
        for bad in ["[]", r#"{"funday": []}"#, r#"{"mon": [{"on": "6:00", "off": "08:00"}]}"#,
            r#"{"mon": [{"on": "06:00", "off": "09:00"}, {"on": "08:00", "off": "10:00"}]}"#] {
            assert!(write(&bucket(), bad, 0).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_call_for_hot_water_parses_on_off_and_a_lease() {
        assert_eq!(Ask::parse(" on "), Ok(Ask { on: true, lease: LEASE }));
        assert_eq!(Ask::parse("OFF"), Ok(Ask { on: false, lease: LEASE }));
        assert_eq!(Ask::parse(r#"{"on": true, "lease": 900}"#), Ok(Ask { on: true, lease: 900 }));
        for bad in ["maybe", r#"{"lease": 600}"#, r#"{"on": true, "lease": 30}"#, r#"{"on": true, "lease": 99999}"#] {
            assert!(Ask::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_call_for_hot_water_keeps_the_boost_running_without_a_write_a_minute() {
        let on = Ask { on: true, lease: 600 };
        let now = 1_000_000;
        assert_eq!(on.boost_end(0, now), Some(now + 600), "no boost: one to the lease's end");
        assert_eq!(on.boost_end(now - 5, now), Some(now + 600), "one that ended");
        assert_eq!(on.boost_end(now + 540, now), None, "asked a minute ago: left as it is");
        assert_eq!(on.boost_end(now + 400, now), None);
        assert_eq!(on.boost_end(now + 399, now), Some(now + 600), "under two thirds of the lease left: moved on");
        assert_eq!(on.boost_end(now + 7200, now), None, "a longer boost from the Nest stands");
        let off = Ask { on: false, lease: 600 };
        assert_eq!(off.boost_end(now + 300, now), Some(0), "off ends the boost");
        assert_eq!(off.boost_end(0, now), None, "none to end");
    }

    #[test]
    fn asked_every_2_or_4_minutes_the_boost_has_no_gap_with_any_one_ask_lost() {
        let on = Ask { on: true, lease: LEASE };
        for every in [120, 240] {
            for lost in 1..20 {
                let mut end = 0;
                for n in 0..20 {
                    let now = 1_000_000 + n * every;
                    assert!(n == 0 || end > now, "every {every} s, ask {lost} lost: the boost ended before ask {n}");
                    if n != lost {
                        end = on.boost_end(end, now).unwrap_or(end);
                    }
                }
            }
        }
    }
}
