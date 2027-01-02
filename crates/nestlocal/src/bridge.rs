//! The Home Assistant side: MQTT discovery for the thermostat, one JSON
//! state topic every entity reads from, and command topics that change
//! buckets. A changed bucket goes to nlclient on its held subscribe; what
//! the unit then does comes back through its own PUTs, so Home Assistant
//! shows what the unit did, not what was asked.
//!
//!   <prefix>/<serial>/availability     online while nlclient calls in and the
//!                                      broker has nestlocal, else offline
//!                                      (retained, will)
//!   <prefix>/<serial>/state            the computed state (retained): the
//!                                      buckets' fields, and nestlocal's own,
//!                                      as battery_low (battery.rs) and
//!                                      temperature_offset (offset.rs)
//!   <prefix>/<serial>/raw/<bucket>     each bucket, whole (retained)
//!   <prefix>/<serial>/heating_times    the heating schedule, by day (retained)
//!   <prefix>/<serial>/hot_water_times  the hot water schedule, by day (retained)
//!   <prefix>/<serial>/motion           ON at each PIR event (motion.rs)
//!   <prefix>/<serial>/near             ON at each proximity event
//!   <prefix>/<serial>/light            the ambient light sensor: {"visible",
//!                                      "infrared"}, in its own counts
//!                                      (telemetry.rs; retained)
//!   <prefix>/<serial>/power            the backplate's power: {"external",
//!                                      "input"} (telemetry.rs; retained)
//!   <prefix>/<serial>/update           this build and the latest release, with
//!                                      -update-repo (update.rs; retained)
//!   <prefix>/<serial>/opentherm/state  the boiler's readings, on a Heat Link's
//!                                      OpenTherm (opentherm.rs, retained)
//!   <prefix>/<serial>/opentherm/availability
//!                                      whether its measurements are current
//!   <prefix>/<serial>/ui/protocol      what of the home screen cards this build
//!                                      understands (ui::PROTOCOL; retained)
//!   <prefix>/<serial>/ui/screen        who lit the display last, and how it
//!                                      stands (ui/mod.rs; retained)
//!   <prefix>/<serial>/focus            the Focus card's timer (ui/focus.rs:
//!                                      state, ends, block, today, busy, ...;
//!                                      retained), and focus/event what just
//!                                      happened to it (focus_done, ...)
//!   <prefix>/<serial>/set/opentherm_live_supply_limit
//!                                      the most the Nest may ask the boiler's
//!                                      flow to be, whole °C; ignored when
//!                                      retained (opentherm/live.rs)
//!   <prefix>/<serial>/set/<command>    Home Assistant's commands; for the
//!                                      home screen cards ui, art/<entity>,
//!                                      screen_on (ON/OFF, retained),
//!                                      screen_wake, test_screen (wakes it,
//!                                      then reports on ui/screen),
//!                                      alert (notifications),
//!                                      alarm_result (an alarm command's answer),
//!                                      glance_try (a glance shown for 20 s;
//!                                      empty ends it) and focus (the Focus
//!                                      card's timer: {"command": "start",
//!                                      "minutes": 50}, pause, resume, toggle,
//!                                      skip, stop, busy_on, busy_off, length)
//!   <prefix>/<serial>/set/act_as_thermostat
//!                                      ON/OFF: OFF makes it a panel on the
//!                                      wall, its heating and hot water off
//!                                      and only its sensors announced (role.rs)
//!   <prefix>/<serial>/set/wwn_boiler_option
//!                                      ON/OFF: heat through W1 without a
//!                                      Heat Link, from the next start; the
//!                                      unit reboots (heatlink.rs)
//!   <prefix>/<serial>/set/heat_control ON/OFF: Home Assistant decides when
//!                                      to heat (demand.rs)
//!   <prefix>/<serial>/set/call_for_heat
//!                                      Home Assistant's ask: {"heat": true,
//!                                      "lease": 600, "rooms": [...]}, or
//!                                      ON/OFF, renewed every 4 minutes
//!                                      (demand.rs)
//!   <prefix>/<serial>/set/call_for_hot_water
//!                                      ON, OFF or {"on": true, "lease": 600}:
//!                                      the boost runs on while asked
//!                                      (hotwater.rs)
//!   <prefix>/<serial>/set/temperature_offset
//!                                      °C added to the backplate's reading,
//!                                      -5 to 5, with -external-temperature
//!                                      (offset.rs)
//!   <prefix>/<serial>/set/time_zone    a tz database name (retained): the
//!                                      zone the Nest's own screens and
//!                                      schedule keep, from its next weather
//!                                      fetch (weather.rs)
//!   <prefix>/<serial>/set/raw/<bucket> merge a JSON object into a bucket
//!                                      (anything the entities don't cover)

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::sync::mpsc;

use crate::clock;
use crate::commands::{ECO_HIGH, ECO_LOW};
use crate::fields;
use crate::json::{num, number, sprint, truthy, Fields};
use crate::liveness::Liveness;
use crate::occupancy::Occupancy;
use crate::logf;
use crate::mqtt;
use crate::store::{Object, Store};
use crate::weather::Outdoor;

/// The update entity's discovery components and keys (update.rs): the
/// update itself, and its check button.
const UPDATE_ENTITIES: [(&str, &str); 3] = [("update", "nestlocal"), ("button", "check_update"), ("switch", "update_pre_releases")];
/// What -external-temperature adds (announce).
const SENSOR_ENTITIES: [(&str, &str); 3] = [("sensor", "external_temperature"), ("sensor", "temperature_source"), ("number", "temperature_offset")];
/// What stays announced while the Nest isn't a thermostat (role.rs): what
/// it senses and what keeps it, besides the motion sensors; nothing that
/// controls or reports heating.
const PANEL_ENTITIES: [&str; 27] = ["wwn_boiler_option", "current_temperature", "current_humidity", "backplate_temperature", "battery_level",
    "battery_low", "rssi", "local_ip", "occupancy", "light_level", "infrared_light", "external_power", "backplate_input_voltage",
    "temperature_scale", "act_as_thermostat",
    "memory_used", "memory_left", "nest_page_faults", "memory_pressure", "cards_paused", "resume_cards",
    "nest_app_restarts", "nest_app_trouble", "ui_frame_typical", "ui_frame_slowest", "screen_lit_by", "test_screen"];

/// Whether the entity `key` stays announced while the Nest isn't a thermostat.
fn on_a_panel(key: &str) -> bool {
    PANEL_ENTITIES.contains(&key) || UPDATE_ENTITIES.iter().any(|(_, k)| *k == key)
        || crate::motion::Sensor::ALL.iter().any(|s| s.key() == key)
}

pub struct Bridge {
    pub serial: String,
    pub base: String,
    discovery: String,
    pub store: Arc<Store>,
    pub outdoor: Arc<Outdoor>,
    live: Option<Arc<Liveness>>,
    /// nlclient runs with using_wwn_boiler: it heats while it reports
    /// can_heat false (heatlink.rs).
    pub wwn_boiler: bool,
    /// The stand-in sensor, with -external-temperature (sensor/).
    pub sensor: OnceLock<Arc<crate::sensor::Sensor>>,
    /// Someone about lately: motion.rs's events, held (occupancy.rs).
    pub occupancy: Arc<Occupancy>,
    /// What a boiler on the Heat Link's OpenTherm says of itself, and what of
    /// it went out (opentherm.rs).
    pub opentherm: Arc<crate::opentherm::Watch>,
    boiler: Mutex<Option<crate::opentherm::Snapshot>>,
    mqtt: OnceLock<mqtt::Client>,
    /// The unit's wakes since nestlocal started (wake.rs).
    wakes: AtomicU64,
    announced: Mutex<Option<BTreeMap<String, String>>>, // discovery topic -> config last published
    time_asked: Mutex<Option<SystemTime>>, // when ask_time last asked, wall clock
    time_ok: mpsc::Sender<()>,             // Home Assistant answered in time
    time_ok_rx: Mutex<Option<mpsc::Receiver<()>>>,
    sensors: std::sync::atomic::AtomicBool, // motion.rs follows nlclient's log
    /// The ambient light sensor's readings, and what of them went out.
    light: Mutex<crate::telemetry::Light>,
    /// The backplate's power, and what of it went out.
    power: Mutex<crate::telemetry::Power>,
    /// Whether the battery runs low (battery.rs).
    battery: Mutex<crate::battery::Battery>,
    /// The Focus card's timer as the UI last told it, for a new connection.
    focus: Mutex<Option<String>>,
    /// How the display stands, as the UI last said, for the same.
    screen: Mutex<Option<String>>,
    /// Home Assistant's home screen cards (ui/).
    pub ui: Arc<crate::ui::Ui>,
    /// The releases the update entity offers, with -update-repo (update.rs).
    updates: OnceLock<crate::update::Updates>,
    /// This bridge, for what a command starts that outlives it.
    me: std::sync::Weak<Bridge>,
    /// Whether it acts as a thermostat (role.rs).
    pub role: crate::role::Role,
    /// Whether Home Assistant decides when to heat (demand.rs).
    pub heat_control: crate::demand::HeatControl,
    /// What the backplate's reading is corrected by (offset.rs).
    pub offset: crate::offset::Offset,
}

impl Bridge {
    pub fn new(prefix: &str, discovery: &str, serial: &str, store: Arc<Store>, outdoor: Arc<Outdoor>,
               live: Option<Arc<Liveness>>, wwn_boiler: bool) -> Arc<Bridge> {
        let (time_ok, time_ok_rx) = mpsc::channel(1);
        Arc::new_cyclic(|me| Bridge {
            serial: serial.into(),
            base: format!("{prefix}/{serial}"),
            discovery: discovery.into(),
            store,
            outdoor,
            live,
            wwn_boiler,
            sensor: OnceLock::new(),
            occupancy: Arc::new(Occupancy::default()),
            opentherm: Default::default(),
            boiler: Mutex::new(None),
            mqtt: OnceLock::new(),
            wakes: AtomicU64::new(0),
            announced: Mutex::new(None),
            time_asked: Mutex::new(None),
            time_ok,
            time_ok_rx: Mutex::new(Some(time_ok_rx)),
            sensors: std::sync::atomic::AtomicBool::new(false),
            light: Default::default(),
            power: Default::default(),
            battery: Default::default(),
            focus: Mutex::new(None),
            screen: Mutex::new(None),
            ui: Default::default(),
            updates: OnceLock::new(),
            me: me.clone(),
            role: Default::default(),
            heat_control: Default::default(),
            offset: Default::default(),
        })
    }

    /// What regulates, with the stand-in sensor: it, or the backplate.
    pub fn temperature_source(&self) -> Option<&'static str> {
        let sensor = self.sensor.get()?;
        let active = crate::sensor::selected(&self.store, &self.serial, &sensor.bucket);
        Some(if active { sensor.source() } else { "backplate" })
    }

    /// Takes readings for the sensor and shows what it does.
    pub fn attach_sensor(self: &Arc<Self>, sensor: Arc<crate::sensor::Sensor>) {
        let bridge = Arc::downgrade(self);
        sensor.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        self.offset.start(crate::sensor::boot_time());
        let _ = self.sensor.set(sensor);
    }

    /// The backplate's reading from motion.rs, taken `at` since boot: with an
    /// offset it may be the stand-in sensor's (offset.rs).
    pub fn backplate(&self, celsius: f64, at: Duration) {
        let Some(sensor) = self.sensor.get().filter(|_| self.role.acting()) else { return };
        if let Some(act) = self.offset.backplate(celsius, at, crate::sensor::boot_time(), sensor.timeout()) {
            self.offset_act(sensor, act, false);
        }
    }

    /// Says that an offset has no readings to work from, if so.
    pub fn offset_unheard(&self) {
        if self.sensor.get().is_some() && self.role.acting() && self.offset.unheard(crate::sensor::boot_time()) {
            logf!("temperature offset: no reading of the backplate's in nlclient's log: the offset does nothing");
        }
    }

    /// set/temperature_offset: the offset, °C.
    pub fn set_offset(&self, arg: &str) -> Result<(), String> {
        let sensor = self.sensor.get().ok_or("this unit runs without -external-temperature")?;
        if !self.role.acting() {
            return Err("not acting as a thermostat".into());
        }
        let act = self.offset.set(arg, crate::sensor::boot_time(), sensor.timeout())?;
        logf!("temperature offset: {} °C", self.offset.get());
        if let Some(act) = act {
            self.offset_act(sensor, act, true);
        }
        self.publish_state();
        Ok(())
    }

    /// Does what the offset asks of the stand-in sensor; `asked` as Home
    /// Assistant set it.
    fn offset_act(&self, sensor: &crate::sensor::Sensor, act: crate::offset::Act, asked: bool) {
        let (celsius, at) = match act {
            crate::offset::Act::Feed(celsius, at) => (celsius, at),
            crate::offset::Act::Stop => {
                sensor.clear();
                return crate::sensor::deselect(&self.store, &self.serial, &sensor.bucket);
            }
        };
        let first = !sensor.has_reading();
        match sensor.renew(celsius, at) {
            Ok(true) => logf!("temperature offset: reading {celsius:.2} °C"),
            Ok(false) => {}
            Err(e) => return logf!("temperature offset: {celsius} °C: {e}"),
        }
        // Only the first chooses the sensor, as a room thermometer's: the
        // backplate chosen since on the Nest's own menu stays.
        if first || asked {
            crate::sensor::select(&self.store, &self.serial, &sensor.bucket);
        }
    }

    /// Offers `repo`'s latest release on an update entity, checked daily and
    /// when Home Assistant presses its check button, and installs it with
    /// `key` (update.rs).
    pub fn offer_updates(self: &Arc<Self>, repo: &str, key: Option<[u8; 32]>) {
        if self.updates.set(crate::update::Updates::new(repo, key)).is_ok() {
            tokio::spawn(self.clone().check_updates());
        }
    }

    /// Home Assistant pressed Install: download, check and install the
    /// latest release, then restart into it under monit.
    pub fn install_update(self: &Arc<Self>) {
        use crate::update::Progress;
        let Some(updates) = self.updates.get() else {
            return logf!("update: install: no -update-repo");
        };
        if matches!(*updates.progress.lock().unwrap(), Progress::Downloading(_) | Progress::Restarting) {
            return logf!("update: install: already installing");
        }
        *updates.progress.lock().unwrap() = Progress::Downloading(0);
        self.publish_update();
        let bridge = self.clone();
        tokio::spawn(async move {
            let Some(updates) = bridge.updates.get() else { return };
            // Asleep, the unit would drop the download.
            let _ = crate::wake::stay_awake(crate::wake::MAX_STAY_AWAKE);
            let shown = bridge.clone();
            let result = updates.install(&crate::update::Paths::unit(), move |percent| {
                if let Some(u) = shown.updates.get() {
                    *u.progress.lock().unwrap() = Progress::Downloading(percent);
                }
                shown.publish_update();
            }).await;
            match result {
                Ok(version) => {
                    logf!("update: installed {version}; restarting into it");
                    *updates.progress.lock().unwrap() = Progress::Restarting;
                    bridge.publish_update();
                    // monit stops this process: the restart runs detached
                    // (the shell exits at once, and is waited for).
                    let restart = std::process::Command::new("sh")
                        .args(["-c", "(sleep 2; monit restart nestlocal) > /dev/null 2>&1 &"]).status();
                    if let Err(e) = restart {
                        logf!("update: monit restart: {e}; restarting by exiting");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    logf!("update: install: {e}");
                    *updates.progress.lock().unwrap() = Progress::Failed(e);
                    let _ = crate::wake::stay_awake(0);
                    bridge.publish_update();
                }
            }
        });
    }

    /// An install left this build pending: once nlclient is talking to it,
    /// clear it, so nestlocal.init stops counting towards a rollback. One
    /// that is not healthy within PENDING_HEALTHY exits to be started again.
    async fn commit_update(self: Arc<Self>, version: String) {
        const PENDING_HEALTHY: Duration = Duration::from_secs(600);
        let _ = crate::wake::stay_awake(crate::wake::MAX_STAY_AWAKE);
        let started = SystemTime::now();
        loop {
            if self.live.as_ref().is_none_or(|l| l.alive()) {
                crate::update::commit();
                let _ = crate::wake::stay_awake(0);
                logf!("update: {version} is running and nlclient talks to it; committed");
                match crate::update::install_init(std::path::Path::new(crate::update::INIT_SCRIPT)) {
                    Ok(true) => logf!("update: installed this build's {}", crate::update::INIT_SCRIPT),
                    Ok(false) => {}
                    Err(e) => logf!("update: {e}"),
                }
                self.publish_update();
                return;
            }
            if started.elapsed().unwrap_or_default() > PENDING_HEALTHY {
                logf!("update: {version} pending, but nlclient has not called in; exiting to be started again");
                std::process::exit(1);
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn check_updates(self: Arc<Self>) {
        let Some(updates) = self.updates.get() else { return };
        loop {
            let pressed = tokio::select! {
                () = updates.check.notified() => true,
                () = tokio::time::sleep(crate::update::TICK) => false,
            };
            let connected = self.mqtt.get().is_some_and(|c| c.is_connected());
            if !connected || !(pressed || crate::update::due(*updates.checked.lock().unwrap(), SystemTime::now())) {
                continue;
            }
            match updates.refresh().await {
                Ok(Some(r)) => logf!("update: {} has {} (this is {})", updates.repo, r.tag, crate::update::VERSION),
                Ok(None) => logf!("update: {} has no release yet", updates.repo),
                Err(e) => logf!("update: {}: {e}", updates.repo),
            }
            self.publish_update();
        }
    }

    pub fn me(&self) -> Option<Arc<Self>> {
        self.me.upgrade()
    }

    /// Without -update-repo, the update entity a run with it left retained
    /// on the broker: its discovery configs and its state. Cleared once, at
    /// the first announce, so turning updates off removes the entities.
    fn stale_update_topics(&self, id: &str) -> Vec<String> {
        if self.updates.get().is_some() {
            return Vec::new();
        }
        UPDATE_ENTITIES.iter().map(|(component, key)| format!("{}/{component}/{id}/{key}/config", self.discovery))
            .chain([format!("{}/update", self.base), format!("{}/update/pre_releases", self.base)]).collect()
    }

    /// The stand-in sensor's entities, from a run with -external-temperature,
    /// on a start without it: retained, they would outlive the option.
    fn stale_sensor_topics(&self, id: &str) -> Vec<String> {
        if self.sensor.get().is_some() {
            return Vec::new();
        }
        SENSOR_ENTITIES.iter().map(|(component, key)| format!("{}/{component}/{id}/{key}/config", self.discovery)).collect()
    }

    pub fn updates(&self) -> Option<&crate::update::Updates> {
        self.updates.get()
    }

    pub(crate) fn publish_update(&self) {
        if let Some(updates) = self.updates.get() {
            let state = crate::update::state(updates.latest.lock().unwrap().as_ref(),
                                             &updates.progress.lock().unwrap(), crate::update::failed().as_deref());
            self.publish(&format!("{}/update", self.base), true, state.to_string().as_bytes());
            let on: &[u8] = if updates.pre_releases() { b"ON" } else { b"OFF" };
            self.publish(&format!("{}/update/pre_releases", self.base), true, on);
        }
    }

    /// motion.rs follows the unit's sensor events: announce their sensors.
    pub fn has_sensors(&self) {
        self.sensors.store(true, std::sync::atomic::Ordering::Relaxed);
        self.publish_state();
    }

    /// A sensor event from motion.rs, sensed at `at` (seconds since 1970).
    /// Not retained: Home Assistant clears the sensor after its hold
    /// (off_delay), and an old ON must not come back when it restarts. Every
    /// event keeps the unit occupied too (occupancy.rs).
    pub fn sensor_event(&self, sensor: crate::motion::Sensor, at: i64) {
        self.publish(&format!("{}/{}", self.base, sensor.key()), false, b"ON");
        self.occupancy.sensed(at);
    }

    /// The ambient light sensor's reading from motion.rs, on <base>/light
    /// (retained: the unit reads it only while awake), as it moves
    /// (telemetry.rs).
    pub fn light(&self, visible: u32, infrared: u32) {
        let due = self.light.lock().unwrap().take((visible, infrared), crate::sensor::boot_time());
        self.publish_light(due);
    }

    /// Now and then, from motion.rs: a light reading held back may be due.
    pub fn light_due(&self) {
        let due = self.light.lock().unwrap().due(crate::sensor::boot_time());
        self.publish_light(due);
    }

    fn publish_light(&self, reading: Option<(u32, u32)>) {
        if let Some((visible, infrared)) = reading {
            let payload = serde_json::json!({"visible": visible, "infrared": infrared}).to_string();
            self.publish(&format!("{}/light", self.base), true, payload.as_bytes());
        }
    }

    /// The memory's reading from health.rs (the gen 2's), on <base>/memory.
    fn publish_memory(&self, reading: &crate::health::Reading, faults: u64, level: crate::health::Level, paused: bool) {
        let megabytes = |kb: u64| (kb as f64 / 102.4).round() / 10.0;
        let payload = serde_json::json!({
            "used": megabytes(reading.own_kb), "left": megabytes(reading.free_kb),
            "faults": faults, "level": level.name(), "cards_paused": paused,
        }).to_string();
        self.publish(&format!("{}/memory", self.base), true, payload.as_bytes());
    }

    /// The backplate's power from motion.rs, on <base>/power (retained: the
    /// unit reads it only while awake), as it moves (telemetry.rs): whether
    /// the unit has external power, and the voltage on the terminals to
    /// 0.1 V.
    pub fn power(&self, input: f32, output: f32) {
        let external = output >= crate::motion::EXTERNAL_V;
        if self.power.lock().unwrap().take(external, input) {
            self.publish_power(Some((external, input)));
        }
    }

    fn publish_power(&self, reading: Option<(bool, f32)>) {
        if let Some((external, input)) = reading {
            let payload = serde_json::json!({"external": external, "input": (f64::from(input) * 10.0).round() / 10.0}).to_string();
            self.publish(&format!("{}/power", self.base), true, payload.as_bytes());
        }
    }

    /// The battery's voltage from motion.rs.
    pub fn battery(&self, volts: f64) {
        let low = self.battery.lock().unwrap().logged(volts);
        if self.battery_is(low, volts) {
            self.publish_state();
        }
    }

    /// Takes the battery turning low or charged, if it did.
    fn battery_is(&self, low: Option<bool>, volts: f64) -> bool {
        let Some(low) = low else { return false };
        logf!("battery: {} at {volts:.2} V", if low { "low: the screen goes dark sooner" } else { "not low" });
        self.ui.battery(low);
        true
    }

    /// Connects to the broker, and from then on publishes every change and
    /// takes Home Assistant's commands.
    pub fn run(self: &Arc<Self>, broker: &mqtt::Broker, user: &str, password: &str,
               tls: Option<Arc<rustls::ClientConfig>>) {
        let options = mqtt::Options {
            client_id: format!("nestlocal-{}", self.serial),
            user: (!user.is_empty()).then(|| user.to_string()),
            password: password.into(),
            will: (format!("{}/availability", self.base), b"offline".to_vec()),
            tls,
        };
        let (client, connection) = mqtt::Client::new(broker.clone(), options);
        let _ = self.mqtt.set(client);
        let bridge = self.clone();
        self.store.watch(move |o| bridge.changed(o));
        let bridge = Arc::downgrade(self);
        self.occupancy.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.publish_state();
            }
        });
        let bridge = Arc::downgrade(self);
        self.opentherm.on_change(move || {
            if let Some(bridge) = bridge.upgrade() {
                bridge.boiler_changed();
            }
        });
        if let Some(live) = &self.live {
            let bridge = self.clone();
            live.on_change(move |alive| bridge.publish_availability(alive));
        }
        tokio::spawn(self.clone().keep_time());
        tokio::spawn(self.clone().keep_heat_control());
        if let Some(version) = crate::update::pending() {
            tokio::spawn(self.clone().commit_update(version));
        }
        tokio::spawn(connection.run(self.clone()));
    }

    /// Asks Home Assistant for the time (its time automation); the answer
    /// comes to <base>/set/time.
    fn ask_time(&self) {
        let Some(c) = self.mqtt.get().filter(|c| c.is_connected()) else {
            return;
        };
        // The wall clock, not the monotonic one: that one stops while the
        // unit sleeps, and an answer that waited out a sleep must count as
        // late.
        *self.time_asked.lock().unwrap() = Some(SystemTime::now());
        c.publish(&format!("{}/time/request", self.base), b"", 0, false);
    }

    /// Takes Home Assistant's answer, seconds since 1970, if it is prompt.
    pub fn time_answer(&self, arg: &str) -> Result<(), String> {
        let seconds = arg.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 1e9)
            .ok_or("expected seconds since 1970")?;
        let Some(asked) = self.time_asked.lock().unwrap().take() else {
            return Ok(()); // not asked
        };
        if clock::answer(asked, UNIX_EPOCH + Duration::from_secs_f64(seconds), "Home Assistant") {
            let _ = self.time_ok.try_send(());
        }
        Ok(())
    }

    /// Asks Home Assistant for the time every minute until it answers, then
    /// every 6 hours.
    async fn keep_time(self: Arc<Self>) {
        let Some(mut answered) = self.time_ok_rx.lock().unwrap().take() else {
            return;
        };
        loop {
            self.ask_time();
            tokio::select! {
                Some(()) = answered.recv() => tokio::time::sleep(clock::RECHECK).await,
                _ = tokio::time::sleep(clock::RETRY) => {}
            }
        }
    }

    fn connected(&self) {
        logf!("mqtt: connected");
        *self.announced.lock().unwrap() = None;
        *self.boiler.lock().unwrap() = None;
        if let Some(c) = self.mqtt.get() {
            c.subscribe(&format!("{}/set/#", self.base));
            c.subscribe("homeassistant/status");
        }
        self.publish_availability(self.live.as_ref().is_some_and(|l| l.alive()));
        if let Some(c) = self.mqtt.get() {
            c.publish(&format!("{}/ui/protocol", self.base), crate::ui::PROTOCOL.to_string().as_bytes(), 1, true);
        }
        self.ask_time();
        self.publish_update();
        if let Some(updates) = self.updates.get().filter(|u| crate::update::due(*u.checked.lock().unwrap(), SystemTime::now())) {
            updates.check.notify_one();
        }
        for o in self.store.all() {
            self.publish_raw(&o);
        }
        self.publish_state();
        // What nothing repeats until it changes.
        let light = self.light.lock().unwrap().again(crate::sensor::boot_time());
        self.publish_light(light);
        let power = self.power.lock().unwrap().again();
        self.publish_power(power);
        if let Some(state) = &*self.focus.lock().unwrap() {
            self.publish_focus(state);
        }
        if let Some(report) = &*self.screen.lock().unwrap() {
            self.publish(&format!("{}/ui/screen", self.base), true, report.as_bytes());
        }
    }

    fn publish_focus(&self, state: &str) {
        self.publish(&format!("{}/focus", self.base), true, state.as_bytes());
    }

    fn message(&self, topic: &str, payload: &[u8]) {
        if topic == "homeassistant/status" {
            if payload == b"online" {
                // Home Assistant restarted: announce again.
                *self.announced.lock().unwrap() = None;
                self.publish_state();
            }
        } else if topic.starts_with(&format!("{}/set/", self.base)) {
            self.command(topic, payload);
        }
    }

    /// The unit woke (wake.rs): the connection checks its keepalive, and a
    /// Call for heat whose lease ran out asleep is let go.
    pub fn woke(&self) {
        self.woke_at(chrono::Utc::now().timestamp(), crate::demand::Local::now());
    }

    /// Woke at `now`, seconds since 1970, and `at` in the week.
    pub(crate) fn woke_at(&self, now: i64, at: crate::demand::Local) {
        self.wakes.fetch_add(1, Ordering::Relaxed);
        if let Some(c) = self.mqtt.get() {
            c.woke();
        }
        self.tick_heat_control(now, at);
    }

    /// What the connection has left to do before the unit sleeps (wake.rs).
    pub fn broker(&self) -> crate::wake::Broker {
        self.mqtt.get().map_or_else(Default::default, |c| crate::wake::Broker {
            waiting: c.holds_awake() || self.opentherm.writing(), quiet: c.quiet(), queued: c.queued(),
        })
    }

    fn publish_availability(&self, alive: bool) {
        if let Some(c) = self.mqtt.get() {
            c.publish(&format!("{}/availability", self.base), if alive { "online" } else { "offline" }.as_bytes(), 1, true);
        }
    }

    fn publish(&self, topic: &str, retain: bool, payload: &[u8]) {
        if let Some(c) = self.mqtt.get() {
            c.publish(topic, payload, 0, retain);
        }
    }

    fn changed(&self, o: &Object) {
        let device = o.key == format!("device.{}", self.serial);
        if let Some(volts) = number(o.value.get("battery_level")).filter(|_| device) {
            let low = self.battery.lock().unwrap().reported(volts, crate::sensor::boot_time());
            self.battery_is(low, volts);
        }
        self.publish_raw(o);
        self.publish_state();
        if device {
            self.keep_farsight();
        }
    }

    fn publish_raw(&self, o: &Object) {
        let typ = o.key.split_once('.').map_or(o.key.as_str(), |(t, _)| t);
        self.publish(&format!("{}/raw/{typ}", self.base), true, Value::Object(o.value.clone()).to_string().as_bytes());
    }

    /// Buckets of this unit, by type: device, shared, ... With
    /// using_wwn_boiler, shared has can_heat true, as the unit heats.
    pub fn buckets(&self) -> BTreeMap<String, Fields> {
        self.store.all().into_iter().filter_map(|o| {
            let (typ, id) = o.key.split_once('.').unwrap_or((o.key.as_str(), ""));
            (id == self.serial).then(|| {
                let mut value = o.value.clone();
                if self.wwn_boiler && typ == "shared" {
                    value.insert("can_heat".into(), true.into());
                }
                (typ.to_string(), value)
            })
        }).collect()
    }

    /// What nlclient runs with since heatlink.rs restarted it.
    pub(crate) fn publish_state(&self) {
        let buckets = self.buckets();
        let (Some(dev), Some(sh)) = (buckets.get("device"), buckets.get("shared")) else {
            return; // the unit has not reported yet
        };
        self.announce(dev, sh);
        let shown = self.shown(dev, sh);
        self.publish(&format!("{}/state", self.base), true, Value::Object(shown).to_string().as_bytes());
        self.publish_boiler();
        // While Home Assistant decides when to heat, the schedule it shows
        // is the Nest's own, kept aside (demand.rs).
        let aside = self.heat_control.aside_schedule(buckets.get("schedule"));
        if let Some(s) = aside.as_ref().or(buckets.get("schedule")) {
            let simple = crate::schedule::simple(s, &sprint(dev.get("temperature_scale")));
            self.publish(&format!("{}/heating_times", self.base), true, simple.to_string().as_bytes());
        }
        if let Some(hw) = self.hot_water_schedule() {
            let times = crate::hotwater::simple(&hw.value);
            self.publish(&format!("{}/hot_water_times", self.base), true, times.to_string().as_bytes());
        }
    }

    /// The boiler says something new: its entities, if it has any more now,
    /// and what they show. The rest of the state stands.
    fn boiler_changed(&self) {
        let now = self.opentherm.snapshot();
        let more = self.boiler.lock().unwrap().as_ref()
            .is_none_or(|last| (&last.seen, last.supply_range) != (&now.seen, now.supply_range));
        if more {
            self.publish_state();
        } else {
            self.publish_boiler();
        }
    }

    /// The boiler's readings and whether they're current, on topics of their
    /// own: only once one has reported, so a home without says nothing.
    fn publish_boiler(&self) {
        let snapshot = self.opentherm.snapshot();
        let mut last = self.boiler.lock().unwrap();
        if !snapshot.reported || last.as_ref() == Some(&snapshot) {
            return;
        }
        let state = Value::Object(snapshot.values.clone()).to_string();
        self.publish(&format!("{}/opentherm/state", self.base), true, state.as_bytes());
        let current = if snapshot.online { "online" } else { "offline" };
        self.publish(&format!("{}/opentherm/availability", self.base), true, current.as_bytes());
        *last = Some(snapshot);
    }

    /// The hot water schedule's bucket, once nlclient has synced it.
    pub fn hot_water_schedule(&self) -> Option<crate::store::Object> {
        self.store.all().into_iter().find(|o| o.key.starts_with("custom_schedule.") && crate::hotwater::is_hot_water(&o.value))
    }

    /// The state, with what no bucket holds: occupancy, a low battery, the
    /// external temperature option and the stand-in sensor.
    fn shown(&self, dev: &Fields, sh: &Fields) -> Fields {
        let mut shown = state(dev, sh);
        shown.insert("occupancy".into(), self.occupancy.occupied().into());
        shown.insert("battery_low".into(), self.battery.lock().unwrap().low().map_or(Value::Null, Value::from));
        shown.insert("act_as_thermostat".into(), self.role.acting().into());
        shown.extend(self.heat_control.shown());
        // What it runs with, or what Home Assistant chose for the next start.
        let path = |p| std::path::Path::new(p);
        let wwn = crate::heatlink::chosen(path(crate::heatlink::CHOICE), path(crate::heatlink::RCS)).unwrap_or(self.wwn_boiler);
        shown.insert("wwn_boiler_option".into(), wwn.into());
        if crate::device::current().ble.is_some() {
            shown.insert("external_temperature_option".into(), crate::unit_options::external_temperature().into());
        }
        if let Some(sensor) = self.sensor.get() {
            shown.insert("external_temperature".into(), sensor.reading().map_or(Value::Null, Value::from));
            shown.insert("temperature_source".into(), self.temperature_source().map_or(Value::Null, Value::from));
            shown.insert("temperature_offset".into(), num(self.offset.get()));
        }
        // How the connection fares, since nestlocal started: in the state a
        // reconnection publishes, so a drop shows at once.
        let (reconnects, last_end) = self.mqtt.get().map(mqtt::Client::diagnostics).unwrap_or_default();
        shown.insert("mqtt_reconnects".into(), reconnects.into());
        shown.insert("mqtt_last_disconnect".into(), last_end.map_or(Value::Null, Value::from));
        shown.insert("wakes".into(), self.wakes.load(Ordering::Relaxed).into());
        shown
    }

    /// Publishes Home Assistant discovery, for what this unit's equipment
    /// can do (can_heat, has_fan, ...). Again only when that changes.
    fn announce(&self, dev: &Fields, sh: &Fields) {
        let id = format!("nestlocal_{}", self.serial.to_lowercase());
        let device = fields!{
            "identifiers" => vec![id.clone()],
            "name" => "Nest Thermostat",
            "manufacturer" => "Google Nest",
            "model" => dev.get("model_version").cloned().unwrap_or(Value::Null),
            "sw_version" => dev.get("current_version").cloned().unwrap_or(Value::Null),
            "serial_number" => self.serial.clone(),
        };
        let st = format!("{}/state", self.base);
        let set = format!("{}/set/", self.base);
        let mut configs = BTreeMap::new(); // discovery topic -> config
        let mut add = |component: &str, key: &str, name: &str, extra: Fields| {
            let mut c = fields!{
                "name" => if name.is_empty() { Value::Null } else { name.into() }, // null: the device's own name
                "unique_id" => format!("{id}_{key}"),
                "default_entity_id" => format!("{component}.{id}_{key}"),
                "device" => Value::Object(device.clone()),
                "availability_topic" => format!("{}/availability", self.base),
                "state_topic" => st.clone(),
                // Commands at QoS 1, which the broker queues for the unit's
                // session while it is away; at 0 they would be dropped.
                "qos" => 1,
            };
            for (k, v) in extra {
                if v.is_null() {
                    c.remove(&k);
                } else {
                    c.insert(k, v);
                }
            }
            configs.insert(format!("{}/{component}/{id}/{key}/config", self.discovery), Value::Object(c).to_string());
        };
        let tmpl = |k: &str| format!("{{{{ value_json.{k} }}}}");
        let on_off = |k: &str| format!("{{{{ 'ON' if value_json.{k} else 'OFF' }}}}");

        let (can_heat, can_cool) = (truthy(sh.get("can_heat")), truthy(sh.get("can_cool")));
        let mut modes = vec!["off"];
        if can_heat {
            modes.push("heat");
        }
        if can_cool {
            modes.push("cool");
        }
        if can_heat && can_cool {
            modes.push("heat_cool");
        }
        // What the unit's screen shows; Home Assistant takes a step in its own
        // unit, unconverted.
        let precision = if sprint(dev.get("temperature_scale")) == "F" { 1.0 } else { 0.5 };
        let mut climate = fields!{
            "state_topic" => Value::Null,
            "modes" => modes,
            "temperature_unit" => "C",
            "precision" => num(precision),
            "temp_step" => num(precision),
            "min_temp" => 9,
            "max_temp" => 32,
            "mode_state_topic" => st.clone(),
            "mode_state_template" => tmpl("mode"),
            "mode_command_topic" => format!("{set}mode"),
            "action_topic" => st.clone(),
            "action_template" => tmpl("action"),
            "current_temperature_topic" => st.clone(),
            "current_temperature_template" => tmpl("current_temperature"),
            "current_humidity_topic" => st.clone(),
            "current_humidity_template" => tmpl("current_humidity"),
            "temperature_state_topic" => st.clone(),
            "temperature_state_template" => tmpl("target"),
            "temperature_command_topic" => format!("{set}target"),
            "preset_modes" => vec!["eco"],
            "preset_mode_state_topic" => st.clone(),
            "preset_mode_value_template" => tmpl("preset"),
            "preset_mode_command_topic" => format!("{set}preset"),
        };
        if can_heat && can_cool {
            // Home Assistant clears the single setpoint when a range is active.
            climate.extend(fields!{
                "temperature_state_template" => "{{ value_json.target if value_json.mode != 'heat_cool' else None }}",
                "temperature_low_state_topic" => st.clone(),
                "temperature_low_state_template" => "{{ value_json.target_low if value_json.mode == 'heat_cool' else None }}",
                "temperature_low_command_topic" => format!("{set}target_low"),
                "temperature_high_state_topic" => st.clone(),
                "temperature_high_state_template" => "{{ value_json.target_high if value_json.mode == 'heat_cool' else None }}",
                "temperature_high_command_topic" => format!("{set}target_high"),
            });
        }
        let has_fan = truthy(dev.get("has_fan"));
        if has_fan {
            climate.extend(fields!{
                "fan_modes" => vec!["auto", "on"],
                "fan_mode_state_topic" => st.clone(),
                "fan_mode_state_template" => tmpl("fan_mode"),
                "fan_mode_command_topic" => format!("{set}fan_mode"),
            });
        }
        add("climate", "thermostat", "", climate);

        let sensor = |add: &mut dyn FnMut(&str, &str, &str, Fields), key: &str, name: &str, unit: &str, class: &str, extra: Fields| {
            let mut c = fields!{"value_template" => tmpl(key), "state_class" => "measurement"};
            if !unit.is_empty() {
                c.insert("unit_of_measurement".into(), unit.into());
            }
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            c.extend(extra);
            add("sensor", key, name, c);
        };
        let diag = || fields!{"entity_category" => "diagnostic"};
        sensor(&mut add, "current_temperature", "Temperature", "°C", "temperature", Fields::new());
        sensor(&mut add, "current_humidity", "Humidity", "%", "humidity", Fields::new());
        sensor(&mut add, "backplate_temperature", "Backplate temperature", "°C", "temperature", diag());
        if self.sensor.get().is_some() {
            sensor(&mut add, "external_temperature", "External temperature", "°C", "temperature", diag());
            add("sensor", "temperature_source", "Temperature source",
                fields!{"value_template" => tmpl("temperature_source"), "entity_category" => "diagnostic", "icon" => "mdi:thermometer-lines"});
            // A difference, not a temperature: with the class Home Assistant
            // would take 1 °C for 33.8 °F, so what the Nest shows picks the
            // unit here. Sent in °C either way.
            let mut offset = fields!{
                "command_topic" => format!("{set}temperature_offset"),
                "entity_category" => "config",
                "icon" => "mdi:thermometer-plus",
                "mode" => "box",
            };
            offset.extend(if sprint(dev.get("temperature_scale")) == "F" {
                fields!{
                    "value_template" => "{{ (value_json.temperature_offset * 1.8) | round(1) }}",
                    "command_template" => "{{ (value / 1.8) | round(2) }}",
                    "min" => num(-crate::offset::MOST * 1.8), "max" => num(crate::offset::MOST * 1.8), "step" => num(0.2),
                    "unit_of_measurement" => "°F",
                }
            } else {
                fields!{
                    "value_template" => tmpl("temperature_offset"),
                    "min" => num(-crate::offset::MOST), "max" => num(crate::offset::MOST), "step" => num(0.1),
                    "unit_of_measurement" => "°C",
                }
            });
            add("number", "temperature_offset", "Temperature offset", offset);
        }
        sensor(&mut add, "battery_level", "Battery voltage", "V", "voltage", diag());
        // Unknown ("None") until there are readings enough to say.
        add("binary_sensor", "battery_low", "Battery low", fields!{
            "value_template" => "{{ 'None' if value_json.battery_low is none else 'ON' if value_json.battery_low else 'OFF' }}",
            "device_class" => "battery",
            "entity_category" => "diagnostic",
        });
        sensor(&mut add, "rssi", "WiFi signal", "", "", fields!{"entity_category" => "diagnostic", "icon" => "mdi:wifi"});
        add("sensor", "time_to_target", "Time to temperature",
            fields!{"value_template" => tmpl("time_to_target"), "device_class" => "timestamp"});
        add("sensor", "hvac_action", "HVAC action", fields!{"value_template" => tmpl("action"), "icon" => "mdi:hvac"});
        add("sensor", "local_ip", "IP address",
            fields!{"value_template" => tmpl("local_ip"), "entity_category" => "diagnostic", "icon" => "mdi:ip-network"});
        for (key, name, icon) in [("mqtt_reconnects", "MQTT reconnects", "mdi:connection"), ("wakes", "Wakes", "mdi:sleep-off")] {
            add("sensor", key, name, fields!{"value_template" => tmpl(key), "state_class" => "total_increasing",
                                             "entity_category" => "diagnostic", "icon" => icon});
        }
        add("sensor", "mqtt_last_disconnect", "MQTT last disconnect",
            fields!{"value_template" => tmpl("mqtt_last_disconnect"), "entity_category" => "diagnostic", "icon" => "mdi:lan-disconnect"});
        if truthy(dev.get("has_air_filter")) {
            sensor(&mut add, "filter_runtime_h", "Filter runtime", "h", "duration",
                fields!{"state_class" => "total_increasing", "entity_category" => "diagnostic"});
        }

        let mut binary = |key: &str, name: &str, class: &str, extra: Fields| {
            let mut c = fields!{"value_template" => on_off(key)};
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            c.extend(extra);
            add("binary_sensor", key, name, c);
        };
        if can_heat {
            binary("heating", "Heating", "heat", Fields::new());
        }
        if can_cool {
            binary("cooling", "Cooling", "cold", Fields::new());
        }
        if has_fan {
            binary("fan_running", "Fan", "running", Fields::new());
        }
        for (key, name) in wired_stages(dev) {
            binary(key, name, "running", Fields::new());
        }
        binary("leaf", "Leaf", "", fields!{"icon" => "mdi:leaf"});
        binary("occupancy", "Occupancy", "occupancy", Fields::new());
        binary("preconditioning_active", "Early-On active", "", fields!{"icon" => "mdi:clock-fast"});
        binary("sunlight_correction_active", "Sunblock active", "", fields!{"icon" => "mdi:weather-sunny"});
        binary("hvac_safety_shutoff_active", "Safety shutoff", "problem", fields!{"entity_category" => "diagnostic"});
        if truthy(dev.get("has_air_filter")) {
            binary("filter_replacement_needed", "Filter replacement", "problem", Fields::new());
        }
        if truthy(dev.get("has_hot_water_control")) {
            binary("hot_water_active", "Hot water", "heat", Fields::new());
        }
        if truthy(dev.get("has_humidifier")) {
            binary("humidifier_state", "Humidifier", "running", Fields::new());
        }
        if truthy(dev.get("has_dehumidifier")) {
            binary("dehumidifier_state", "Dehumidifier", "running", Fields::new());
        }
        if self.sensors.load(std::sync::atomic::Ordering::Relaxed) {
            for sensor in crate::motion::Sensor::ALL {
                add("binary_sensor", sensor.key(), sensor.name(), fields!{
                    "state_topic" => format!("{}/{}", self.base, sensor.key()),
                    "device_class" => sensor.device_class(),
                    "off_delay" => sensor.hold(),
                });
            }
            // Raw counts, not lux: the sensor's own scale, for automations
            // to compare (dark, dim, bright).
            for (key, name, field, extra) in [
                ("light_level", "Light level", "visible", Fields::new()),
                ("infrared_light", "Infrared light", "infrared", fields!{"entity_category" => "diagnostic"}),
            ] {
                let mut c = fields!{
                    "state_topic" => format!("{}/light", self.base),
                    "value_template" => format!("{{{{ value_json.{field} }}}}"),
                    "state_class" => "measurement",
                    "icon" => "mdi:brightness-6",
                };
                c.extend(extra);
                add("sensor", key, name, c);
            }
            add("binary_sensor", "external_power", "External power", fields!{
                "state_topic" => format!("{}/power", self.base),
                "value_template" => "{{ 'ON' if value_json.external else 'OFF' }}",
                "device_class" => "power",
            });
            add("sensor", "backplate_input_voltage", "Backplate input voltage", fields!{
                "state_topic" => format!("{}/power", self.base),
                "value_template" => "{{ value_json.input }}",
                "unit_of_measurement" => "V",
                "device_class" => "voltage",
                "state_class" => "measurement",
                "entity_category" => "diagnostic",
            });
        }

        // How smooth the UI is in use (ui::Ui::frame_report): a minute's
        // typical and slowest frame while it animates.
        let frames = format!("{}/ui/frames", self.base);
        for (key, name, field, icon) in [
            ("ui_frame_typical", "Screen frame time", "typical", "mdi:timer-outline"),
            ("ui_frame_slowest", "Slowest screen frame", "slowest", "mdi:timer-alert-outline"),
        ] {
            add("sensor", key, name, fields!{
                "state_topic" => frames.clone(),
                "value_template" => format!("{{{{ value_json.{field} }}}}"),
                "unit_of_measurement" => "ms",
                "device_class" => "duration",
                "state_class" => "measurement",
                "entity_category" => "diagnostic",
                "icon" => icon,
            });
        }

        // Who lights the display for what the UI shows: Nest's app, or Fledge
        // where it doesn't (ui/light.rs); and a test of it, to report.
        let screen = format!("{}/ui/screen", self.base);
        add("sensor", "screen_lit_by", "Screen lit by", fields!{
            "state_topic" => screen.clone(),
            "value_template" => "{{ value_json.lit_by }}",
            "json_attributes_topic" => screen,
            "device_class" => "enum",
            "options" => vec!["nest", "fledge"],
            "entity_category" => "diagnostic",
            "enabled_by_default" => false,
            "icon" => "mdi:monitor-eye",
        });
        add("button", "test_screen", "Test screen", fields!{
            "command_topic" => format!("{set}test_screen"),
            "state_topic" => Value::Null,
            "entity_category" => "diagnostic",
            "enabled_by_default" => false,
            "icon" => "mdi:monitor-shimmer",
        });

        // nlclient's restarts (nest_app.rs), on both generations.
        let nest_app = format!("{}/nest_app", self.base);
        add("sensor", "nest_app_restarts", "Nest app restarts (24 h)", fields!{
            "state_topic" => nest_app.clone(),
            "value_template" => "{{ value_json.restarts_day }}",
            "state_class" => "measurement",
            "entity_category" => "diagnostic",
            "icon" => "mdi:restart",
        });
        add("binary_sensor", "nest_app_trouble", "Nest app restarting", fields!{
            "state_topic" => nest_app,
            "value_template" => "{{ 'ON' if value_json.trouble else 'OFF' }}",
            "device_class" => "problem",
            "entity_category" => "diagnostic",
        });

        // The gen 2's memory (health.rs): what it has to spare is what its
        // cards and nlclient share.
        if crate::device::current().generation == 2 {
            let memory = format!("{}/memory", self.base);
            for (key, name, field, unit, icon) in [
                ("memory_used", "Fledgeling memory", "used", "MB", "mdi:memory"),
                ("memory_left", "Memory left", "left", "MB", "mdi:memory"),
                ("nest_page_faults", "Nest page faults", "faults", "/s", "mdi:harddisk"),
            ] {
                add("sensor", key, name, fields!{
                    "state_topic" => memory.clone(),
                    "value_template" => format!("{{{{ value_json.{field} }}}}"),
                    "unit_of_measurement" => unit,
                    "state_class" => "measurement",
                    "entity_category" => "diagnostic",
                    "icon" => icon,
                });
            }
            add("sensor", "memory_pressure", "Memory pressure", fields!{
                "state_topic" => memory.clone(),
                "value_template" => "{{ value_json.level }}",
                "entity_category" => "diagnostic",
                "icon" => "mdi:gauge",
            });
            add("binary_sensor", "cards_paused", "Cards paused", fields!{
                "state_topic" => memory,
                "value_template" => "{{ 'ON' if value_json.cards_paused else 'OFF' }}",
                "device_class" => "problem",
                "entity_category" => "diagnostic",
            });
            add("button", "resume_cards", "Resume cards", fields!{
                "command_topic" => format!("{set}resume_cards"),
                "entity_category" => "config",
                "icon" => "mdi:play-circle-outline",
            });
        }

        let sw = |add: &mut dyn FnMut(&str, &str, &str, Fields), key: &str, name: &str, icon: &str| {
            add("switch", key, name, fields!{
                "value_template" => on_off(key),
                "command_topic" => format!("{set}{key}"),
                "entity_category" => "config",
                "icon" => icon,
            });
        };
        sw(&mut add, "learning_mode", "Auto-Schedule", "mdi:school");
        sw(&mut add, "auto_away_enable", "Home/Away Assist", "mdi:home-account");
        sw(&mut add, "sunlight_correction_enabled", "Sunblock", "mdi:weather-sunny");
        sw(&mut add, "preconditioning_enabled", "Early-On", "mdi:clock-fast");
        // Regulating from Home Assistant's thermometer (set/external_temperature):
        // a stand-in for the BLE chip, so only on a unit that has one.
        if crate::device::current().ble.is_some() {
            add("switch", "external_temperature_option", "External temperature", fields!{
                "value_template" => on_off("external_temperature_option"),
                "command_topic" => format!("{set}external_temperature_option"),
                "entity_category" => "config",
                "icon" => "mdi:thermometer-bluetooth",
            });
        }
        // A Heat Link model can do without its Heat Link (heatlink.rs).
        if crate::heatlink::heat_link_model(&sprint(dev.get("model_version"))) {
            add("switch", "wwn_boiler_option", "Works With Nest boiler", fields!{
                "value_template" => on_off("wwn_boiler_option"),
                "command_topic" => format!("{set}wwn_boiler_option"),
                "entity_category" => "config",
                "icon" => "mdi:water-boiler",
            });
        }
        if truthy(dev.get("has_hot_water_control")) {
            add("switch", "hot_water_schedule", "Hot water schedule", fields!{
                "value_template" => on_off("hot_water_schedule"),
                "command_topic" => format!("{set}hot_water_schedule"),
                "icon" => "mdi:water-boiler",
            });
            add("select", "hot_water_boost", "Hot water boost", fields!{
                "value_template" => tmpl("hot_water_boost"),
                "command_topic" => format!("{set}hot_water_boost"),
                "options" => vec!["off", "30", "60", "120"],
                "unit_of_measurement" => "min",
                "icon" => "mdi:water-boiler-alert",
            });
        }
        if can_heat {
            sw(&mut add, "away_temperature_low_enabled", "Eco heat limit", "mdi:leaf");
        }
        if can_cool {
            sw(&mut add, "away_temperature_high_enabled", "Eco cool limit", "mdi:leaf");
        }

        let number_entity = |add: &mut dyn FnMut(&str, &str, &str, Fields), key: &str, name: &str,
                             min: f64, max: f64, step: f64, unit: &str, class: &str| {
            let mut c = fields!{
                "value_template" => tmpl(key),
                "command_topic" => format!("{set}{key}"),
                "min" => num(min),
                "max" => num(max),
                "step" => num(step),
                "unit_of_measurement" => unit,
                "entity_category" => "config",
                "mode" => "box",
            };
            // Home Assistant converts a temperature to its own unit system only with the class.
            if !class.is_empty() {
                c.insert("device_class".into(), class.into());
            }
            add("number", key, name, c);
        };
        if can_heat {
            number_entity(&mut add, "away_temperature_low", "Eco heat temperature", ECO_LOW.0, ECO_LOW.1, precision, "°C", "temperature");
        }
        if can_cool {
            number_entity(&mut add, "away_temperature_high", "Eco cool temperature", ECO_HIGH.0, ECO_HIGH.1, precision, "°C", "temperature");
        }
        if truthy(dev.get("has_humidifier")) || truthy(dev.get("has_dehumidifier")) {
            number_entity(&mut add, "target_humidity", "Target humidity", 10.0, 60.0, 5.0, "%", "");
            sw(&mut add, "target_humidity_enabled", "Humidity control", "mdi:water-percent");
        }
        if truthy(dev.get("has_air_filter")) {
            sw(&mut add, "filter_reminder_enabled", "Filter reminder", "mdi:air-filter");
            add("button", "filter_reset", "Reset filter", fields!{
                "command_topic" => format!("{set}filter_reset"),
                "entity_category" => "config",
                "icon" => "mdi:air-filter",
            });
        }
        if has_fan {
            add("select", "fan_timer_duration", "Fan timer duration", fields!{
                "value_template" => tmpl("fan_timer_duration"),
                "command_topic" => format!("{set}fan_timer_duration"),
                "options" => vec!["15", "30", "45", "60", "120", "240", "480", "720"],
                "unit_of_measurement" => "min",
                "entity_category" => "config",
                "icon" => "mdi:fan-clock",
            });
            sw(&mut add, "fan_schedule", "Fan schedule", "mdi:fan-auto");
            add("select", "fan_schedule_minutes", "Fan schedule run time", fields!{
                "value_template" => tmpl("fan_schedule_minutes"),
                "command_topic" => format!("{set}fan_schedule_minutes"),
                "options" => FAN_SCHEDULE_MINUTES.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                "unit_of_measurement" => "min/h",
                "entity_category" => "config",
                "icon" => "mdi:fan-clock",
            });
            let hours: Vec<String> = (0..24).map(|h| format!("{h:02}:00")).collect();
            for (key, name) in [("fan_schedule_start", "Fan schedule start"), ("fan_schedule_end", "Fan schedule end")] {
                add("select", key, name, fields!{
                    "value_template" => tmpl(key),
                    "command_topic" => format!("{set}{key}"),
                    "options" => hours.clone(),
                    "entity_category" => "config",
                    "icon" => "mdi:clock-outline",
                });
            }
        }
        // The heating schedule: how many setpoints the week has, with the days
        // as attributes; set/heating_times writes it.
        let times = format!("{}/heating_times", self.base);
        add("sensor", "heating_times", "Heating times", fields!{
            "state_topic" => times.clone(),
            "value_template" => "{{ value_json.days.values() | map('length') | sum }}",
            "json_attributes_topic" => times,
            "json_attributes_template" => "{{ value_json.days | tojson }}",
            "icon" => "mdi:radiator",
        });
        add("select", "temperature_scale", "Temperature scale", fields!{
            "value_template" => tmpl("temperature_scale"),
            "command_topic" => format!("{set}temperature_scale"),
            "options" => vec!["C", "F"],
            "entity_category" => "config",
        });
        // The hot water schedule: how many on periods the week has, with the
        // days as attributes; set/hot_water_times writes them.
        if self.hot_water_schedule().is_some() {
            let times = format!("{}/hot_water_times", self.base);
            add("sensor", "hot_water_times", "Hot water times", fields!{
                "state_topic" => times.clone(),
                "value_template" => "{{ value_json.days.values() | map('length') | sum }}",
                "json_attributes_topic" => times,
                "json_attributes_template" => "{{ value_json.days | tojson }}",
                "icon" => "mdi:water-boiler-auto",
            });
        }
        // This build and the latest release of -update-repo (update.rs).
        if let Some(updates) = self.updates.get() {
            let mut update = fields!{
                "state_topic" => format!("{}/update", self.base),
                "entity_category" => "config",
            };
            // With -update-key Home Assistant offers Install.
            if updates.key.is_some() {
                update.insert("command_topic".into(), format!("{set}update").into());
                update.insert("payload_install".into(), "install".into());
            }
            // Fledgeling: the thermostat's own software, beside the Fledge
            // integration's update in Home Assistant.
            add(UPDATE_ENTITIES[0].0, UPDATE_ENTITIES[0].1, "Fledgeling", update);
            add(UPDATE_ENTITIES[1].0, UPDATE_ENTITIES[1].1, "Check for Fledgeling update", fields!{
                "command_topic" => format!("{set}check_update"),
                "entity_category" => "config",
                "icon" => "mdi:update",
            });
            // Off for everyone but those trying release candidates.
            add(UPDATE_ENTITIES[2].0, UPDATE_ENTITIES[2].1, "Fledgeling pre-releases", fields!{
                "state_topic" => format!("{}/update/pre_releases", self.base),
                "command_topic" => format!("{set}update_pre_releases"),
                "entity_category" => "config",
                "icon" => "mdi:flask-outline",
            });
        }
        add("button", "clear_schedule", "Clear Nest schedule", fields!{
            "command_topic" => format!("{set}clear_schedule"),
            "entity_category" => "config",
            "icon" => "mdi:calendar-remove",
        });
        // On, Home Assistant decides when to heat; the Fledge integration's
        // Call for heat switch asks (demand.rs).
        add("switch", "heat_control", "Heating control by Home Assistant", fields!{
            "value_template" => on_off("heat_control"),
            "command_topic" => format!("{set}heat_control"),
            "entity_category" => "config",
            "icon" => "mdi:home-thermometer",
        });
        add("sensor", "heat_control_phase", "Heating control", fields!{
            "value_template" => tmpl("heat_control_phase"),
            "device_class" => "enum",
            "options" => vec!["nest", "on_its_own", "heating", "idle"],
            "json_attributes_topic" => format!("{}/state", self.base),
            "json_attributes_template" => "{{ {'rooms': value_json.heat_control_rooms, 'lease_until': value_json.heat_control_lease_until} | tojson }}",
            "icon" => "mdi:radiator",
        });
        self.announce_boiler(&id, &device, &mut add);
        // Off, the Nest is a panel on the wall: its heating off, and none of
        // what controls it announced (role.rs).
        add("switch", "act_as_thermostat", "Act as a thermostat", fields!{
            "value_template" => on_off("act_as_thermostat"),
            "command_topic" => format!("{set}act_as_thermostat"),
            "entity_category" => "config",
            "icon" => "mdi:thermostat",
        });
        let mut panel_only = Vec::new();
        if !self.role.acting() {
            configs.retain(|topic, _| {
                // <discovery>/<component>/<id>/<key>/config
                let key = topic.rsplit('/').nth(1).unwrap_or("");
                on_a_panel(key) || { panel_only.push(topic.clone()); false }
            });
        }

        // Publish what changed; remove what the equipment no longer offers.
        let first = self.announced.lock().unwrap().is_none();
        let old = self.announced.lock().unwrap().replace(configs.clone()).unwrap_or_default();
        let mut gone: Vec<String> = old.keys().filter(|t| !configs.contains_key(*t)).cloned().collect();
        if first {
            gone.extend(self.stale_update_topics(&id));
            gone.extend(self.stale_sensor_topics(&id));
            // Kept by the broker from when it was a thermostat, before a restart.
            gone.extend(panel_only);
        }
        for topic in &gone {
            self.publish(topic, true, b"");
        }
        let mut n = 0;
        for (topic, config) in &configs {
            if old.get(topic) != Some(config) {
                self.publish(topic, true, config.as_bytes());
                n += 1;
            }
        }
        if n > 0 {
            logf!("mqtt: announced {n} entities");
        }
    }
}

impl Bridge {
    /// The boiler, a device of its own reached through the thermostat, once
    /// it has reported over OpenTherm: a sensor for each thing it gives, with
    /// unfr0zen's keys. Its identifier doesn't start as a thermostat's does,
    /// which is how the Fledge integration finds those.
    fn announce_boiler(&self, id: &str, thermostat: &Fields, add: &mut dyn FnMut(&str, &str, &str, Fields)) {
        use crate::opentherm::Kind;
        let snapshot = self.opentherm.snapshot();
        if !snapshot.capable {
            return;
        }
        let boiler = Value::Object(fields!{
            "identifiers" => vec![format!("boiler_{id}")],
            "name" => format!("{} boiler", thermostat["name"].as_str().unwrap_or("Nest Thermostat")),
            "model" => "Boiler on the Heat Link (OpenTherm)",
            "via_device" => id,
        });
        let state = format!("{}/opentherm/state", self.base);
        for metric in crate::opentherm::METRICS.iter().filter(|m| snapshot.seen.contains(m.key)) {
            let binary = matches!(metric.kind, Kind::Flag | Kind::Boolean);
            let value = format!("value_json.{}", metric.key);
            let mut extra = fields!{
                "device" => boiler.clone(),
                "state_topic" => state.clone(),
                "value_template" => if binary {
                    format!("{{{{ 'None' if {value} is none else 'ON' if {value} else 'OFF' }}}}")
                } else {
                    format!("{{{{ {value} }}}}")
                },
            };
            if let Some(category) = metric.category {
                extra.insert("entity_category".into(), category.into());
            }
            if metric.capability() {
                extra.insert("enabled_by_default".into(), false.into());
            }
            if metric.live() {
                // A measurement goes stale; a counter or a limit stands.
                extra.insert("availability_topic".into(), Value::Null);
                extra.insert("availability".into(), serde_json::json!([
                    {"topic": format!("{}/availability", self.base)},
                    {"topic": format!("{}/opentherm/availability", self.base)},
                ]));
                extra.insert("availability_mode".into(), "all".into());
            }
            for (field, given) in [("unit_of_measurement", metric.unit), ("device_class", metric.class)] {
                if !given.is_empty() {
                    extra.insert(field.into(), given.into());
                }
            }
            if metric.kind == Kind::Counter {
                extra.insert("state_class".into(), "total_increasing".into());
            } else if metric.measurement() {
                extra.insert("state_class".into(), "measurement".into());
            }
            add(if binary { "binary_sensor" } else { "sensor" }, &format!("opentherm_{}", metric.key), metric.name, extra);
        }
        // The one thing of the boiler's to set, where nlclient can be asked
        // to (opentherm/live.rs): shown as nlclient confirms it.
        let Some((low, high)) = snapshot.supply_range else { return };
        add("number", "opentherm_live_supply_limit", "Maximum supply temperature", fields!{
            "device" => boiler.clone(),
            "state_topic" => state.clone(),
            "value_template" => "{{ value_json.live_supply_limit }}",
            "command_topic" => format!("{}/set/opentherm_live_supply_limit", self.base),
            "availability_topic" => Value::Null,
            "availability" => serde_json::json!([
                {"topic": format!("{}/availability", self.base)},
                {"topic": state.clone(), "value_template": "{{ 'offline' if value_json.live_supply_limit is none else 'online' }}"},
            ]),
            "availability_mode" => "all",
            "min" => low,
            "max" => high,
            "step" => 1,
            "mode" => "box",
            "unit_of_measurement" => "°C",
            "device_class" => "temperature",
            "entity_category" => "config",
        });
        add("sensor", "opentherm_supply_write_status", "Supply limit write status", fields!{
            "device" => boiler,
            "state_topic" => state,
            "value_template" => "{{ value_json.supply_write_status }}",
            "entity_category" => "diagnostic",
        });
    }
}

impl mqtt::Handler for Bridge {
    fn connected(&self) {
        Bridge::connected(self);
    }
    fn message(&self, topic: &str, payload: &[u8], retained: bool) {
        // The broker replays a retained command on every connection: an old
        // one must not move the boiler's limit again.
        if retained && topic.ends_with("/set/opentherm_live_supply_limit") {
            return logf!("mqtt: {topic}: retained, ignored: publish it unretained");
        }
        Bridge::message(self, topic, payload);
    }
}

/// The boost lengths the unit's screen offers, minutes.
pub const HOT_WATER_BOOST_MINUTES: [i64; 3] = [30, 60, 120];

/// The running boost as the choice that covers the time it has left, if one runs.
fn hot_water_boost(dev: &Fields) -> Option<i64> {
    let left = number(dev.get("hot_water_boost_time_to_end"))? - chrono::Utc::now().timestamp() as f64;
    (left > 0.0).then(|| HOT_WATER_BOOST_MINUTES.into_iter().find(|m| (*m * 60) as f64 >= left).unwrap_or(120))
}

/// Whether hot water follows its schedule: "off" is the unit's one other mode.
fn hot_water_schedule(dev: &Fields) -> bool {
    sprint(dev.get("hot_water_mode")) != "off"
}

/// The fan schedule's run times the Nest app offered, minutes per hour (60:
/// always on).
pub const FAN_SCHEDULE_MINUTES: [i64; 4] = [15, 30, 45, 60];

/// Whether the fan follows its schedule: the unit's fan_mode for it.
fn fan_schedule(dev: &Fields) -> bool {
    sprint(dev.get("fan_mode")) == "duty-cycle"
}

/// A fan schedule bound, seconds after midnight, as its select's options
/// write it ("07:00"). The same start and end run it all day.
pub fn fan_schedule_time(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round() as i64;
    format!("{:02}:{:02}", minutes / 60 % 24, minutes % 60)
}

/// Whether a switch is on: its device field, or what the hot water's or the
/// fan schedule's fields say.
pub fn switch_on(dev: &Fields, key: &str) -> bool {
    match key {
        "hot_water_boost" => hot_water_boost(dev).is_some(),
        "hot_water_schedule" => hot_water_schedule(dev),
        "fan_schedule" => fan_schedule(dev),
        _ => truthy(dev.get(key)),
    }
}

/// The HVAC stages, heat's then cool's: the state's key, the shared bucket's
/// relay field, a name, and the device bucket's flag for its wire. A first
/// stage has no flag: it shows beside any other of its kind that is wired.
/// Zigbee numbers its endpoints in this order.
pub const HEAT_STAGES: &[(&str, &str, &str, &str)] = &[
    ("heat_stage_1", "hvac_heater_state", "Heat stage 1", ""),
    ("heat_stage_2", "hvac_heat_x2_state", "Heat stage 2", "has_x2_heat"),
    ("heat_stage_3", "hvac_heat_x3_state", "Heat stage 3", "has_x3_heat"),
    ("aux_heat", "hvac_aux_heater_state", "Aux heat", "has_aux_heat"),
    ("alt_heat", "hvac_alt_heat_state", "Alt heat", "has_alt_heat"),
    ("alt_heat_stage_2", "hvac_alt_heat_x2_state", "Alt heat stage 2", "has_x2_alt_heat"),
    ("emergency_heat", "hvac_emer_heat_state", "Emergency heat", "has_emer_heat"),
];
pub const COOL_STAGES: &[(&str, &str, &str, &str)] = &[
    ("cool_stage_1", "hvac_ac_state", "Cool stage 1", ""),
    ("cool_stage_2", "hvac_cool_x2_state", "Cool stage 2", "has_x2_cool"),
    ("cool_stage_3", "hvac_cool_x3_state", "Cool stage 3", "has_x3_cool"),
];

/// The stages the unit's wiring has, as `HEAT_STAGES` and `COOL_STAGES` list
/// them: the state's key and the name.
pub fn wired_stages(dev: &Fields) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    for stages in [HEAT_STAGES, COOL_STAGES] {
        if stages.iter().any(|s| !s.3.is_empty() && truthy(dev.get(s.3))) {
            out.extend(stages.iter().filter(|s| s.3.is_empty() || truthy(dev.get(s.3))).map(|s| (s.0, s.2)));
        }
    }
    out
}

/// A temperature (°C) as the unit's screen shows it: to half degrees in
/// Celsius, to whole degrees in Fahrenheit (given back in °C, the unit Home
/// Assistant is told). The unit stores finer values, such as 19.87 or a
/// dialled 18.59038, so unrounded they read 19.9 where the unit shows 20.
/// The raw/ topics keep them exact.
pub fn shown(v: Option<&Value>, scale: &str) -> Value {
    let Some(c) = number(v) else {
        return v.cloned().unwrap_or(Value::Null);
    };
    if scale == "F" {
        return num(((c * 9.0 / 5.0 + 32.0).round() - 32.0) * 5.0 / 9.0);
    }
    num((c * 2.0).round() / 2.0)
}

/// An eco temperature as `shown`, within the range its number entity offers.
/// Home Assistant refuses a state outside that range, and the unit's limits
/// in Fahrenheit (40, 70 and 90 °F) fall just outside its Celsius bounds; the
/// bound itself still shows the same whole degree on the unit's screen.
fn shown_eco(v: Option<&Value>, scale: &str, (low, high): (f64, f64)) -> Value {
    let t = shown(v, scale);
    number(Some(&t)).map_or(t, |c| num(c.clamp(low, high)))
}

fn rfc3339(t: f64) -> Value {
    chrono::DateTime::from_timestamp(t as i64, 0).map_or(Value::Null, |t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string().into())
}

/// What the entities show, from the device and shared buckets.
pub fn state(dev: &Fields, sh: &Fields) -> Fields {
    let now = chrono::Utc::now().timestamp() as f64;
    let mut s = Fields::new();

    let mode = match sprint(sh.get("target_temperature_type")).as_str() {
        "heat" => "heat",
        "cool" => "cool",
        "range" => "heat_cool",
        _ => "off",
    };
    s.insert("mode".into(), mode.into());
    let scale = sprint(dev.get("temperature_scale"));
    s.insert("target".into(), shown(sh.get("target_temperature"), &scale));
    s.insert("target_low".into(), shown(sh.get("target_temperature_low"), &scale));
    s.insert("target_high".into(), shown(sh.get("target_temperature_high"), &scale));
    s.insert("current_temperature".into(), shown(sh.get("current_temperature"), &scale));

    let any = |stages: &[(&str, &str, &str, &str)]| stages.iter().any(|s| truthy(sh.get(s.1)));
    let action = if mode == "off" {
        "off"
    } else if any(HEAT_STAGES) {
        "heating"
    } else if any(COOL_STAGES) {
        "cooling"
    } else if truthy(sh.get("hvac_fan_state")) {
        "fan"
    } else {
        "idle"
    };
    s.insert("action".into(), action.into());
    for (stages, kind) in [(HEAT_STAGES, "heating"), (COOL_STAGES, "cooling")] {
        for &(key, field, _, _) in stages {
            s.insert(key.into(), (action == kind && truthy(sh.get(field))).into());
        }
    }
    s.insert("heating".into(), (action == "heating").into());
    s.insert("cooling".into(), (action == "cooling").into());
    s.insert("fan_running".into(), truthy(sh.get("hvac_fan_state")).into());

    match number(dev.get("fan_timer_timeout")) {
        Some(t) if t > now => {
            s.insert("fan_mode".into(), "on".into());
            s.insert("fan_timer_end".into(), rfc3339(t));
        }
        _ => {
            s.insert("fan_mode".into(), "auto".into());
            s.insert("fan_timer_end".into(), Value::Null);
        }
    }
    if let Some(d) = number(dev.get("fan_timer_duration")) {
        s.insert("fan_timer_duration".into(), ((d / 60.0) as i64).to_string().into());
    }
    s.insert("fan_schedule".into(), fan_schedule(dev).into());
    if let Some(d) = number(dev.get("fan_duty_cycle")) {
        s.insert("fan_schedule_minutes".into(), ((d / 60.0).round() as i64).to_string().into());
    }
    for (key, field) in [("fan_schedule_start", "fan_duty_start_time"), ("fan_schedule_end", "fan_duty_end_time")] {
        if let Some(t) = number(dev.get(field)) {
            s.insert(key.into(), fan_schedule_time(t).into());
        }
    }
    s.insert("hot_water_boost".into(), hot_water_boost(dev).map_or("off".to_string(), |m| m.to_string()).into());
    s.insert("hot_water_schedule".into(), hot_water_schedule(dev).into());
    // Whether it has hot water, and when the boost ends: the integration's
    // Call for hot water switch is there only with both (hotwater.rs).
    let hot_water = truthy(dev.get("has_hot_water_control"));
    s.insert("has_hot_water_control".into(), hot_water.into());
    if hot_water {
        s.insert("hot_water_boost_end".into(), number(dev.get("hot_water_boost_time_to_end"))
            .filter(|end| *end > now).map_or(Value::Null, rfc3339));
    }

    let eco_mode = sprint(dev.get("eco").and_then(|e| e.get("mode")));
    let preset = if eco_mode == "manual-eco" || eco_mode == "auto-eco" { "eco" } else { "none" };
    s.insert("eco_mode".into(), eco_mode.into());
    s.insert("preset".into(), preset.into());

    for k in ["current_humidity", "backplate_temperature", "battery_level", "rssi", "local_ip",
              "current_version", "filter_runtime_sec", "target_humidity", "temperature_scale"] {
        s.insert(k.into(), dev.get(k).cloned().unwrap_or(Value::Null));
    }
    s.insert("away_temperature_low".into(), shown_eco(dev.get("away_temperature_low"), &scale, ECO_LOW));
    s.insert("away_temperature_high".into(), shown_eco(dev.get("away_temperature_high"), &scale, ECO_HIGH));
    for k in ["leaf", "hot_water_active", "preconditioning_active", "sunlight_correction_active",
              "filter_replacement_needed", "hvac_safety_shutoff_active", "humidifier_state",
              "dehumidifier_state", "learning_mode", "auto_away_enable", "sunlight_correction_enabled",
              "preconditioning_enabled", "away_temperature_low_enabled", "away_temperature_high_enabled",
              "target_humidity_enabled", "filter_reminder_enabled", "hot_water_boiling_state", "heatpump_ready"] {
        s.insert(k.into(), truthy(dev.get(k)).into());
    }
    match number(dev.get("time_to_target")) {
        Some(t) if t > now => s.insert("time_to_target".into(), rfc3339(t)),
        _ => s.insert("time_to_target".into(), Value::Null),
    };
    if let Some(v) = number(dev.get("filter_runtime_sec")) {
        s.insert("filter_runtime_h".into(), num((v / 360.0).round() / 10.0));
    }
    s
}

/// The home screen cards' commands, to Home Assistant's nest_ui blueprint.
impl crate::nest_app::Report for Bridge {
    /// nlclient's restarts (nest_app.rs), on <base>/nest_app.
    fn nest_app(&self, running: bool, restarts_day: usize, trouble: bool) {
        let payload = serde_json::json!({"running": running, "restarts_day": restarts_day, "trouble": trouble}).to_string();
        self.publish(&format!("{}/nest_app", self.base), true, payload.as_bytes());
    }
}

impl crate::health::Report for Bridge {
    fn memory(&self, reading: &crate::health::Reading, faults: u64, level: crate::health::Level, paused: bool) {
        self.publish_memory(reading, faults, level, paused);
    }
}

impl crate::ui::Sender for Bridge {
    fn ui_frames(&self, slowest_ms: u32, typical_ms: f32) {
        let payload = serde_json::json!({"slowest": slowest_ms, "typical": (typical_ms * 10.0).round() / 10.0}).to_string();
        self.publish(&format!("{}/ui/frames", self.base), true, payload.as_bytes());
    }

    fn screen(&self, report: &str) {
        *self.screen.lock().unwrap() = Some(report.into());
        self.publish(&format!("{}/ui/screen", self.base), true, report.as_bytes());
    }

    fn focus(&self, state: &str) {
        *self.focus.lock().unwrap() = Some(state.into());
        self.publish_focus(state);
    }

    fn focus_event(&self, event: &str) {
        let payload = serde_json::json!({"event": event}).to_string();
        self.publish(&format!("{}/focus/event", self.base), false, payload.as_bytes());
    }

    fn send(&self, command: &crate::ui::Command) {
        let payload = command.payload().to_string();
        // An alarm's code is never logged.
        logf!("ui: {}", command.logged());
        self.publish(&format!("{}/ui/command", self.base), false, payload.as_bytes());
    }

    fn clicks(&self) -> bool {
        let device = self.store.get(&format!("device.{}", self.serial));
        device.and_then(|d| d.value.get("click_sound")?.as_str().map(|s| s != "off")).unwrap_or(true)
    }

    fn nest(&self) -> Option<Fields> {
        let buckets = self.buckets();
        let (dev, sh) = (buckets.get("device")?, buckets.get("shared")?);
        let mut s = state(dev, sh);
        s.insert("can_heat".into(), truthy(sh.get("can_heat")).into());
        s.insert("can_cool".into(), truthy(sh.get("can_cool")).into());
        s.insert("has_hot_water_control".into(), truthy(dev.get("has_hot_water_control")).into());
        s.insert("has_fan".into(), truthy(dev.get("has_fan")).into());
        s.insert("version".into(), crate::update::VERSION.into());
        s.insert("acting".into(), self.role.acting().into());
        let newer = self.updates().and_then(|u| u.latest.lock().unwrap().clone())
            .filter(|r| crate::update::newer(&r.tag, crate::update::VERSION));
        s.insert("update".into(), newer.map_or(Value::Null, |r| r.tag.into()));
        // When the schedule next changes the target, by the unit's clock.
        let next = buckets.get("schedule").and_then(|schedule| {
            use chrono::{Datelike, Timelike};
            let now = chrono::Local::now();
            let target = number(sh.get("target_temperature"));
            crate::schedule::next_change(schedule, target, now.weekday().num_days_from_monday() as usize,
                                         now.num_seconds_from_midnight() as f64)
        });
        s.insert("next_change".into(), next.map_or(Value::Null, Value::from));
        // When the hot water next changes, by the unit's clock.
        if let Some(hw) = self.hot_water_schedule() {
            use chrono::{Datelike, Timelike};
            let now = chrono::Local::now();
            let (_, next) = crate::hotwater::now_and_next(&hw.value, now.weekday().num_days_from_monday() as usize,
                                                          now.num_seconds_from_midnight() as i64);
            s.insert("hot_water_next".into(), next.map_or(Value::Null, Value::from));
        }
        // Home Assistant's heating control, for the thermostat's card.
        s.extend(self.heat_control.shown());
        Some(s)
    }

    fn nest_command(&self, name: &str, arg: &str) {
        self.command(&format!("{}/set/{name}", self.base), arg.as_bytes());
    }

    fn nudge_nlclient(&self) {
        let now = chrono::Utc::now().timestamp_millis();
        self.store.merge(&format!("device.{}", self.serial), &fields!{"fledge_keeper" => now}, 0, 0, false);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::json::canonical;
    use crate::store::tests::temp_store;
    use serde_json::json;

    pub fn test_bridge() -> Arc<Bridge> {
        let b = Bridge::new("nestlocal", "homeassistant", "S", temp_store(), Arc::new(Outdoor::default()), None, false);
        b.role.move_to(crate::role::tests::temp_file());
        b.heat_control.move_to(crate::demand::tests::temp_file());
        b.offset.move_to(crate::offset::tests::temp_file());
        b
    }

    fn obj(v: Value) -> Fields {
        match canonical(v) {
            Value::Object(m) => m,
            _ => unreachable!(),
        }
    }

    #[test]
    fn state_from_buckets() {
        let future = chrono::Utc::now().timestamp() + 600;
        let dev = obj(json!({"fan_timer_timeout": future, "fan_timer_duration": 900.0, "eco": {"mode": "manual-eco"}}));
        let sh = obj(json!({"target_temperature_type": "range", "hvac_heater_state": true}));
        let s = state(&dev, &sh);
        for (k, want) in [("mode", json!("heat_cool")), ("action", json!("heating")), ("heating", json!(true)),
                          ("fan_mode", json!("on")), ("fan_timer_duration", json!("15")), ("preset", json!("eco"))] {
            assert_eq!(s[k], want, "{k}");
        }
        let off = state(&Fields::new(), &obj(json!({"target_temperature_type": "off", "hvac_heater_state": true})));
        assert_eq!(off["action"], json!("off"));
    }

    #[test]
    fn a_boiler_is_a_device_of_its_own_once_it_reports() {
        use crate::eventlog::Reader;
        let b = test_bridge();
        let (dev, sh) = (Fields::new(), Fields::new());
        let configs = |b: &Bridge| {
            b.announce(&dev, &sh);
            b.announced.lock().unwrap().clone().unwrap()
        };
        assert!(!configs(&b).keys().any(|t| t.contains("/opentherm_")), "no boiler: nothing of one");
        let now = chrono::Utc::now();
        let logged = now.format("%Y-%m-%dT%H:%M:%S");
        for line in [
            r#"%RemoteModulatingBoilerInfo {"fields":[{"name":"OpenThermCapable","type":"boolean"},{"name":"ModulationCapable","type":"integer"}]}"#.to_string(),
            "RemoteModulatingBoilerInfo true 1".to_string(),
            r#"%RemoteModulatingBoilerDiag {"fields":[{"name":"Timestamp","type":"integer"},{"name":"SourceOn","type":["integer","null"]},{"name":"CentralHeatingWaterPressure","type":["decimal","null"]},{"name":"BoilerSupplyWaterOutTemp","type":["decimal","null"]}]}"#.to_string(),
            format!("RemoteModulatingBoilerDiag {} 1 null 55.5", now.timestamp()),
            r#"%RemoteModulatingBoilerCounters {"fields":[{"name":"BurnerOperationHours","type":"integer"}]}"#.to_string(),
            "RemoteModulatingBoilerCounters 512".to_string(),
        ] {
            b.opentherm.line(&format!("{logged} {line}\n"));
        }
        b.opentherm.tick(now.timestamp());
        let snapshot = b.opentherm.snapshot();
        assert!(snapshot.online && snapshot.capable);
        assert_eq!(snapshot.values["flow_temperature"], json!(55.5));
        let configs = configs(&b);
        let config = |topic: &str| serde_json::from_str::<Value>(&configs[&format!("homeassistant/{topic}/config")]).unwrap();
        assert!(!configs.keys().any(|t| t.contains("opentherm_pressure")), "never given: no entity");
        let flame = config("binary_sensor/nestlocal_s/opentherm_flame");
        assert_eq!(flame["unique_id"], "nestlocal_s_opentherm_flame", "as unfr0zen has it");
        assert_eq!(flame["device"]["via_device"], "nestlocal_s");
        assert!(!flame["device"]["identifiers"][0].as_str().unwrap().starts_with("nestlocal_"), "not taken for a thermostat");
        assert_eq!(flame["state_topic"], "nestlocal/S/opentherm/state");
        assert_eq!(flame["availability_mode"], "all");
        assert!(flame.get("availability_topic").is_none());
        assert_eq!(config("binary_sensor/nestlocal_s/opentherm_modulation_capable")["enabled_by_default"], false);
        let hours = config("sensor/nestlocal_s/opentherm_burner_hours");
        assert_eq!((&hours["state_class"], &hours["availability_topic"]),
                   (&json!("total_increasing"), &json!("nestlocal/S/availability")), "a counter stands while stale");
        assert!(configs.iter().filter(|(t, _)| t.contains("/opentherm_")).all(|(_, c)| !c.contains("command_topic")), "nlclient can't be asked: readings only");

        let later = now + chrono::Duration::seconds(5);
        b.opentherm.line(&format!("{} RemoteModulatingBoilerInfo false 0\n", later.format("%Y-%m-%dT%H:%M:%S")));
        b.opentherm.tick(later.timestamp());
        assert!(!b.opentherm.snapshot().online, "the Heat Link away: its measurements aren't current");
        b.announce(&dev, &sh);
        assert_eq!(b.announced.lock().unwrap().clone().unwrap(), configs, "its entities stay");
    }

    #[test]
    fn the_boilers_supply_limit_is_a_number_once_nlclient_can_set_it() {
        use crate::eventlog::Reader;
        let b = test_bridge();
        let now = chrono::Utc::now();
        for line in [r#"%RemoteModulatingBoilerInfo {"fields":[{"name":"OpenThermCapable","type":"boolean"}]}"#,
                     "RemoteModulatingBoilerInfo true"] {
            b.opentherm.line(&format!("{} {line}\n", now.format("%Y-%m-%dT%H:%M:%S")));
        }
        b.opentherm.tick(now.timestamp());
        b.opentherm.show_limit(Some(65), (40, 80));
        let config = |b: &Bridge| {
            b.announce(&Fields::new(), &Fields::new());
            let configs = b.announced.lock().unwrap().clone().unwrap();
            serde_json::from_str::<Value>(&configs["homeassistant/number/nestlocal_s/opentherm_live_supply_limit/config"]).unwrap()
        };
        let number = config(&b);
        assert_eq!(number["unique_id"], "nestlocal_s_opentherm_live_supply_limit", "as unfr0zen has it");
        assert_eq!((&number["min"], &number["max"], &number["step"]), (&json!(40), &json!(80), &json!(1)));
        assert_eq!(number["command_topic"], "nestlocal/S/set/opentherm_live_supply_limit");
        assert_eq!(number["state_topic"], "nestlocal/S/opentherm/state");
        assert_eq!(number["device"]["identifiers"], json!(["boiler_nestlocal_s"]));
        b.opentherm.show_limit(None, (40, 80));
        assert_eq!(config(&b), number, "the worker away: the entity stays, unavailable by its state");
        for arg in ["60.5", "hot", "60"] {
            assert!(b.opentherm.set_supply_limit(arg).is_err(), "{arg}: no worker here, and never a fraction");
        }
    }

    #[test]
    fn stages_show_what_runs_and_what_is_wired() {
        let s = state(&Fields::new(), &obj(json!({"target_temperature_type": "heat", "hvac_heat_x2_state": true,
                                                   "hvac_alt_heat_x2_state": true})));
        assert_eq!(s["action"], json!("heating"));
        for (k, want) in [("heat_stage_1", false), ("heat_stage_2", true), ("alt_heat_stage_2", true), ("aux_heat", false),
                          ("cool_stage_1", false)] {
            assert_eq!(s[k], json!(want), "{k}");
        }
        let alt = state(&Fields::new(), &obj(json!({"target_temperature_type": "heat", "hvac_alt_heat_x2_state": true})));
        assert_eq!(alt["action"], json!("heating"), "a second alt heat stage alone heats");
        let off = state(&Fields::new(), &obj(json!({"target_temperature_type": "off", "hvac_heat_x2_state": true})));
        assert_eq!(off["heat_stage_2"], json!(false), "nothing runs while off");

        assert!(wired_stages(&Fields::new()).is_empty(), "a single stage has none of its own");
        let heat_pump = obj(json!({"has_heat_pump": true, "has_aux_heat": true, "has_x2_cool": false}));
        assert_eq!(wired_stages(&heat_pump), [("heat_stage_1", "Heat stage 1"), ("aux_heat", "Aux heat")]);
        let two_cool = obj(json!({"has_x2_cool": true}));
        assert_eq!(wired_stages(&two_cool), [("cool_stage_1", "Cool stage 1"), ("cool_stage_2", "Cool stage 2")]);
    }

    #[test]
    fn shown_temperatures() {
        for (input, scale, want) in [
            (19.87, "C", 20.0), (19.74, "C", 19.5), (19.76, "C", 20.0), (18.59038, "C", 18.5),
            (22.70377, "C", 22.5), (19.98209, "C", 20.0), (20.0, "C", 20.0),
            (20.0, "F", 20.0),                         // 68 °F
            (19.5, "F", (67.0 - 32.0) * 5.0 / 9.0),     // 67.1 °F shows 67
            (24.44444, "F", (76.0 - 32.0) * 5.0 / 9.0), // an away high set as 76 °F
        ] {
            assert_eq!(shown(Some(&json!(input)), scale), num(want), "shown({input}, {scale})");
        }
        assert_eq!(shown(None, "C"), Value::Null);
        let s = state(&obj(json!({"temperature_scale": "C", "away_temperature_low": 19.98209})),
                      &obj(json!({"current_temperature": 19.87, "target_temperature": 18.59038})));
        for (k, want) in [("current_temperature", 20.0), ("target", 18.5), ("away_temperature_low", 20.0)] {
            assert_eq!(s[k], num(want), "state {k}");
        }
    }

    #[test]
    fn eco_state_stays_within_its_number_entities() {
        let degrees = |f: f64| (f - 32.0) * 5.0 / 9.0;
        for (key, fahrenheit, want) in [
            ("away_temperature_low", 40.0, ECO_LOW.0),
            ("away_temperature_low", 41.0, 5.0),
            ("away_temperature_low", 70.0, ECO_LOW.1),
            ("away_temperature_high", 76.0, degrees(76.0)),
            ("away_temperature_high", 90.0, ECO_HIGH.1),
        ] {
            let s = state(&obj(json!({"temperature_scale": "F", key: degrees(fahrenheit)})), &obj(json!({})));
            assert_eq!(s[key], num(want), "{key} at {fahrenheit} °F");
        }
        let s = state(&obj(json!({"temperature_scale": "F"})), &obj(json!({})));
        assert_eq!(s["away_temperature_low"], Value::Null);
    }

    #[test]
    fn time_answers() {
        let b = test_bridge();
        let mut answered = b.time_ok_rx.lock().unwrap().take().unwrap();
        let now = || format!("{:.3}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64());
        b.time_answer(&now()).unwrap();
        assert!(answered.try_recv().is_err(), "took an answer nobody asked for");
        *b.time_asked.lock().unwrap() = Some(SystemTime::now() - Duration::from_secs(10));
        b.time_answer(&now()).unwrap();
        assert!(answered.try_recv().is_err(), "took a late answer");
        *b.time_asked.lock().unwrap() = Some(SystemTime::now());
        b.time_answer(&now()).unwrap();
        assert!(answered.try_recv().is_ok(), "did not take a prompt answer");
        assert!(b.time_answer("unavailable").is_err(), "took a payload that is not a time");
    }

    #[test]
    fn discovery_follows_the_equipment() {
        let b = test_bridge();
        let dev = obj(json!({"has_fan": true, "temperature_scale": "F", "model_version": "Display-3.4"}));
        let sh = obj(json!({"can_heat": true, "can_cool": false}));
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let climate: Value = serde_json::from_str(&configs["homeassistant/climate/nestlocal_s/thermostat/config"]).unwrap();
        assert_eq!(climate["modes"], json!(["off", "heat"]));
        assert_eq!(climate["precision"], json!(1));
        assert_eq!(climate["temp_step"], json!(1));
        assert_eq!(climate["name"], Value::Null);
        assert!(climate.get("state_topic").is_none() && climate.get("temperature_low_command_topic").is_none());
        assert!(configs.contains_key("homeassistant/binary_sensor/nestlocal_s/heating/config"));
        assert!(!configs.contains_key("homeassistant/binary_sensor/nestlocal_s/cooling/config"));
        assert!(configs.contains_key("homeassistant/select/nestlocal_s/fan_timer_duration/config"));
        let eco: Value = serde_json::from_str(&configs["homeassistant/number/nestlocal_s/away_temperature_low/config"]).unwrap();
        assert_eq!((&eco["unit_of_measurement"], &eco["device_class"]), (&json!("°C"), &json!("temperature")),
                   "Home Assistant shows it in its own unit");
    }

    #[test]
    fn the_update_entity_is_offered_only_with_an_update_repo() {
        let (dev, sh) = (obj(json!({})), obj(json!({"can_heat": true})));
        let b = test_bridge();
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        assert!(!configs.keys().any(|t| t.contains("update")));

        let b = test_bridge();
        assert!(b.updates.set(crate::update::Updates::new("sysmoon14/fledge", None)).is_ok());
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let update: Value = serde_json::from_str(&configs["homeassistant/update/nestlocal_s/nestlocal/config"]).unwrap();
        assert_eq!(update["state_topic"], json!("nestlocal/S/update"));
        // Without -update-key nothing installs: no command topic, no Install.
        assert!(update.get("command_topic").is_none());
        let check: Value = serde_json::from_str(&configs["homeassistant/button/nestlocal_s/check_update/config"]).unwrap();
        assert_eq!(check["command_topic"], json!("nestlocal/S/set/check_update"));

        let b = test_bridge();
        assert!(b.updates.set(crate::update::Updates::new("sysmoon14/fledge", Some([7; 32]))).is_ok());
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let update: Value = serde_json::from_str(&configs["homeassistant/update/nestlocal_s/nestlocal/config"]).unwrap();
        assert_eq!(update["command_topic"], json!("nestlocal/S/set/update"));
        assert_eq!(update["payload_install"], json!("install"));
        let pre: Value = serde_json::from_str(&configs["homeassistant/switch/nestlocal_s/update_pre_releases/config"]).unwrap();
        assert_eq!((&pre["command_topic"], &pre["state_topic"]), (&json!("nestlocal/S/set/update_pre_releases"), &json!("nestlocal/S/update/pre_releases")));
    }

    #[test]
    fn without_an_update_repo_the_retained_update_entity_is_cleared() {
        let b = test_bridge();
        assert_eq!(b.stale_update_topics("nestlocal_s"), vec![
            "homeassistant/update/nestlocal_s/nestlocal/config".to_string(),
            "homeassistant/button/nestlocal_s/check_update/config".to_string(),
            "homeassistant/switch/nestlocal_s/update_pre_releases/config".to_string(),
            "nestlocal/S/update".to_string(),
            "nestlocal/S/update/pre_releases".to_string(),
        ]);
        let b = test_bridge();
        assert!(b.updates.set(crate::update::Updates::new("sysmoon14/fledge", None)).is_ok());
        assert!(b.stale_update_topics("nestlocal_s").is_empty());
    }

    #[test]
    fn without_the_external_temperature_option_its_retained_entities_are_cleared() {
        let b = test_bridge();
        assert_eq!(b.stale_sensor_topics("nestlocal_s"), vec![
            "homeassistant/sensor/nestlocal_s/external_temperature/config".to_string(),
            "homeassistant/sensor/nestlocal_s/temperature_source/config".to_string(),
            "homeassistant/number/nestlocal_s/temperature_offset/config".to_string(),
        ]);
        // And they are what announce adds with the option.
        let (dev, sh) = everything();
        let dir = std::env::temp_dir().join(format!("nestlocal-stale-sensor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sensor = crate::sensor::Sensor::open(&dir.join("identity.json"), "S", &dir.join("settings"),
                                                 std::time::Duration::from_secs(60));
        {
            let _ = b.sensor.set(sensor.expect("a sensor from a new identity"));
            b.announce(&dev, &sh);
            let configs = b.announced.lock().unwrap().clone().unwrap();
            for topic in ["homeassistant/sensor/nestlocal_s/external_temperature/config",
                          "homeassistant/sensor/nestlocal_s/temperature_source/config",
                          "homeassistant/number/nestlocal_s/temperature_offset/config"] {
                assert!(configs.contains_key(topic), "{topic}");
            }
            assert!(b.stale_sensor_topics("nestlocal_s").is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bridge with the stand-in sensor, whose start is past.
    fn with_sensor(name: &str) -> (Arc<Bridge>, Arc<crate::sensor::Sensor>) {
        let dir = std::env::temp_dir().join(format!("nestlocal-bridge-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sensor = crate::sensor::Sensor::open(&dir.join("identity.json"), "S", &dir.join("settings"),
                                                 std::time::Duration::from_secs(1800)).unwrap();
        let b = test_bridge();
        b.attach_sensor(sensor.clone());
        b.offset.waited();
        (b, sensor)
    }

    #[test]
    fn a_temperature_offset_regulates_from_the_backplate_s_own_reading() {
        let (b, sensor) = with_sensor("offset");
        let selected = || crate::sensor::selected(&b.store, "S", &sensor.bucket);
        // What the Nest shows is the stand-in's while that is selected, and
        // its buckets have the backplate to the half degree.
        let read = |backplate: f64, shown: f64| {
            b.store.merge("shared.S", &fields!{"current_temperature" => shown}, 0, 0, true);
            let (o, _) = b.store.merge("device.S", &fields!{"backplate_temperature" => (backplate * 2.0).round() / 2.0}, 0, 0, true);
            b.changed(&o);
            b.backplate(backplate, crate::sensor::boot_time());
        };
        read(21.0, 21.0);
        assert_eq!((sensor.reading(), selected()), (None, false), "no offset: as if it weren't there");
        b.command("temperature_offset", b"-1.5");
        assert_eq!((sensor.reading(), selected()), (Some(19.5), true), "at once");
        read(21.21, 19.5);
        assert_eq!(sensor.reading(), Some(19.7), "added once, not to what it made of it");
        for bad in ["nan", "6", "warm"] {
            b.command("temperature_offset", bad.as_bytes());
            assert_eq!((b.offset.get(), sensor.reading()), (-1.5, Some(19.7)), "{bad}");
        }
        // The backplate chosen on the Nest's own menu stays.
        crate::sensor::deselect(&b.store, "S", &sensor.bucket);
        read(21.3, 21.3);
        assert_eq!((sensor.reading(), selected()), (Some(19.8), false));
        b.command("temperature_offset", b"0");
        assert_eq!((sensor.reading(), selected()), (None, false), "back to the backplate");
        read(21.4, 21.4);
        assert_eq!((sensor.reading(), selected()), (None, false));
        b.command("temperature_offset", b"1");
        assert_eq!((sensor.reading(), selected()), (Some(22.4), true));
    }

    #[test]
    fn a_room_thermometer_s_reading_is_not_the_offset_s_to_change() {
        let (b, sensor) = with_sensor("offset-room");
        let read = |backplate: f64| b.backplate(backplate, crate::sensor::boot_time());
        read(21.0);
        b.command("temperature_offset", b"2");
        assert_eq!(sensor.reading(), Some(23.0));
        b.command("external_temperature", b"18.4");
        read(21.5);
        b.command("temperature_offset", b"3");
        assert_eq!(sensor.reading(), Some(18.4));
        b.command("temperature_offset", b"0");
        assert_eq!(sensor.reading(), Some(18.4));
        assert!(crate::sensor::selected(&b.store, "S", &sensor.bucket));
    }

    #[test]
    fn a_temperature_offset_is_a_difference_in_the_unit_the_nest_shows() {
        let (b, _) = with_sensor("offset-unit");
        for (scale, unit, most, step) in [("C", "°C", 5.0, 0.1), ("F", "°F", 9.0, 0.2)] {
            *b.announced.lock().unwrap() = None;
            b.announce(&fields!{"temperature_scale" => scale}, &Fields::new());
            let configs = b.announced.lock().unwrap().clone().unwrap();
            let c: Value = serde_json::from_str(&configs["homeassistant/number/nestlocal_s/temperature_offset/config"]).unwrap();
            assert_eq!(c["device_class"], Value::Null, "Home Assistant would take it for a temperature");
            assert_eq!(c["unit_of_measurement"], json!(unit));
            assert_eq!([&c["min"], &c["max"], &c["step"]].map(|v| v.as_f64().unwrap()), [-most, most, step]);
            assert_eq!(c.get("command_template").is_some(), scale == "F");
        }
    }

    #[test]
    fn a_wwn_boiler_unit_heats_without_can_heat() {
        let b = Bridge::new("nestlocal", "homeassistant", "S", temp_store(), Arc::new(Outdoor::default()), None, true);
        b.store.merge("shared.S", &obj(json!({"can_heat": false, "can_cool": false})), 0, 0, true);
        let shared = &b.buckets()["shared"];
        assert_eq!((shared["can_heat"].clone(), shared["can_cool"].clone()), (json!(true), json!(false)));
        assert_eq!(b.store.get("shared.S").unwrap().value["can_heat"], json!(false), "the store keeps what the unit said");
        let plain = Bridge::new("nestlocal", "homeassistant", "S", temp_store(), Arc::new(Outdoor::default()), None, false);
        plain.store.merge("shared.S", &obj(json!({"can_heat": false})), 0, 0, true);
        assert_eq!(plain.buckets()["shared"]["can_heat"], json!(false));
        assert_eq!(test_bridge().buckets().len(), 0);
    }

    #[test]
    fn hot_water_controls_come_with_the_equipment_and_read_its_fields() {
        let announced = |dev: Fields| {
            let b = test_bridge();
            b.announce(&dev, &Fields::new());
            let configs = b.announced.lock().unwrap().clone().unwrap();
            [("select", "hot_water_boost"), ("switch", "hot_water_schedule")]
                .map(|(component, key)| configs.keys().any(|t| t.contains(component) && t.contains(key)))
        };
        assert_eq!(announced(Fields::new()), [false, false]);
        assert_eq!(announced(obj(json!({"has_hot_water_control": true}))), [true, true]);

        let now = chrono::Utc::now().timestamp();
        let read = |dev: Value| {
            let s = state(&obj(dev), &Fields::new());
            (s["hot_water_boost"].as_str().unwrap().to_string(), s["hot_water_schedule"].as_bool().unwrap())
        };
        assert_eq!(read(json!({})), ("off".to_string(), true), "a unit that has said nothing follows its schedule");
        assert_eq!(read(json!({"hot_water_mode": "off", "hot_water_boost_time_to_end": 0})), ("off".to_string(), false));
        for (left, shown) in [(60, "30"), (1800, "30"), (1801, "60"), (3700, "120"), (90000, "120")] {
            assert_eq!(read(json!({"hot_water_boost_time_to_end": now + left})).0, shown, "{left} s left");
        }
        assert_eq!(read(json!({"hot_water_boost_time_to_end": now - 5})).0, "off", "a boost that ended");
        assert!(switch_on(&obj(json!({"hot_water_boost_time_to_end": now + 60})), "hot_water_boost"));
        assert!(!switch_on(&obj(json!({"hot_water_mode": "off"})), "hot_water_schedule"));
        assert!(switch_on(&obj(json!({"learning_mode": true})), "learning_mode"));

        // Call for hot water's switch: there only with hot water, and the boost's end.
        let none = state(&Fields::new(), &Fields::new());
        assert_eq!(none["has_hot_water_control"], json!(false));
        assert!(!none.contains_key("hot_water_boost_end"), "no hot water: no switch");
        let idle = state(&obj(json!({"has_hot_water_control": true})), &Fields::new());
        assert_eq!((&idle["has_hot_water_control"], &idle["hot_water_boost_end"]), (&json!(true), &Value::Null));
        let boosting = state(&obj(json!({"has_hot_water_control": true, "hot_water_boost_time_to_end": now + 600})), &Fields::new());
        assert!(boosting["hot_water_boost_end"].as_str().is_some_and(|t| t.ends_with('Z')));
    }

    #[test]
    fn the_motion_sensors_come_with_a_log_to_follow() {
        let b = test_bridge();
        let announced = |b: &Bridge| {
            b.announce(&Fields::new(), &Fields::new());
            let configs = b.announced.lock().unwrap().clone().unwrap();
            ["motion", "near"].map(|k| configs.iter().find(|(t, _)| t.contains("binary_sensor") && t.ends_with(&format!("/{k}/config")))
                .map(|(_, c)| serde_json::from_str::<Value>(c).unwrap()))
        };
        assert_eq!(announced(&b), [None, None]);
        b.has_sensors();
        let [motion, near] = announced(&b).map(Option::unwrap);
        assert_eq!((&motion["device_class"], &motion["off_delay"], &motion["state_topic"]),
                   (&json!("motion"), &json!(30), &json!("nestlocal/S/motion")));
        assert_eq!((&near["device_class"], &near["off_delay"]), (&json!("presence"), &json!(10)));
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let light = configs.iter().find(|(t, _)| t.ends_with("/light_level/config")).map(|(_, c)| serde_json::from_str::<Value>(c).unwrap()).unwrap();
        assert_eq!((&light["state_topic"], &light["value_template"]), (&json!("nestlocal/S/light"), &json!("{{ value_json.visible }}")));
        let find = |suffix: &str| configs.iter().find(|(t, _)| t.ends_with(suffix)).map(|(_, c)| serde_json::from_str::<Value>(c).unwrap()).unwrap();
        let power = find("binary_sensor/nestlocal_s/external_power/config");
        assert_eq!((&power["state_topic"], &power["device_class"]), (&json!("nestlocal/S/power"), &json!("power")));
        let input = find("/backplate_input_voltage/config");
        assert_eq!((&input["unit_of_measurement"], &input["value_template"]), (&json!("V"), &json!("{{ value_json.input }}")));
    }

    #[test]
    fn a_low_battery_shows_from_the_log_or_the_bucket() {
        for from_log in [true, false] {
            let b = test_bridge();
            b.store.merge("shared.S", &fields!{"target_temperature_type" => "heat"}, 0, 0, true);
            let mut serial = 0;
            let mut read = |volts: f64| {
                serial += 1;
                let (o, _) = b.store.merge("device.S", &fields!{"battery_level" => if from_log { 3.9 } else { volts }, "rssi" => serial}, 0, 0, true);
                if from_log {
                    b.battery(volts);
                }
                b.changed(&o);
                let buckets = b.buckets();
                b.shown(&buckets["device"], &buckets["shared"])["battery_low"].clone()
            };
            assert_eq!([3.71, 3.72, 3.73, 3.8, 3.9].map(&mut read), [json!(null), json!(null), json!(true), json!(true), json!(true)], "log {from_log}");
            assert_eq!([3.91, 3.92].map(&mut read), [json!(true), json!(false)], "log {from_log}");
        }
    }

    #[test]
    fn what_repeats_only_as_it_changes_goes_out_again_on_a_new_connection() {
        use crate::ui::Sender;
        let b = test_bridge();
        let (client, mut conn) = mqtt::tests::unwritten();
        let _ = b.mqtt.set(client);
        let mut sent = |topic: &str| -> Vec<Value> {
            mqtt::tests::published(&mut conn).into_iter().filter(|(t, _)| t == topic)
                .map(|(_, payload)| serde_json::from_str(&payload).unwrap()).collect()
        };
        b.power(10.97, 4.647);
        b.power(11.01, 4.64);
        assert_eq!(sent("nestlocal/S/power"), [json!({"external": true, "input": 11.0})], "the same but for a flicker");
        b.power(0.33, 0.001);
        assert_eq!(sent("nestlocal/S/power"), [json!({"external": false, "input": 0.3})]);
        b.light(12, 19);
        b.light(13, 19);
        assert_eq!(sent("nestlocal/S/light"), [json!({"visible": 12, "infrared": 19})]);
        b.focus(r#"{"state": "focus"}"#);
        assert_eq!(sent("nestlocal/S/focus"), [json!({"state": "focus"})]);

        for (topic, want) in [("nestlocal/S/power", json!({"external": false, "input": 0.3})),
                              ("nestlocal/S/light", json!({"visible": 13, "infrared": 19})),
                              ("nestlocal/S/focus", json!({"state": "focus"}))] {
            mqtt::Handler::connected(&*b);
            assert_eq!(sent(topic), [want], "{topic}");
        }
    }

    #[test]
    fn fan_schedule_reads_the_units_duty_cycle_fields() {
        let s = state(&obj(json!({"fan_mode": "duty-cycle", "fan_duty_cycle": 1800, "fan_duty_start_time": 0,
                                  "fan_duty_end_time": 82800})), &Fields::new());
        assert_eq!((&s["fan_schedule"], &s["fan_schedule_minutes"], &s["fan_schedule_start"], &s["fan_schedule_end"]),
                   (&json!(true), &json!("30"), &json!("00:00"), &json!("23:00")));
        assert!(switch_on(&obj(json!({"fan_mode": "duty-cycle"})), "fan_schedule"));
        // A timer runs with fan_mode auto: no schedule.
        let s = state(&obj(json!({"fan_mode": "auto"})), &Fields::new());
        assert_eq!(s["fan_schedule"], json!(false));
        assert!(s.get("fan_schedule_minutes").is_none() && s.get("fan_schedule_start").is_none());
        assert_eq!(fan_schedule_time(5400.0), "01:30");
    }

    /// Equipment with everything discovery can announce.
    fn everything() -> (Fields, Fields) {
        (obj(json!({"has_fan": true, "has_air_filter": true, "has_hot_water_control": true, "has_humidifier": true,
                    "has_dehumidifier": true, "has_x2_heat": true, "has_x3_heat": true, "has_aux_heat": true,
                    "has_alt_heat": true, "has_x2_alt_heat": true, "has_emer_heat": true, "has_x2_cool": true,
                    "has_x3_cool": true, "fan_timer_duration": 900, "filter_runtime_sec": 7200,
                    "fan_mode": "duty-cycle", "fan_duty_cycle": 1800, "fan_duty_start_time": 0,
                    "fan_duty_end_time": 82800, "temperature_scale": "C"})),
         obj(json!({"can_heat": true, "can_cool": true, "target_temperature_type": "range"})))
    }

    #[test]
    fn every_entity_reads_the_state_and_commands_what_commands_take() {
        let b = test_bridge();
        let (dev, sh) = everything();
        b.store.merge("device.S", &dev, 0, 0, true);
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let mut s = b.shown(&dev, &sh);
        // What publish_state adds on a unit with a BLE chip.
        s.entry("external_temperature_option").or_insert(false.into());
        s.entry("act_as_thermostat").or_insert(true.into());
        s.entry("wwn_boiler_option").or_insert(false.into());
        let schedule_keys = match crate::schedule::simple(&Fields::new(), "C") {
            Value::Object(o) => o,
            _ => unreachable!(),
        };
        let mut ids = std::collections::BTreeSet::new();
        for (topic, config) in &configs {
            let c: Value = serde_json::from_str(config).unwrap();
            let id = c["unique_id"].as_str().unwrap();
            assert!(ids.insert(id.to_string()), "{topic}: unique_id {id} used twice");
            let component = topic.split('/').nth(1).unwrap();
            assert_eq!(c["default_entity_id"], json!(format!("{component}.{id}")), "{topic}");
            assert!(c.get("object_id").is_none(), "{topic}");
            let key = id.strip_prefix("nestlocal_s_").unwrap_or_else(|| panic!("{topic}: unique_id {id}"));
            assert!(topic.ends_with(&format!("/nestlocal_s/{key}/config")), "{topic}");
            assert_eq!(c["availability_topic"], json!("nestlocal/S/availability"), "{topic}");
            assert_eq!(c["qos"], json!(1), "{topic}: commands the broker queues while the unit is away");
            assert_eq!(c["device"]["identifiers"], json!(["nestlocal_s"]), "{topic}");
            // The heating times read their own topic, the rest the state's.
            let (want, keys) = if c["state_topic"] == json!("nestlocal/S/heating_times") {
                ("nestlocal/S/heating_times", schedule_keys.clone())
            } else if c["state_topic"] == json!("nestlocal/S/ui/frames") {
                let fields = match json!({"slowest": 30, "typical": 20.5}) {
                    Value::Object(o) => o,
                    _ => unreachable!(),
                };
                ("nestlocal/S/ui/frames", fields)
            } else if c["state_topic"] == json!("nestlocal/S/nest_app") {
                // nest_app.rs's, as Bridge::nest_app publishes it.
                let fields = match json!({"running": true, "restarts_day": 0, "trouble": false}) {
                    Value::Object(o) => o,
                    _ => unreachable!(),
                };
                ("nestlocal/S/nest_app", fields)
            } else if c["state_topic"] == json!("nestlocal/S/ui/screen") {
                // The UI's own, as Runtime::report has it.
                ("nestlocal/S/ui/screen", fields!{"lit_by" => "nest"})
            } else {
                ("nestlocal/S/state", s.clone())
            };
            for (k, v) in c.as_object().unwrap() {
                let Some(v) = v.as_str() else { continue };
                // Every key a template reads, its topic has.
                for (i, _) in v.match_indices("value_json.") {
                    let field: String = v[i + 11..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                    assert!(keys.contains_key(&field), "{topic}: {k} reads {field}, which its topic lacks");
                }
                if k.ends_with("_topic") && !k.ends_with("command_topic") && k != "availability_topic" {
                    assert_eq!(v, want, "{topic}: {k}");
                }
                // Every command topic names a command (for a payload the
                // entity would send).
                if k.ends_with("command_topic") {
                    let name = v.strip_prefix("nestlocal/S/set/").unwrap_or_else(|| panic!("{topic}: {k} {v}"));
                    // Not a bucket's: commands.rs takes it before fields.
                    if ["external_temperature_option", "act_as_thermostat", "wwn_boiler_option", "heat_control", "test_screen"].contains(&name) {
                        continue;
                    }
                    let arg = match name {
                        "mode" => "heat",
                        "preset" => "eco",
                        "fan_mode" => "auto",
                        "fan_timer_duration" | "fan_schedule_minutes" => "30",
                        "fan_schedule_start" | "fan_schedule_end" => "07:00",
                        "temperature_scale" => "F",
                        "target_humidity" => "40",
                        "clear_schedule" => "PRESS",
                        n if n.ends_with("_enabled") => "ON",
                        "away_temperature_high" => "28",
                        n if n.starts_with("target") || n.starts_with("away_temperature_") => "20",
                        _ => "ON",
                    };
                    assert!(b.fields(name, arg).is_ok(), "{topic}: {k} {name} {arg}: {:?}", b.fields(name, arg));
                }
            }
        }
        // Every select's options are ones its command takes, and the state
        // shows the unit's own value as one of them.
        for (topic, config) in configs.iter().filter(|(topic, _)| topic.starts_with("homeassistant/select/")) {
            let select: Value = serde_json::from_str(config).unwrap();
            let name = select["command_topic"].as_str().unwrap().strip_prefix("nestlocal/S/set/").unwrap();
            let options = select["options"].as_array().unwrap();
            for option in options {
                assert!(b.fields(name, option.as_str().unwrap()).is_ok(), "{topic}: {option}");
            }
            assert!(options.contains(&s[name]), "{topic}: state {}", s[name]);
        }
        assert_eq!(s["filter_runtime_h"], json!(2));
    }

    #[test]
    fn number_entities_offer_what_their_commands_take() {
        let b = test_bridge();
        let (dev, sh) = everything();
        b.announce(&dev, &sh);
        let configs = b.announced.lock().unwrap().clone().unwrap();
        let numbers: Vec<Value> = configs.iter().filter(|(topic, _)| topic.starts_with("homeassistant/number/"))
            .map(|(_, c)| serde_json::from_str(c).unwrap()).collect();
        assert_eq!(numbers.len(), 3);
        for c in numbers {
            let name = c["command_topic"].as_str().unwrap().strip_prefix("nestlocal/S/set/").unwrap();
            let (min, max) = (c["min"].as_f64().unwrap(), c["max"].as_f64().unwrap());
            for (v, ok) in [(min, true), (max, true), (min - 0.5, false), (max + 0.5, false)] {
                assert_eq!(b.fields(name, &v.to_string()).is_ok(), ok, "{name} {v}");
            }
        }
    }

    #[test]
    fn state_with_nothing_reported() {
        let s = state(&Fields::new(), &Fields::new());
        for (k, want) in [("mode", json!("off")), ("action", json!("off")), ("target", Value::Null), ("fan_mode", json!("auto")),
                          ("fan_timer_end", Value::Null), ("preset", json!("none")), ("eco_mode", json!("<nil>")),
                          ("time_to_target", Value::Null), ("leaf", json!(false))] {
            assert_eq!(s[k], want, "{k}");
        }
        assert!(s.get("fan_timer_duration").is_none() && s.get("filter_runtime_h").is_none());
        // A fan timer or time to temperature already past reads as none.
        let past = chrono::Utc::now().timestamp() - 1;
        let s = state(&obj(json!({"fan_timer_timeout": past, "time_to_target": past})), &obj(json!({"target_temperature_type": "cool",
            "hvac_fan_state": true, "current_temperature": "n/a"})));
        assert_eq!((&s["fan_mode"], &s["time_to_target"], &s["action"]), (&json!("auto"), &Value::Null, &json!("fan")));
        assert_eq!(s["current_temperature"], json!("n/a"), "a value that is no number passes as it is");
        let future = chrono::Utc::now().timestamp() + 3600;
        let s = state(&obj(json!({"time_to_target": future, "eco": {"mode": "auto-eco"}})), &obj(json!({"target_temperature_type": "cool",
            "hvac_ac_state": true, "hvac_fan_state": true})));
        assert_eq!((&s["action"], &s["cooling"], &s["preset"]), (&json!("cooling"), &json!(true), &json!("eco")));
        assert_eq!(s["time_to_target"], rfc3339(future as f64));
    }

    /// The next PUBLISH the loopback broker gets that matches: its topic,
    /// payload and retain flag.
    async fn published(broker: &mut tokio::net::TcpStream, buf: &mut bytes::BytesMut,
                       want: impl Fn(&str, &[u8]) -> bool) -> (String, Vec<u8>, bool) {
        let read = async {
            loop {
                let (header, body) = crate::mqtt::tests::read_packet(broker, buf).await;
                if header >> 4 != 3 {
                    continue;
                }
                let (topic, payload) = crate::mqtt::tests::publish_of(header, &body);
                if want(&topic, &payload) {
                    return (topic, payload, header & 1 == 1);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read).await.expect("no such publish")
    }

    #[tokio::test]
    async fn bridge_over_a_loopback_broker() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = test_bridge();
        let (dev, sh) = everything();
        b.store.merge("device.S", &dev, 0, 0, true);
        b.store.merge("shared.S", &sh, 0, 0, true);
        let broker = mqtt::Broker::parse(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
        b.run(&broker, "", "", None);
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buf = bytes::BytesMut::new();
        crate::mqtt::tests::read_packet(&mut conn, &mut buf).await; // CONNECT
        tokio::io::AsyncWriteExt::write_all(&mut conn, &[0x20, 2, 0, 0]).await.unwrap();

        // On connecting: availability (offline: no nlclient to vouch for the
        // unit), discovery and the state, all retained.
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/availability").await;
        assert_eq!((payload.as_slice(), retain), (&b"offline"[..], true));
        let cooling = "homeassistant/binary_sensor/nestlocal_s/cooling/config";
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == cooling).await;
        assert!(retain && !payload.is_empty());
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/state").await;
        assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["mode"], json!("heat_cool"));

        // A command changes the bucket; the bridge publishes the bucket and
        // the state again.
        let set = |topic: &str, payload: &[u8]| crate::mqtt::tests::publish_packet(topic, payload);
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("nestlocal/S/set/target_low", b" 18.7 \n")).await.unwrap();
        let (_, payload, _) = published(&mut conn, &mut buf, |t, _| t == "nestlocal/S/raw/shared").await;
        let raw: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!((&raw["target_temperature_low"], &raw["target_change_pending"]), (&json!(18.5), &json!(true)));

        // Equipment that can no longer cool: its entities are removed.
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("nestlocal/S/set/raw/shared", br#"{"can_cool": false}"#)).await.unwrap();
        let (_, payload, retain) = published(&mut conn, &mut buf, |t, _| t == cooling).await;
        assert!(payload.is_empty() && retain, "cooling entity not removed");
        // Home Assistant back: everything announced again, the unchanged too.
        tokio::io::AsyncWriteExt::write_all(&mut conn, &set("homeassistant/status", b"online")).await.unwrap();
        let (_, payload, _) = published(&mut conn, &mut buf,
            |t, _| t == "homeassistant/binary_sensor/nestlocal_s/leaf/config").await;
        assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap()["unique_id"], json!("nestlocal_s_leaf"));
    }

    #[test]
    fn not_a_thermostat_announces_only_what_it_senses() {
        let b = test_bridge();
        b.has_sensors();
        let (dev, sh) = everything();
        let keys = |b: &Bridge| -> Vec<String> {
            b.announced.lock().unwrap().clone().unwrap().keys().map(|t| t.rsplit('/').nth(1).unwrap().to_string()).collect()
        };
        b.announce(&dev, &sh);
        let all = keys(&b);
        assert!(all.contains(&"thermostat".to_string()) && all.contains(&"act_as_thermostat".to_string()));

        b.role.stop(&Fields::new()).unwrap();
        b.announce(&dev, &sh);
        let panel = keys(&b);
        for key in ["thermostat", "hvac_action", "time_to_target", "heating", "learning_mode", "away_temperature_low",
                    "auto_away_enable", "hot_water_schedule", "hot_water_boost", "heating_times", "clear_schedule",
                    "fan_timer_duration", "target_humidity"] {
            assert!(all.contains(&key.to_string()) && !panel.contains(&key.to_string()), "{key}");
        }
        for key in ["current_temperature", "current_humidity", "act_as_thermostat", "occupancy", "light_level",
                    "temperature_scale", "motion"] {
            assert!(panel.contains(&key.to_string()), "{key}");
        }
        assert!(panel.iter().all(|k| on_a_panel(k)));
    }

    #[test]
    fn only_a_heat_link_model_offers_the_works_with_nest_boiler_switch() {
        let has = |model: &str| {
            let b = test_bridge();
            let (mut dev, sh) = everything();
            dev.insert("model_version".into(), model.into());
            b.announce(&dev, &sh);
            let configs = b.announced.lock().unwrap().clone().unwrap();
            configs.contains_key("homeassistant/switch/nestlocal_s/wwn_boiler_option/config")
        };
        assert!(has("Display-2.12") && has("Display-3.4") && has("Display-5.1"));
        assert!(!has("Display-1.10"));
    }
}
