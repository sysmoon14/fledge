//! The boiler: what a boiler on the Heat Link's OpenTherm says of
//! itself (flow and return temperature, water pressure, modulation, faults,
//! burner starts and hours), as nlclient writes it to its event log:
//!
//!   2026-11-30T00:53:20 %RemoteModulatingBoilerDiag {"fields": [{"name": ..}]}
//!   2026-11-30T00:53:20 RemoteModulatingBoilerDiag 1796000000 1 55.5 ...
//!
//! A `%Event` line declares the columns of the records after it, so nothing
//! is read by position alone. The one thing set is the most the Nest may ask
//! the boiler's flow to be (live.rs). From unfr0zen (#167), by will-tm, whose
//! entities' keys these keep; its other controls (the hot water target, True
//! Radiant) are left out.

mod live;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::eventlog::Reader;
use crate::json::{num, Fields};

/// How old a measurement may be and still show.
const STALE: i64 = 15 * 60;
/// How far ahead of the clock one may be, seconds.
const FUTURE: i64 = 30;
const DIAG: &str = "RemoteModulatingBoilerDiag";
const INFO: &str = "RemoteModulatingBoilerInfo";
const COUNTERS: &str = "RemoteModulatingBoilerCounters";
const CONTROL: &str = "RethinkStateResults";
const LIMIT: &str = "BoilerSupplySetTemp";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Flag,
    Boolean,
    Decimal,
    Integer,
    Counter,
    Timestamp,
}

#[derive(Clone, Copy)]
pub struct Metric {
    pub category: Option<&'static str>,
    event: &'static str,
    native: &'static str,
    pub key: &'static str,
    pub name: &'static str,
    pub kind: Kind,
    pub unit: &'static str,
    pub class: &'static str,
}

impl Metric {
    pub fn live(self) -> bool {
        self.event == DIAG && self.kind != Kind::Timestamp
    }

    pub fn measurement(self) -> bool {
        self.kind == Kind::Decimal && [DIAG, CONTROL].contains(&self.event)
    }

    /// What the boiler can do, rather than what it's doing: there for who
    /// wants it, not shown unless turned on in Home Assistant.
    pub fn capability(self) -> bool {
        self.event == INFO
    }
}

macro_rules! metrics {
    ($($event:ident { $($category:ident, $native:literal => $key:literal, $name:literal, $kind:ident, $unit:literal, $class:literal;)+ })*) => {
        pub const METRICS: &[Metric] = &[
            $($(Metric { category: $category, event: $event, native: $native, key: $key, name: $name, kind: Kind::$kind, unit: $unit, class: $class },)+)*
        ];
    };
}

const SENSOR: Option<&str> = None;
const DIAGNOSTIC: Option<&str> = Some("diagnostic");

metrics! {
    DIAG {
        DIAGNOSTIC, "FaultIndication" => "fault", "Fault", Flag, "", "problem";
        SENSOR, "CentralHeatingActive" => "heating", "Central heating active", Flag, "", "running";
        SENSOR, "HotWaterActive" => "hot_water", "Hot water active", Flag, "", "running";
        SENSOR, "SourceOn" => "flame", "Burner active", Flag, "", "running";
        SENSOR, "CoolingActive" => "cooling", "Cooling active", Flag, "", "running";
        SENSOR, "CentralHeating2Active" => "heating_2", "Secondary heating active", Flag, "", "running";
        DIAGNOSTIC, "DiagOrServiceIndication" => "diagnostic", "Diagnostic or service indication", Flag, "", "problem";
        DIAGNOSTIC, "ServiceRequestRequired" => "service_required", "Service required", Flag, "", "problem";
        DIAGNOSTIC, "LockoutResetFault" => "lockout", "Lockout reset required", Flag, "", "problem";
        DIAGNOSTIC, "LowWaterPressureFault" => "low_water_pressure", "Low water pressure fault", Flag, "", "problem";
        DIAGNOSTIC, "GasOrFlameOutFault" => "flame_fault", "Gas or flame fault", Flag, "", "problem";
        DIAGNOSTIC, "AirPressureFault" => "air_pressure_fault", "Air pressure fault", Flag, "", "problem";
        DIAGNOSTIC, "WaterOverTempFault" => "water_over_temperature", "Water overtemperature fault", Flag, "", "problem";
        DIAGNOSTIC, "OEMFaultCode" => "oem_fault_code", "OEM fault code", Integer, "", "";
        SENSOR, "RelativeModulationLevel" => "modulation", "Relative modulation", Decimal, "%", "";
        SENSOR, "CentralHeatingWaterPressure" => "pressure", "Water pressure", Decimal, "bar", "pressure";
        SENSOR, "BoilerSupplyWaterOutTemp" => "flow_temperature", "Flow temperature", Decimal, "°C", "temperature";
        SENSOR, "HotWaterTemperature" => "hot_water_temperature", "Hot water temperature", Decimal, "°C", "temperature";
        SENSOR, "OutdoorTemperature" => "outdoor_temperature", "Outdoor temperature", Decimal, "°C", "temperature";
        SENSOR, "BoilerReturnWaterInTemp" => "return_temperature", "Return temperature", Decimal, "°C", "temperature";
        DIAGNOSTIC, "DiagnosticCode" => "diagnostic_code", "Diagnostic code", Integer, "", "";
        DIAGNOSTIC, "CurrentSense" => "current_sense", "Current sense", Integer, "", "";
        SENSOR, "" => "temperature_difference", "Flow/return temperature difference", Decimal, "°C", "";
        DIAGNOSTIC, "Timestamp" => "diagnostics_updated", "Diagnostics last measured", Timestamp, "", "timestamp";
    }
    INFO {
        DIAGNOSTIC, "OpenThermCapable" => "opentherm_capable", "OpenTherm capable", Boolean, "", "";
        SENSOR, "HeatlinkIsInManualMode" => "manual_mode", "Heat Link manual mode", Boolean, "", "";
        DIAGNOSTIC, "ModulationCapable" => "modulation_capable", "Modulation capable", Flag, "", "";
        DIAGNOSTIC, "OutdoorTempSensorAvailable" => "outdoor_sensor", "Outdoor temperature sensor available", Flag, "", "";
        DIAGNOSTIC, "MinModulationLevel" => "min_modulation", "Minimum modulation", Decimal, "%", "";
        DIAGNOSTIC, "MaxCapacity" => "max_capacity", "Maximum capacity (raw)", Integer, "", "";
        DIAGNOSTIC, "OpenThermVersion" => "opentherm_version", "OpenTherm version (raw)", Integer, "", "";
        DIAGNOSTIC, "OpenThermProductType" => "product_type", "OpenTherm product type", Integer, "", "";
        DIAGNOSTIC, "OpenThermProductVersion" => "product_version", "OpenTherm product version", Integer, "", "";
        DIAGNOSTIC, "PumpControlCapable" => "pump_control_capable", "Pump control capable", Flag, "", "";
        DIAGNOSTIC, "RemoteWaterFillingCapable" => "remote_filling_capable", "Remote water filling capable", Flag, "", "";
        DIAGNOSTIC, "CentralHeating2Capable" => "heating_2_capable", "Secondary heating capable", Flag, "", "";
        DIAGNOSTIC, "CoolingCapable" => "cooling_capable", "Cooling capable", Flag, "", "";
        DIAGNOSTIC, "CentralHeatingMinSetpoint" => "heating_min_setpoint", "Minimum heating setpoint", Decimal, "°C", "temperature";
        DIAGNOSTIC, "CentralHeatingMaxSetpoint" => "heating_max_setpoint", "Maximum heating setpoint", Decimal, "°C", "temperature";
        DIAGNOSTIC, "HeatCoolSwitchByThermostat" => "heat_cool_switch_by_thermostat", "Heat/cool switch by thermostat", Flag, "", "";
        DIAGNOSTIC, "DomesticHotWaterCapable" => "hot_water_capable", "Hot water capable", Flag, "", "";
        DIAGNOSTIC, "DomesticHotWaterMinSetpoint" => "hot_water_min_setpoint", "Minimum hot water setpoint", Decimal, "°C", "temperature";
        DIAGNOSTIC, "DomesticHotWaterMaxSetpoint" => "hot_water_max_setpoint", "Maximum hot water setpoint", Decimal, "°C", "temperature";
        DIAGNOSTIC, "DomesticHotWaterTankless" => "tankless", "Tankless hot water", Flag, "", "";
        DIAGNOSTIC, "" => "info_updated", "Boiler information last reported", Timestamp, "", "timestamp";
    }
    COUNTERS {
        DIAGNOSTIC, "TimesFlameTooLow" => "low_flame_events", "Low flame events", Counter, "", "";
        DIAGNOSTIC, "SuccessfulBurnerStarts" => "burner_starts", "Successful burner starts", Counter, "", "";
        DIAGNOSTIC, "UnsuccessfulBurnerStarts" => "failed_burner_starts", "Failed burner starts", Counter, "", "";
        DIAGNOSTIC, "CentralHeatingPumpStarts" => "heating_pump_starts", "Heating pump starts", Counter, "", "";
        DIAGNOSTIC, "HotWaterPumpStarts" => "hot_water_pump_starts", "Hot water pump starts", Counter, "", "";
        DIAGNOSTIC, "HotWaterBurnerStarts" => "hot_water_burner_starts", "Hot water burner starts", Counter, "", "";
        DIAGNOSTIC, "BurnerOperationHours" => "burner_hours", "Burner operation hours", Counter, "h", "duration";
        DIAGNOSTIC, "CentralHeatingPumpOpHours" => "heating_pump_hours", "Heating pump operation hours", Counter, "h", "duration";
        DIAGNOSTIC, "HotWaterPumpOperationHours" => "hot_water_pump_hours", "Hot water pump operation hours", Counter, "h", "duration";
        DIAGNOSTIC, "HotWaterBurnerOperationHours" => "hot_water_burner_hours", "Hot water burner operation hours", Counter, "h", "duration";
        DIAGNOSTIC, "" => "counters_updated", "Boiler counters last reported", Timestamp, "", "timestamp";
    }
    CONTROL {
        SENSOR, "BoilerSetPoint" => "requested_flow_temperature", "Requested flow temperature", Decimal, "°C", "temperature";
        SENSOR, "BoilerTemperature" => "controller_boiler_temperature", "Controller boiler temperature", Decimal, "°C", "temperature";
        DIAGNOSTIC, "" => "control_updated", "Requested flow last calculated", Timestamp, "", "timestamp";
    }
    LIMIT {
        DIAGNOSTIC, "Temp" => "max_supply_temperature", "Configured maximum supply temperature", Decimal, "°C", "temperature";
    }
}

/// A log line's time, event and payload: the first two words, then the rest.
fn split_line(line: &str) -> Option<(&str, &str, &str)> {
    fn word(text: &str) -> Option<(&str, &str)> {
        let text = text.trim_start();
        let end = text.find(char::is_whitespace)?;
        Some((&text[..end], &text[end..]))
    }
    let (logged, rest) = word(line)?;
    let (event, rest) = word(rest)?;
    Some((logged, event, rest.trim()))
}

/// The log's own time, local to nothing: `2026-11-30T00:53:20`.
fn logged_time(text: &str) -> Option<i64> {
    let time = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(time.and_utc().timestamp())
}

fn iso_time(seconds: i64) -> Value {
    match chrono::DateTime::from_timestamp(seconds, 0) {
        Some(time) => time.format("%Y-%m-%dT%H:%M:%SZ").to_string().into(),
        None => Value::Null,
    }
}

fn fresh(at: i64, now: i64) -> bool {
    (-FUTURE..STALE).contains(&now.saturating_sub(at))
}

/// An event's columns, as its `%Event {"fields": [...]}` line declares them.
/// A column's type is one name or a list of names; it reads as a kind only
/// when that kind is its one non-null type.
#[derive(Debug)]
struct Layout {
    columns: Vec<(String, Option<String>)>,
}

impl Layout {
    fn declared(payload: &str) -> Option<Layout> {
        let declaration: Value = serde_json::from_str(payload).ok()?;
        let fields = declaration.get("fields")?.as_array().filter(|f| (1..=256).contains(&f.len()))?;
        let mut columns: Vec<(String, Option<String>)> = Vec::with_capacity(fields.len());
        for field in fields {
            let name = field.get("name")?.as_str().filter(|n| !n.is_empty())?;
            let types: Vec<&str> = match field.get("type")? {
                Value::String(one) => vec![one],
                Value::Array(list) if !list.is_empty() => list.iter().map(Value::as_str).collect::<Option<_>>()?,
                _ => return None,
            };
            if columns.iter().any(|(seen, _)| seen == name) {
                return None;
            }
            let mut kinds: Vec<&str> = types.into_iter().filter(|t| *t != "null").collect();
            kinds.dedup();
            let kind = match kinds[..] {
                [one] => Some(one.to_string()),
                _ => None,
            };
            columns.push((name.to_string(), kind));
        }
        Some(Layout { columns })
    }

    fn len(&self) -> usize {
        self.columns.len()
    }

    /// The word in `name`'s column, when it holds a `kind`.
    fn column<'a>(&self, words: &[&'a str], name: &str, kind: &str) -> Option<&'a str> {
        let at = self.columns.iter().position(|(n, k)| n == name && k.as_deref() == Some(kind))?;
        words.get(at).copied()
    }
}

/// A record's words: bare, or JSON strings in quotes that may hold spaces.
/// None for a malformed line, or one of more than 256.
fn words_of(payload: &str) -> Option<Vec<&str>> {
    let mut words = Vec::new();
    let mut rest = payload.trim_start();
    while !rest.is_empty() {
        let end = if rest.starts_with('"') {
            let mut strings = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            strings.next()?.ok()?;
            strings.byte_offset()
        } else {
            rest.find(char::is_whitespace).unwrap_or(rest.len())
        };
        let (word, after) = rest.split_at(end);
        let bare_quote = !word.starts_with('"') && word.contains('"');
        if bare_quote || after.chars().next().is_some_and(|c| !c.is_whitespace()) || words.len() == 256 {
            return None;
        }
        words.push(word);
        rest = after.trim_start();
    }
    Some(words)
}

fn decode(metric: Metric, layout: &Layout, words: &[&str]) -> Value {
    let expected = match metric.kind {
        Kind::Boolean => "boolean",
        Kind::Decimal => "decimal",
        _ => "integer",
    };
    let Some(raw) = layout.column(words, metric.native, expected) else {
        return Value::Null;
    };
    match metric.kind {
        Kind::Flag | Kind::Boolean => match raw {
            "0" | "false" => false.into(),
            "1" | "true" => true.into(),
            _ => Value::Null,
        },
        Kind::Decimal => {
            raw.parse::<f64>().ok().filter(|v| v.is_finite()).map_or(Value::Null, |v| num((v * 100.0).round() / 100.0))
        }
        Kind::Integer => raw
            .parse::<i64>()
            .ok()
            .filter(|v| match metric.native {
                "OEMFaultCode" => (0..255).contains(v),
                "DiagnosticCode" => (0..=65535).contains(v),
                _ => true,
            })
            .map_or(Value::Null, Value::from),
        Kind::Counter => raw.parse::<u64>().ok().map_or(Value::Null, Value::from),
        Kind::Timestamp => Value::Null,
    }
}

#[derive(Debug, PartialEq)]
struct Sample {
    at: i64,
    values: Fields,
}

#[derive(Default)]
struct Samples {
    layouts: BTreeMap<String, Layout>,
    records: BTreeMap<String, Sample>,
    /// What this boiler has given a value for, ever: only that is announced.
    seen: BTreeSet<&'static str>,
    reported: bool,
    /// It has said it's on OpenTherm: kept while the Heat Link is away.
    capable: bool,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Snapshot {
    pub reported: bool,
    /// Whether there's a boiler on OpenTherm to show.
    pub capable: bool,
    /// Whether its measurements are current.
    pub online: bool,
    pub values: Fields,
    pub seen: BTreeSet<&'static str>,
    /// The range the supply limit may be set within, once it could be.
    pub supply_range: Option<(u32, u32)>,
}

impl Snapshot {
    /// What a write may set: live.rs's range, as far as the boiler allows it.
    fn supply_limits(&self) -> Option<(u32, u32)> {
        let bound = |key: &str| self.values.get(key).and_then(Value::as_f64);
        let low = bound("heating_min_setpoint").map_or(live::LOWEST, |v| (v.ceil() as u32).max(live::LOWEST));
        let high = bound("heating_max_setpoint").map_or(live::HIGHEST, |v| (v.floor() as u32).min(live::HIGHEST));
        (low < high).then_some((low, high))
    }
}

/// Whole degrees.
fn whole(value: f64) -> Option<u32> {
    (value.fract() == 0.0 && (0.0..=100.0).contains(&value)).then_some(value as u32)
}

impl Samples {
    /// Takes a line of the log; whether it was a record of the boiler's.
    fn line(&mut self, line: &str, now: i64) -> bool {
        let Some((logged, event, payload)) = split_line(line) else { return false };
        let name = event.strip_prefix('%').unwrap_or(event);
        if ![DIAG, INFO, COUNTERS, CONTROL, LIMIT].contains(&name) {
            return false;
        }
        if event.starts_with('%') {
            // A declaration that doesn't parse leaves the event unreadable.
            match Layout::declared(payload) {
                Some(layout) => self.layouts.insert(name.into(), layout),
                None => self.layouts.remove(name),
            };
            return false;
        }
        let Some(logged) = logged_time(logged) else { return false };
        let Some(words) = words_of(payload) else { return false };
        let (at, values) = match (name, &words[..]) {
            // The setting's own event: one number, the new limit.
            (LIMIT, [degrees]) => {
                let Some(v) = degrees.parse::<f64>().ok().filter(|v| (0.0..=100.0).contains(v) && *v != 0.0) else {
                    return false;
                };
                (logged, crate::fields! {"max_supply_temperature" => num(v)})
            }
            _ => {
                let Some(layout) = self.layouts.get(name).filter(|l| l.len() == words.len()) else { return false };
                // Diagnostics carry the time they were measured.
                let measured = layout.column(&words, "Timestamp", "integer").and_then(|t| t.parse::<i64>().ok());
                let at = match (name, measured) {
                    (DIAG, Some(at)) => at,
                    (DIAG, None) => return false,
                    _ => logged,
                };
                let mut values = Fields::new();
                for metric in METRICS.iter().filter(|m| m.event == name && !m.native.is_empty()) {
                    if metric.kind != Kind::Timestamp {
                        values.insert(metric.key.into(), decode(*metric, layout, &words));
                    }
                }
                if name == DIAG {
                    let flow = values["flow_temperature"].as_f64();
                    let back = values["return_temperature"].as_f64();
                    let difference = match (flow, back) {
                        (Some(flow), Some(back)) => num(((flow - back) * 100.0).round() / 100.0),
                        _ => Value::Null,
                    };
                    values.insert("temperature_difference".into(), difference);
                }
                (at, values)
            }
        };
        if at <= 0 || at > now.saturating_add(FUTURE) {
            return false;
        }
        if self.records.get(name).is_some_and(|old| old.at > at && old.at <= now.saturating_add(FUTURE)) {
            return false;
        }
        self.reported |= match name {
            DIAG | COUNTERS => values.values().any(|v| !v.is_null()),
            INFO => values.get("opentherm_capable") == Some(&Value::Bool(true)),
            _ => false,
        };
        self.capable |= name == INFO && values.get("opentherm_capable") == Some(&Value::Bool(true));
        for metric in METRICS.iter().filter(|m| m.event == name) {
            if metric.kind == Kind::Timestamp || values.get(metric.key).is_some_and(|v| !v.is_null()) {
                self.seen.insert(metric.key);
            }
        }
        self.records.insert(name.into(), Sample { at, values });
        true
    }

    fn snapshot(&self, now: i64) -> Snapshot {
        let reported = self.reported;
        let diagnostics = self.records.get(DIAG);
        let disconnected = self.records.get(INFO).is_some_and(|s| {
            s.values.get("opentherm_capable") == Some(&Value::Bool(false)) && diagnostics.is_none_or(|d| s.at >= d.at)
        });
        let online =
            !disconnected && diagnostics.is_some_and(|s| fresh(s.at, now) && s.values.values().any(|v| !v.is_null()));
        let mut values = METRICS.iter().map(|m| (m.key.into(), Value::Null)).collect::<Fields>();
        if reported {
            for (event, sample) in &self.records {
                if let Some(m) = METRICS.iter().find(|m| m.event == event && m.kind == Kind::Timestamp) {
                    values.insert(m.key.into(), iso_time(sample.at));
                }
                if ![DIAG, CONTROL].contains(&event.as_str()) || (!disconnected && fresh(sample.at, now)) {
                    values.extend(sample.values.clone());
                }
            }
        }
        Snapshot { reported, capable: self.capable, online, values, seen: self.seen.clone(), supply_range: None }
    }
}

#[cfg(test)]
impl Watch {
    /// Shows `limit`, settable within `range`, as with nlclient's worker there.
    pub fn show_limit(&self, limit: Option<u32>, range: (u32, u32)) {
        let mut shown = self.shown.lock().unwrap();
        shown.supply_range = Some(range);
        shown.values.insert("live_supply_limit".into(), limit.map_or(Value::Null, Value::from));
        shown.values.insert("supply_write_status".into(), "idle".into());
    }
}

type Watcher = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Watch {
    samples: Mutex<Samples>,
    shown: Mutex<Snapshot>,
    /// nlclient's settings file, which holds the supply limit set on the Nest.
    settings: OnceLock<PathBuf>,
    /// Whether the log said something since the settings were last read.
    news: AtomicBool,
    limit: Mutex<Option<Value>>,
    /// Setting the limit, where nlclient can be asked to.
    live: OnceLock<Mutex<live::Live>>,
    watcher: OnceLock<Watcher>,
}

impl Watch {
    pub fn settings(&self, path: PathBuf) {
        let _ = self.settings.set(path);
        let _ = self.live.set(Mutex::new(live::Live::new()));
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shown.lock().unwrap().clone()
    }

    /// Calls f whenever what the boiler says changes, or goes stale.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.watcher.set(Box::new(f));
    }

    /// The most the Nest may ask the boiler's flow to be, as its settings
    /// have it (16.16 fixed point).
    fn supply_limit(&self) -> Option<Value> {
        let data = std::fs::read(self.settings.get()?).ok()?;
        let fixed = std::str::from_utf8(crate::nlsettings::value(&data, "supplytemp")?).ok()?.parse::<u32>().ok()?;
        (1..=100 << 16).contains(&fixed).then(|| num(f64::from(fixed) / 65536.0))
    }
}

impl Watch {
    /// When the setting last changed by its own event, and to what.
    fn limit_event(&self) -> Option<(u32, u32)> {
        let samples = self.samples.lock().unwrap();
        let last = samples.records.get(LIMIT)?;
        Some((last.at.try_into().ok()?, whole(last.values.get("max_supply_temperature")?.as_f64()?)?))
    }

    /// Asks nlclient to set the supply limit, in whole °C. What came of it
    /// shows in the state, once it answers.
    pub fn set_supply_limit(&self, arg: &str) -> Result<(), String> {
        let target = arg.parse::<f64>().ok().and_then(whole).ok_or("expected whole degrees")?;
        let snapshot = self.snapshot();
        let range = snapshot.supply_limits().filter(|_| snapshot.online).ok_or("no boiler on OpenTherm now")?;
        let now = chrono::Utc::now().timestamp().try_into().map_err(|_| "invalid clock")?;
        let mut live = self.live.get().ok_or("not on this unit")?.lock().unwrap();
        live.submit(self.limit_event(), range, target, now)
    }

    /// Whether a change of the limit waits for nlclient's answer, which the
    /// unit stays awake for: at most until the request expires.
    pub fn writing(&self) -> bool {
        self.live.get().is_some_and(|live| live.lock().unwrap().waiting())
    }

    /// Takes nlclient's answer, and shows the limit as it stands.
    fn show_supply_limit(&self, next: &mut Snapshot, now: i64) {
        let (Some(live), Ok(now)) = (self.live.get(), now.try_into()) else { return };
        let mut live = live.lock().unwrap();
        live.poll(now);
        let range = next.supply_limits().filter(|_| next.online);
        let current = range.and_then(|range| live.setting(self.limit_event(), range, now));
        // Its entities stay while the boiler or the worker is away.
        next.supply_range = range.filter(|_| current.is_some()).or(self.shown.lock().unwrap().supply_range);
        next.values.insert("live_supply_limit".into(), current.map_or(Value::Null, Value::from));
        next.values.insert("supply_write_status".into(), live.status.name().into());
        if let Some(current) = current {
            next.values.insert("max_supply_temperature".into(), current.into());
        }
    }
}

impl Reader for Watch {
    fn line(&self, line: &str) {
        if self.samples.lock().unwrap().line(line, chrono::Utc::now().timestamp()) {
            self.news.store(true, Ordering::Relaxed);
        }
    }

    fn tick(&self, now: i64) {
        let mut next = self.samples.lock().unwrap().snapshot(now);
        if !next.reported {
            return;
        }
        let mut limit = self.limit.lock().unwrap();
        if self.news.swap(false, Ordering::Relaxed) {
            *limit = self.supply_limit();
        }
        if let Some(limit) = &*limit {
            next.values.insert("max_supply_temperature".into(), limit.clone());
            next.seen.insert("max_supply_temperature");
        }
        drop(limit);
        self.show_supply_limit(&mut next, now);
        let changed = std::mem::replace(&mut *self.shown.lock().unwrap(), next.clone()) != next;
        if changed {
            if let Some(told) = self.watcher.get() {
                told();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T: i64 = 1_796_000_000;

    /// The `%Event` line declaring `columns`, each nullable.
    fn header(event: &str, columns: &[(&str, &str)]) -> String {
        let declared: Vec<String> =
            columns.iter().map(|(name, kind)| format!(r#"{{"name":"{name}","type":["{kind}","null"]}}"#)).collect();
        format!(r#"2026-11-30T00:53:20 %{event} {{"fields":[{}]}}"#, declared.join(","))
    }

    #[test]
    fn all_native_fields_are_mapped() {
        assert_eq!(METRICS.iter().filter(|m| m.event == DIAG && !m.native.is_empty()).count(), 23);
        assert_eq!(METRICS.iter().filter(|m| m.event == INFO && !m.native.is_empty()).count(), 20);
        assert_eq!(METRICS.iter().filter(|m| m.event == COUNTERS && !m.native.is_empty()).count(), 10);
        let mut s = Samples::default();
        for event in [DIAG, INFO, COUNTERS] {
            let metrics: Vec<_> = METRICS.iter().filter(|m| m.event == event && !m.native.is_empty()).collect();
            let names: Vec<_> = metrics
                .iter()
                .map(|m| {
                    (
                        m.native,
                        match m.kind {
                            Kind::Decimal => "decimal",
                            Kind::Boolean => "boolean",
                            _ => "integer",
                        },
                    )
                })
                .collect();
            let data: Vec<_> = metrics
                .iter()
                .map(|m| match m.kind {
                    Kind::Timestamp => T.to_string(),
                    Kind::Decimal => "12.5".into(),
                    Kind::Boolean => "true".into(),
                    _ => "1".into(),
                })
                .collect();
            s.line(&header(event, &names), T);
            s.line(&format!("2026-11-30T00:53:20 {event} {}", data.join(" ")), T);
        }
        let v = s.snapshot(T);
        assert!(v.reported && v.online);
        for metric in METRICS.iter().filter(|m| [DIAG, INFO, COUNTERS].contains(&m.event)) {
            assert!(!v.values[metric.key].is_null(), "{}", metric.key);
        }
        assert_eq!(v.values["temperature_difference"], 0);
        assert_eq!(v.values["burner_hours"], 1);
    }

    #[test]
    fn measurement_time_controls_freshness_but_counters_and_info_survive() {
        let mut s = Samples::default();
        s.line(
            &header(
                DIAG,
                &[
                    ("BoilerReturnWaterInTemp", "decimal"),
                    ("Timestamp", "integer"),
                    ("SourceOn", "integer"),
                    ("BoilerSupplyWaterOutTemp", "decimal"),
                    ("OEMFaultCode", "integer"),
                ],
            ),
            T,
        );
        s.line(&format!("2026-11-30T00:53:20 {DIAG} 41.25 {T} 1 52.125 255"), T);
        s.line(&header(INFO, &[("OpenThermCapable", "boolean"), ("ModulationCapable", "integer")]), T);
        s.line(&format!("2026-11-30T00:53:20 {INFO} true 1"), T);
        s.line(&header(COUNTERS, &[("BurnerOperationHours", "integer")]), T);
        s.line(&format!("2026-11-30T00:53:20 {COUNTERS} 512"), T);
        let v = s.snapshot(T);
        assert!(v.online && v.reported);
        assert_eq!(v.values["flow_temperature"], json!(52.13));
        assert_eq!(v.values["temperature_difference"], json!(10.88));
        assert_eq!(v.values["flame"], true);
        assert!(v.values["oem_fault_code"].is_null());
        assert!(v.values["pressure"].is_null());
        let stale = s.snapshot(T + STALE);
        assert!(!stale.online && stale.reported);
        assert!(stale.values["flame"].is_null());
        assert_eq!(stale.values["burner_hours"], 512);
        assert_eq!(stale.values["modulation_capable"], true);
        assert_eq!(stale.values["diagnostics_updated"], iso_time(T));
    }

    #[test]
    fn rejects_wrong_layout_future_and_out_of_order_records() {
        let mut s = Samples::default();
        let fields = &[("Timestamp", "integer"), ("SourceOn", "integer")];
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        assert!(!s.snapshot(T).reported, "headerless record is not guessed");
        s.line(&header(DIAG, fields), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        for t in [T - 1, T + FUTURE + 1] {
            s.line(&format!("2026-11-30T00:53:20 {DIAG} {t} 0"), T);
        }
        s.line(&format!("2026-11-30T00:53:20 %{DIAG} garbage"), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 0"), T);
        assert_eq!(s.snapshot(T).values["flame"], true);
        s.line(&header(DIAG, &[("Timestamp", "integer"), ("SourceOn", "decimal")]), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        assert!(!s.snapshot(T).online);
        assert!(s.snapshot(T).values["flame"].is_null());
        s.line(&header(DIAG, fields), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 0"), T);
        assert_eq!(s.snapshot(T).values["flame"], false);
    }

    #[test]
    fn a_newer_non_opentherm_report_clears_live_telemetry() {
        let mut s = Samples::default();
        s.line(&header(DIAG, &[("Timestamp", "integer"), ("SourceOn", "integer")]), T);
        s.line(&format!("2026-11-30T00:53:20 {DIAG} {T} 1"), T);
        s.line(&header(INFO, &[("OpenThermCapable", "boolean")]), T);
        s.line(&format!("2026-11-30T00:53:21 {INFO} false"), T + 1);
        let view = s.snapshot(T + 1);
        assert!(view.reported && !view.online);
        assert!(!view.capable, "never said it was on OpenTherm: nothing of it announced");
        assert!(view.values["flame"].is_null());
        s.line(&format!("2026-11-30T00:53:22 {DIAG} {} 0", T + 2), T + 2);
        assert!(s.snapshot(T + 2).online);
    }

    #[test]
    fn the_supply_limits_range_is_the_boilers_within_ours() {
        let mut s = Snapshot::default();
        let mut range = |low: Value, high: Value| {
            s.values.insert("heating_min_setpoint".into(), low);
            s.values.insert("heating_max_setpoint".into(), high);
            s.supply_limits()
        };
        assert_eq!(range(Value::Null, Value::Null), Some((30, 90)), "the boiler gives none");
        assert_eq!(range(json!(40.2), json!(80.8)), Some((41, 80)));
        assert_eq!(range(json!(0), json!(127)), Some((30, 90)));
        assert_eq!(range(json!(-5), json!(70)), Some((30, 70)));
        assert_eq!(range(json!(60), json!(50)), None);
        assert_eq!(range(json!(20), json!(0)), None);
        assert_eq!((whole(60.0), whole(60.5), whole(-1.0), whole(f64::NAN)), (Some(60), None, None, None));
    }

    #[test]
    fn control_without_a_boiler_does_not_discover_one() {
        let mut s = Samples::default();
        s.line(&header(CONTROL, &[("ControllerName", "string"), ("BoilerSetPoint", "decimal")]), T);
        s.line(&format!("2026-11-30T00:53:20 {CONTROL} \"True Radiant\" 48"), T);
        assert!(!s.snapshot(T).reported);
        s.line(&header(INFO, &[("OpenThermCapable", "boolean")]), T);
        s.line(&format!("2026-11-30T00:53:20 {INFO} true"), T);
        assert!(s.snapshot(T).reported);
        assert!(!s.snapshot(T).online);
        assert_eq!(s.snapshot(T).values["requested_flow_temperature"], 48);
    }
}
