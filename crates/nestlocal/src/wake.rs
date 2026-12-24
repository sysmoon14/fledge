//! Waking the unit for the broker. The unit suspends whenever nothing holds
//! it awake (nlsleepd, "nlscpm" on D-Bus), and asleep it only wakes for what
//! the WiFi chip was told to watch: before each sleep nlsleepd asks a
//! "czsniffer" for the last packet the service sent on its connection (the
//! IPv4 and TCP headers, 40 bytes) and programs the chip to wake on that
//! connection's packets. nlclient's own sniffer watches its connection to the
//! service, which is nestlocal over loopback: nothing on the air, so nothing
//! is programmed, and the broker's messages wait until the unit wakes for
//! something else, by which time the broker may have dropped the connection.
//!
//! So nestlocal is the sniffer for its MQTT connection, as nlclient is for
//! its own:
//! - it serves GetLastPacket (/com/nestlabs/czsniffer,
//!   com.nestlabs.czsniffer.main) with the last packet the broker sent it,
//!   captured on the WiFi interface;
//! - it registers the connection's remote port with nlsleepd
//!   (RegisterSniffer on gen2, RegisterWakeKa on gen3; the broker's packets
//!   come from that port) whenever the connection changes and every two minutes,
//!   and says the connection is up (GetScpmStats: uint32 dumpStats, uint32
//!   svcConnected, uint16 port) every 10 seconds and before each sleep, since
//!   nlsleepd builds the wake pattern from the last report and nlclient, its
//!   service being nestlocal, reports none;
//! - it is a sleep entity (RegisterEntity): before each sleep nlsleepd calls
//!   RequestSleep, and nestlocal reports its connection then; after each wake
//!   it calls WakeUp and counts nestlocal as holding the unit awake until it
//!   calls ReleaseResource, which nestlocal does once the wake's work is
//!   done (released): between WAKE_FLOOR and WAKE_HOLD after it. Each wake
//!   also lets the bridge send to the broker if its keepalive is due, and
//!   the unit stays awake while the connection waits on the broker: a
//!   ping's answer, a dial (mqtt.rs).
//!
//! Most wakes are a message from the broker that asks nothing of nlclient
//! (a card's state, for a dark screen), done in milliseconds. A wake is
//! held for the whole WAKE_HOLD where nestlocal can't tell that it's done:
//! with something for nlclient to fetch or light (work), with Matter or
//! Zigbee on, whose exchanges nothing here follows, with a broker connection
//! /proc/net/tcp doesn't list (IPv6), and with the -full-wake-hold option.
//!
//! svcConnected stays 0: with it 1 the chip also keeps the connection alive
//! with TCP keepalives, and the gen 2, whose nlscpm works the same way, never
//! woke for the broker's messages with that on.
//!
//! Matter registers native IPv4 and IPv6 UDP destination-port wake patterns
//! through RegisterWakeKa; the gen 2's nlsleepd has no such call, and the
//! library preloaded into it sets them instead. Until they are set, and while
//! Matter is starting or commissioning, nestlocal declines sleep. A
//! controller's lookups of the unit wake it through that library too
//! (matter/wake_patterns.rs), and Matter's clock counts the time asleep
//! (matter/timer.rs).
//!
//! Zigbee wakes the unit itself: the radio keeps routing while the i.MX
//! sleeps and pulls nHOST_INT low for a message, which zbwake.ko makes a wake
//! source (radio_wakeup.rs). A falling edge is what wakes, so RequestSleep is
//! declined while the line is already low, until nestlocal has read what the
//! radio has. Where the module cannot load, messages wait for the next wake.
//!
//! A Thread RCP uses the same interrupt and programs host wake deadlines in
//! the radio. While thread0 exists, its daemon's idle record gates suspend.
//!
//! utils/push-over-ssh.sh touches HOLD_FILE before each command it runs on
//! the unit, and RequestSleep is declined while the file is younger than
//! HOLD_FOR: asleep, the unit drops the push's SSH connection. A push that
//! dies leaves the file to go stale, so the unit sleeps again on its own.
//!
//! `nestlocal -hold-awake 60s` is a sleep entity of its own (HOLD_PATH) that
//! declines sleep that long and exits: nestlocal.init runs the previous
//! build so while it tries an update, which may never start to hold it.
//!
//! <base>/set/stay_awake <seconds> (at most MAX_STAY_AWAKE, 0 to release)
//! declines sleep until then too. The broker's message is what wakes the
//! sleeping unit, so a push can wake it without anyone turning its ring.

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::logf;

const SCPM: &str = "com.nestlabs.scpm.sleepd";
const SNIFFER_PATH: &str = "/com/nestlabs/scpm/sniffer";
const SNIFFER: &str = "com.nestlabs.scpm.sniffer";
const WAKEKA_PATH: &str = "/com/nestlabs/scpm/wakeka";
const WAKEKA: &str = "com.nestlabs.scpm.wakeka";
const MANAGER_PATH: &str = "/com/nestlabs/scpm/sleepd";
const MANAGER: &str = "com.nestlabs.scpm.sleep_manager";
const CZSNIFFER_PATH: &str = "/com/nestlabs/czsniffer";
const ENTITY_PATH: &str = "/com/nestlabs/nestlocal";
/// The sleep entity of `nestlocal -hold-awake`.
const HOLD_PATH: &str = "/com/nestlabs/nestlocal_hold";
/// What nlclient registers its own sniffer with.
const SNIFFER_INTERVAL: i32 = 10;
/// IPv4 and TCP headers without options: what nlsleepd takes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const HEADER_LEN: usize = 40;
/// RequestSleep waits this long before reporting, so that a report nlclient
/// sends as it is asked comes first.
const REPORT_DELAY: Duration = Duration::from_millis(300);
/// WakeUp holds the unit awake at most this long: a message's round trips,
/// and time for nlclient to fetch a change.
const WAKE_HOLD: Duration = Duration::from_secs(3);
/// And at least this long, however little there was to do: the UI looks for
/// news every 250 ms with the screen dark, nlclient's log is read every 300.
const WAKE_FLOOR: Duration = Duration::from_secs(1);
/// With nothing from the broker for this long, it has said what it had to.
const BROKER_QUIET: Duration = Duration::from_millis(300);
/// How often a wake past WAKE_FLOOR is looked at again.
const RELEASE_POLL: Duration = Duration::from_millis(100);
/// WakeUp's hold with Thread, whose own daemon keeps the unit awake for its
/// radio (thread_sleep.rs).
const THREAD_HOLD: Duration = Duration::from_millis(100);
/// nlsleepd answers at once; one it drops must not hang the loop.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Touched by utils/push-over-ssh.sh while it works on the unit.
const HOLD_FILE: &str = "/var/run/unfr0zen/push-awake";
/// How long a touch of HOLD_FILE keeps the unit awake: longer than the
/// longest single command the push runs on the unit (60 s).
const HOLD_FOR: Duration = Duration::from_secs(120);
/// The longest set/stay_awake: a forgotten hold must not drain the unit.
pub const MAX_STAY_AWAKE: u64 = 900;
/// Until when set/stay_awake holds the unit awake, in seconds since 1970.
static STAY_AWAKE_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Holds the unit awake for `seconds` from now (set/stay_awake); 0 releases.
pub fn stay_awake(seconds: u64) -> Result<(), String> {
    if seconds > MAX_STAY_AWAKE {
        return Err(format!("at most {MAX_STAY_AWAKE} seconds"));
    }
    let until = if seconds == 0 { 0 } else { unix_now() + seconds };
    STAY_AWAKE_UNTIL.store(until, Ordering::SeqCst);
    Ok(())
}

/// A sleep entity that always declines sleep (-hold-awake).
struct Holder;

#[zbus::interface(name = "com.nestlabs.scpm.sleep_client")]
impl Holder {
    #[zbus(name = "RequestSleep")]
    async fn request_sleep(&self) -> (String, bool) {
        (HOLD_PATH.into(), false)
    }

    #[zbus(name = "WakeUp")]
    async fn wake_up(&self, _reason: i32) -> (String, bool) {
        (HOLD_PATH.into(), true)
    }
}

/// Holds the unit awake for `duration` as a sleep entity of its own, then
/// releases it.
pub async fn hold_awake(duration: Duration) -> Result<(), String> {
    let bus = zbus::Connection::system().await.map_err(|e| format!("system bus: {e}"))?;
    bus.object_server().at(HOLD_PATH, Holder).await.map_err(|e| e.to_string())?;
    call(&bus, MANAGER_PATH, MANAGER, "RegisterEntity", &(HOLD_PATH,)).await?;
    logf!("wake: holding the unit awake for {} s", duration.as_secs());
    tokio::time::sleep(duration).await;
    let _ = call(&bus, MANAGER_PATH, MANAGER, "ReleaseResource", &(HOLD_PATH,)).await;
    Ok(())
}

/// Holds the unit awake for at least `seconds` from now, without
/// shortening a longer hold.
pub fn keep_awake_for(seconds: u64) {
    STAY_AWAKE_UNTIL.fetch_max(unix_now() + seconds.min(MAX_STAY_AWAKE), Ordering::SeqCst);
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether a set/stay_awake ending at `until` still holds at `now`; one
/// further off than MAX_STAY_AWAKE (the clock was set back) does not.
fn staying_awake(until: u64, now: u64) -> bool {
    now < until && until - now <= MAX_STAY_AWAKE
}

/// How long before asking an nlsleepd that did not take a registration again.
const ENROLL_RETRY: Duration = Duration::from_secs(10);
/// The error of a call nlsleepd let time out.
const NO_ANSWER: &str = "no answer";

/// An established TCP connection, as /proc/net/tcp lists it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct TcpConn {
    local: u16,
    remote: u16,
    remote_ip: [u8; 4],
}

impl TcpConn {
    /// An IPv4 TCP packet without IP options, from the remote end to the
    /// local port.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn matches(&self, p: &[u8]) -> bool {
        p.len() >= HEADER_LEN && p[0] == 0x45 && p[9] == 6 && p[12..16] == self.remote_ip
            && u16::from_be_bytes([p[20], p[21]]) == self.remote && u16::from_be_bytes([p[22], p[23]]) == self.local
    }
}

/// /proc/net/tcp's "0F02000A:0BB8": the address as the kernel's native
/// (little-endian) word, the port big-endian.
fn hex_addr(s: &str) -> Option<([u8; 4], u16)> {
    let (ip, port) = s.split_once(':')?;
    if ip.len() != 8 || port.len() != 4 {
        return None;
    }
    let ip = u32::from_str_radix(ip, 16).ok()?.to_le_bytes();
    Some((ip, u16::from_str_radix(port, 16).ok()?))
}

/// The bytes sent to `port` and not acknowledged yet, over the established
/// connections to it in /proc/net/tcp's text (the first half of tx_queue:
/// rx_queue, in hex: what the kernel holds until it is acknowledged). None
/// with no such connection.
fn unacked(table: &str, port: u16) -> Option<u64> {
    table.lines().skip(1).filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || fields[3] != "01" || hex_addr(fields[2])?.1 != port {
            return None;
        }
        // A row that doesn't read as expected counts as unacknowledged.
        Some(fields[4].split_once(':').and_then(|(tx, _)| u64::from_str_radix(tx, 16).ok()).unwrap_or(u64::MAX))
    }).reduce(u64::saturating_add)
}

/// The first established connection to `port` in /proc/net/tcp's text.
fn broker_conn(table: &str, port: u16) -> Option<TcpConn> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 || fields[3] != "01" {
            return None;
        }
        let (_, local) = hex_addr(fields[1])?;
        let (remote_ip, remote) = hex_addr(fields[2])?;
        (remote == port).then_some(TcpConn { local, remote, remote_ip })
    })
}

#[derive(Default)]
struct State {
    /// The connection last registered.
    conn: Option<TcpConn>,
    /// The headers of the last packet the broker sent on it.
    last: Vec<u8>,
}

/// The sniffer for the MQTT connection to the broker on `broker_port`.
pub struct Wake {
    broker_port: u16,
    state: Mutex<State>,
}

impl Wake {
    fn new(broker_port: u16) -> Wake {
        Wake { broker_port, state: Mutex::new(State::default()) }
    }

    /// A packet seen on the WiFi interface (IPv4, no link header): kept if
    /// the broker sent it on the registered connection.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn sniffed(&self, packet: &[u8]) {
        let mut state = self.state.lock().unwrap();
        if state.conn.is_some_and(|c| c.matches(packet)) {
            state.last = packet[..HEADER_LEN].to_vec();
        }
    }

    /// The current connection to the broker, and whether it is new (a new
    /// one forgets the old one's last packet). None when there is none.
    fn update(&self, table: &str) -> Option<(TcpConn, bool)> {
        let found = broker_conn(table, self.broker_port);
        let mut state = self.state.lock().unwrap();
        let changed = found != state.conn;
        if changed {
            *state = State { conn: found, last: Vec::new() };
        }
        found.map(|c| (c, changed))
    }

    fn last_packet(&self) -> Vec<u8> {
        self.state.lock().unwrap().last.clone()
    }

    fn conn(&self) -> Option<TcpConn> {
        self.state.lock().unwrap().conn
    }
}

/// Starts waking the unit for the broker on `broker_port`, if any, watching
/// `iface`, registering UDP wake filters if `matter`, and keeping it awake while
/// the Zigbee radio has something to say if `zigbee`; `on_wake` runs on each
/// wake, before the hold, and `broker` says what its connection has left to
/// do. With `full_hold` each wake is held for WAKE_HOLD (-full-wake-hold).
pub fn start(broker_port: Option<u16>, matter: bool, zigbee: bool, iface: String, full_hold: bool,
             on_wake: impl Fn() + Send + Sync + 'static, broker: impl Fn() -> Broker + Send + Sync + 'static) {
    if broker_port.is_none() && !matter && !zigbee {
        return;
    }
    if full_hold {
        logf!("wake: each wake is held for {} s (-full-wake-hold)", WAKE_HOLD.as_secs());
    }
    let wake = broker_port.map(|port| Arc::new(Wake::new(port)));
    if let Some(wake) = &wake {
        capture::start(iface.clone(), wake.clone());
    }
    // Matter's and Zigbee's exchanges aren't followed here: theirs get it all.
    let port = broker_port.filter(|_| !full_hold && !matter && !zigbee);
    let _ = CONNECTION.set(Connection { early: port, broker: Box::new(broker) });
    tokio::spawn(run(wake, matter, zigbee, iface, Arc::new(on_wake)));
}

/// What the MQTT connection has left to do before the unit may sleep.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Broker {
    /// It waits on the broker: a ping's answer, a dial.
    pub waiting: bool,
    /// How long since anything came from the broker, in time awake; None
    /// when nothing has.
    pub quiet: Option<Duration>,
    /// Something is still to be written to its socket.
    pub queued: bool,
}

struct Connection {
    /// The broker's port, where a wake may be let go before WAKE_HOLD.
    early: Option<u16>,
    broker: Box<dyn Fn() -> Broker + Send + Sync>,
}
static CONNECTION: std::sync::OnceLock<Connection> = std::sync::OnceLock::new();

fn holding() -> bool {
    CONNECTION.get().is_some_and(|c| (c.broker)().waiting)
}

/// When nlclient was last given something to do, on the clock that stops
/// while the unit sleeps.
static WORK: Mutex<Option<Instant>> = Mutex::new(None);

/// nlclient has something to do now: a bucket change to fetch, its display
/// to light, a reading to hear. A wake is held for WAKE_HOLD for it.
pub fn work() {
    *WORK.lock().unwrap() = Some(Instant::now());
}

/// A wake's hold as it stands (released).
#[derive(Clone, Copy, Debug)]
struct Hold {
    /// Since the wake, or since the unit was last needed awake outright.
    since: Duration,
    /// The wake may be let go before WAKE_HOLD.
    early: bool,
    /// Thread is on.
    thread: bool,
    /// Since nlclient was last given something to do, if ever.
    work: Option<Duration>,
    /// set/stay_awake or a push over SSH holds the unit.
    pushed: bool,
    broker: Broker,
    /// Bytes the broker has yet to acknowledge; None if that can't be told.
    unacked: Option<u64>,
}

/// Whether a wake's work is done, and the unit may sleep again.
fn released(hold: &Hold) -> bool {
    if hold.since >= WAKE_HOLD {
        return true;
    }
    if hold.work.is_some_and(|ago| ago < WAKE_HOLD) {
        return false;
    }
    if hold.thread {
        return hold.since >= THREAD_HOLD;
    }
    hold.early && hold.since >= WAKE_FLOOR && !hold.pushed
        && !hold.broker.queued && hold.unacked == Some(0)
        && hold.broker.quiet.is_none_or(|quiet| quiet >= BROKER_QUIET)
}

/// Serves the sniffer and the sleep entity and keeps the registration up;
/// returns only if the system bus cannot be reached.
async fn run(wake: Option<Arc<Wake>>, matter: bool, zigbee: bool, iface: String, on_wake: Arc<dyn Fn() + Send + Sync>) {
    let bus = match zbus::Connection::system().await {
        Ok(bus) => bus,
        Err(e) => {
            logf!("wake: no system bus ({e}): the unit will not wake for the broker or stay awake for Matter");
            return;
        }
    };
    let ready = Arc::new(AtomicBool::new(!matter));
    let entity =
        SleepClient { wake: wake.clone(), bus: bus.clone(), on_wake, matter, ready: ready.clone(), zigbee, iface };
    let served = match &wake {
        Some(wake) => bus.object_server().at(CZSNIFFER_PATH, Sniffer(wake.clone())).await.map(|_| ()),
        None => Ok(()),
    };
    if let Err(e) = served.and(bus.object_server().at(ENTITY_PATH, entity).await.map(|_| ())) {
        logf!("wake: {e}");
        return;
    }
    // Again whenever nlsleepd (re)starts.
    if let Ok(dbus) = zbus::fdo::DBusProxy::new(&bus).await {
        if let Ok(mut changes) = dbus.receive_name_owner_changed_with_args(&[(0, SCPM)]).await {
            let bus = bus.clone();
            let ready = ready.clone();
            tokio::spawn(async move {
                use futures_lite::StreamExt;
                while let Some(change) = changes.next().await {
                    if change.args().is_ok_and(|a| a.new_owner().is_some()) {
                        enroll(&bus, matter, &ready).await;
                    }
                }
            });
        }
    }
    enroll(&bus, matter, &ready).await;
    let Some(wake) = wake else {
        // Matter or Zigbee only: nothing to sniff; the connection must stay,
        // or the entity goes with it.
        return std::future::pending().await;
    };
    let mut tick = 0u32;
    loop {
        let table = std::fs::read_to_string("/proc/net/tcp").unwrap_or_default();
        if let Some((conn, changed)) = wake.update(&table) {
            report(&bus, conn.remote).await;
            if changed || tick.is_multiple_of(12) {
                match register(&bus, conn.remote).await {
                    Ok(()) if changed => logf!("wake: registered the broker connection (local port {}, wake on port {}) \
                                                with nlsleepd", conn.local, conn.remote),
                    Ok(()) => {}
                    Err(e) => logf!("wake: registering port {}: {e}", conn.remote),
                }
            }
        }
        tick = tick.wrapping_add(1);
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Registers the sleep entity and Matter filters before allowing sleep, again
/// while nlsleepd does not answer: it answers nothing while it starts, and a
/// unit left unregistered stays awake.
async fn enroll(bus: &zbus::Connection, matter: bool, ready: &Arc<AtomicBool>) {
    // True once nlsleepd answered, whatever it said.
    while !try_enroll(bus, matter, ready).await {
        tokio::time::sleep(ENROLL_RETRY).await;
    }
}

async fn try_enroll(bus: &zbus::Connection, matter: bool, ready: &Arc<AtomicBool>) -> bool {
    ready.store(!matter, Ordering::SeqCst);
    match call(bus, MANAGER_PATH, MANAGER, "RegisterEntity", &(ENTITY_PATH,)).await {
        Ok(()) => logf!("wake: registered with nlsleepd as a sleep entity"),
        Err(e) => {
            logf!("wake: RegisterEntity: {e}");
            return e != NO_ANSWER;
        }
    }
    if matter {
        for (name, ipv4) in [("nestlocal_matter_v4", true), ("nestlocal_matter_v6", false)] {
            // No TCP keepalive, any source port, unicast UDP to the Matter socket.
            match call(bus, WAKEKA_PATH, WAKEKA, "RegisterWakeKa",
                       &(name, 0u32, ipv4, false, 0u16, rs_matter::MATTER_PORT, false)).await {
                Ok(()) => {}
                // The gen 2's nlsleepd has no such call: its library sets the
                // port's patterns, once nestlocal has listed them
                // (matter/wake_patterns.rs), which the network comes before.
                Err(e) if unsupported(&e) && crate::matter::wake_patterns::in_nlsleepd() => {
                    let (bus, ready) = (bus.clone(), ready.clone());
                    tokio::spawn(async move {
                        while !crate::matter::wake_patterns::matter_port_listed() {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                        ready.store(true, Ordering::SeqCst);
                        logf!("wake: Matter's UDP port {} wakes the unit through nlsleepd's library", rs_matter::MATTER_PORT);
                        release_when_idle(bus, matter, ready);
                    });
                    return true;
                }
                Err(e) => {
                    logf!("wake: {name}: {e}; keeping Matter awake");
                    return e != NO_ANSWER;
                }
            }
        }
        ready.store(true, Ordering::SeqCst);
        logf!("wake: Matter's IPv4/IPv6 UDP port {} wakes the unit", rs_matter::MATTER_PORT);
    }
    if matter {
        release_when_idle(bus.clone(), matter, ready.clone());
    } else {
        release(bus).await;
    }
    true
}

fn sleep_blocked(matter: bool, ready: bool, commissioning: bool) -> bool {
    matter && (!ready || commissioning)
}

/// A push over SSH is working on the unit: HOLD_FILE was touched recently,
/// or set/stay_awake holds it.
fn push_holds_awake() -> bool {
    staying_awake(STAY_AWAKE_UNTIL.load(Ordering::SeqCst), unix_now()) || std::fs::metadata(HOLD_FILE).and_then(|m| m.modified())
        .is_ok_and(|touched| held(touched, SystemTime::now()))
}

/// Whether a hold touched at `touched` still holds at `now`; a touch from the
/// future (the clock was set back) holds for no longer than HOLD_FOR from now.
fn held(touched: SystemTime, now: SystemTime) -> bool {
    match now.duration_since(touched) {
        Ok(age) => age < HOLD_FOR,
        Err(ahead) => ahead.duration() < HOLD_FOR,
    }
}

/// Lets the unit sleep again once a wake's work is done (released), and
/// nothing needs it awake outright.
fn release_when_idle(bus: zbus::Connection, matter: bool, ready: Arc<AtomicBool>) {
    let mut from = Instant::now();
    tokio::spawn(async move {
        let on_thread = || std::path::Path::new("/sys/class/net/thread0").exists();
        let mut pause = if on_thread() { THREAD_HOLD } else { WAKE_FLOOR };
        loop {
            tokio::time::sleep(pause).await;
            pause = RELEASE_POLL;
            if !ready.load(Ordering::SeqCst) { return; }
            if sleep_blocked(matter, true, crate::matter::sleep_blocked()) || holding() {
                from = Instant::now();
                continue;
            }
            let connection = CONNECTION.get();
            let early = connection.and_then(|c| c.early);
            let hold = Hold {
                since: from.elapsed(),
                early: early.is_some(),
                thread: on_thread(),
                work: WORK.lock().unwrap().map(|at| at.elapsed()),
                pushed: push_holds_awake(),
                broker: connection.map(|c| (c.broker)()).unwrap_or_default(),
                unacked: early.and_then(|port| unacked(&std::fs::read_to_string("/proc/net/tcp").unwrap_or_default(), port)),
            };
            if released(&hold) {
                release(&bus).await;
                return;
            }
        }
    });
}

async fn release(bus: &zbus::Connection) {
    if let Err(e) = call(bus, MANAGER_PATH, MANAGER, "ReleaseResource", &(ENTITY_PATH,)).await {
        logf!("wake: ReleaseResource: {e}");
    }
}

/// Tells nlsleepd the connection to the broker is up.
async fn report(bus: &zbus::Connection, port: u16) {
    let mut result = call(bus, SNIFFER_PATH, SNIFFER, "GetScpmStats", &(0u32, 0u32, port)).await;
    if result.as_ref().is_err_and(|e| unsupported(e)) {
        result = call(bus, WAKEKA_PATH, WAKEKA, "GetScpmStats", &(0u32, 0u32, port)).await;
    }
    if let Err(e) = result {
        logf!("wake: GetScpmStats for port {port}: {e}");
    }
}

fn unsupported(error: &str) -> bool {
    error.starts_with("org.freedesktop.DBus.Error.UnknownObject:")
        || error.starts_with("org.freedesktop.DBus.Error.UnknownMethod:")
}

async fn register(bus: &zbus::Connection, port: u16) -> Result<(), String> {
    let result = call(bus, SNIFFER_PATH, SNIFFER, "RegisterSniffer", &(SNIFFER_INTERVAL, port)).await;
    if !result.as_ref().is_err_and(|e| unsupported(e)) {
        return result;
    }
    // A zero keepalive interval registers the packet wake pattern without
    // claiming the chip's single TCP keepalive slot.
    call(bus, WAKEKA_PATH, WAKEKA, "RegisterWakeKa", &("nestlocal_mqtt", 0u32, true, true, port, 0u16, false)).await
}

async fn call<B>(bus: &zbus::Connection, path: &str, interface: &str, method: &str, body: &B) -> Result<(), String>
where B: serde::Serialize + zbus::zvariant::DynamicType {
    let reply = bus.call_method(Some(SCPM), path, Some(interface), method, body);
    match tokio::time::timeout(CALL_TIMEOUT, reply).await {
        Ok(Ok(reply)) if method == "RegisterWakeKa" => {
            match reply.body().deserialize::<bool>() {
                Ok(true) => Ok(()),
                Ok(false) => Err("nlsleepd rejected the wake configuration".into()),
                Err(e) => Err(e.to_string()),
            }
        }
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(NO_ANSWER.into()),
    }
}

struct Sniffer(Arc<Wake>);

#[zbus::interface(name = "com.nestlabs.czsniffer.main")]
impl Sniffer {
    /// nlsleepd's call before the unit sleeps: the IPv4 and TCP headers of
    /// the last packet the broker sent, or none yet.
    #[zbus(name = "GetLastPacket")]
    fn get_last_packet(&self) -> Vec<u8> {
        self.0.last_packet()
    }
}

struct SleepClient {
    wake: Option<Arc<Wake>>,
    bus: zbus::Connection,
    on_wake: Arc<dyn Fn() + Send + Sync>,
    /// Matter needs both wake filters and a closed commissioning window.
    matter: bool,
    ready: Arc<AtomicBool>,
    /// Zigbee is on: the unit stays awake while the radio has something to say.
    zigbee: bool,
    /// The WiFi interface.
    iface: String,
}

#[zbus::interface(name = "com.nestlabs.scpm.sleep_client")]
impl SleepClient {
    /// The unit is about to sleep: report the connection last and have the
    /// chip answer ARP, or decline while holding it awake, while a push holds
    /// it, or while the radio has something to say.
    #[zbus(name = "RequestSleep")]
    async fn request_sleep(&self) -> (String, bool) {
        if push_holds_awake() {
            return (ENTITY_PATH.into(), false);
        }
        if sleep_blocked(self.matter, self.ready.load(Ordering::SeqCst), crate::matter::sleep_blocked()) || holding() || (self.zigbee && crate::zigbee::wakeup::pending()) || crate::thread_sleep::blocked() {
            return (ENTITY_PATH.into(), false);
        }
        if self.wake.is_some() {
            tokio::time::sleep(REPORT_DELAY).await;
        }
        if let Some(conn) = self.wake.as_ref().and_then(|w| w.conn()) {
            report(&self.bus, conn.remote).await;
        }
        // What came while this waited: a command, a push, the radio.
        if push_holds_awake() || holding() || crate::thread_sleep::blocked() || (self.zigbee && crate::zigbee::wakeup::pending()) {
            return (ENTITY_PATH.into(), false);
        }
        let iface = self.iface.clone();
        let _ = tokio::task::spawn_blocking(move || crate::arp::check(&iface)).await;
        (ENTITY_PATH.into(), true)
    }

    /// The unit woke (reason or seconds asleep): hold it a moment, then let
    /// it sleep again.
    #[zbus(name = "WakeUp")]
    async fn wake_up(&self, _reason: i32) -> (String, bool) {
        let (bus, on_wake, matter, ready) = (self.bus.clone(), self.on_wake.clone(), self.matter, self.ready.clone());
        crate::matter::timer::resumed();
        tokio::spawn(async move {
            on_wake();
            release_when_idle(bus, matter, ready);
        });
        (ENTITY_PATH.into(), true)
    }
}

#[cfg(target_os = "linux")]
mod capture {
    use std::sync::Arc;
    use std::time::Duration;

    use super::Wake;
    use crate::logf;

    /// Hands every IPv4 packet seen on `iface` (sent or received, no link
    /// header, at most its first bytes) to the sniffer. The interface comes
    /// and goes with the WiFi: the loop opens it again when it can.
    pub fn start(iface: String, wake: Arc<Wake>) {
        std::thread::spawn(move || loop {
            if let Err(e) = capture(&iface, &wake) {
                logf!("wake: capture on {iface}: {e}");
            }
            std::thread::sleep(Duration::from_secs(10));
        });
    }

    fn capture(iface: &str, wake: &Wake) -> std::io::Result<()> {
        let name = std::ffi::CString::new(iface).map_err(std::io::Error::other)?;
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if index == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let proto = (libc::ETH_P_IP as u16).to_be();
        let fd = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM, proto as i32) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
            address.sll_family = libc::AF_PACKET as u16;
            address.sll_protocol = proto;
            address.sll_ifindex = index as i32;
            let size = std::mem::size_of::<libc::sockaddr_ll>() as u32;
            if unsafe { libc::bind(fd, &address as *const _ as *const libc::sockaddr, size) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The headers are all that is kept.
            let mut buf = [0u8; 128];
            loop {
                let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                wake.sniffed(&buf[..n as usize]);
            }
        })();
        unsafe { libc::close(fd) };
        result
    }
}

#[cfg(not(target_os = "linux"))]
mod capture {
    use std::sync::Arc;

    use super::Wake;

    /// Packet capture is Linux's: elsewhere nothing is captured.
    pub fn start(_iface: String, _wake: Arc<Wake>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matter_requires_wake_filters_and_a_closed_pairing_window_to_sleep() {
        assert!(sleep_blocked(true, false, false));
        assert!(sleep_blocked(true, false, true));
        assert!(sleep_blocked(true, true, true));
        assert!(!sleep_blocked(true, true, false));
        // A disabled Matter service must not block MQTT or Zigbee sleep.
        assert!(!sleep_blocked(false, false, true));
    }

    const MS: Duration = Duration::from_millis(1);

    /// A wake whose message came, was answered and acknowledged a while ago.
    const DONE: Hold = Hold {
        since: Duration::ZERO, early: true, thread: false, work: None, pushed: false,
        broker: Broker { waiting: false, quiet: Some(Duration::from_millis(900)), queued: false }, unacked: Some(0),
    };

    #[test]
    fn a_wake_is_let_go_once_its_work_is_done() {
        let quiet = |ms: u32| Broker { quiet: Some(MS * ms), ..Default::default() };
        // What the wake is like, and from when after it the unit may sleep.
        let cases: [(&str, u32, Hold); 13] = [
            ("answered, and quiet since", 1000, DONE),
            ("nothing heard: the unit's own timer", 1000, Hold { broker: Broker::default(), ..DONE }),
            ("the broker just said something", 3000, Hold { broker: quiet(299), ..DONE }),
            ("the broker quiet for long enough", 1000, Hold { broker: quiet(300), ..DONE }),
            ("something still to send", 3000, Hold { broker: Broker { queued: true, ..quiet(900) }, ..DONE }),
            ("sent and not acknowledged", 3000, Hold { unacked: Some(1), ..DONE }),
            ("no telling what is acknowledged", 3000, Hold { unacked: None, ..DONE }),
            ("a change for nlclient", 3000, Hold { work: Some(MS * 2999), ..DONE }),
            ("a change it has had time for", 1000, Hold { work: Some(MS * 3000), ..DONE }),
            ("a push over SSH", 3000, Hold { pushed: true, ..DONE }),
            ("Matter, Zigbee or -full-wake-hold", 3000, Hold { early: false, ..DONE }),
            ("Thread keeps its own hold", 100, Hold { thread: true, early: false, unacked: None, ..DONE }),
            ("a change for nlclient with Thread", 3000, Hold { thread: true, early: false, work: Some(MS), ..DONE }),
        ];
        for (what, from, hold) in cases {
            for since in [0, 99, 100, 999, 1000, 1500, 2999, 3000, 10_000] {
                let hold = Hold { since: MS * since, ..hold };
                assert_eq!(released(&hold), since >= from, "{what}: {since} ms after the wake");
            }
        }
    }

    #[test]
    fn stay_awake_holds_only_until_its_end_and_never_too_far_off() {
        assert!(staying_awake(1_000 + 600, 1_000));
        assert!(!staying_awake(1_000, 1_000));
        assert!(!staying_awake(0, 1_000));
        // An end further off than the longest hold: the clock went back.
        assert!(!staying_awake(1_000 + MAX_STAY_AWAKE + 1, 1_000));
        assert!(stay_awake(MAX_STAY_AWAKE + 1).is_err());
    }

    #[test]
    fn a_push_holds_the_unit_awake_only_while_its_touch_is_recent() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(held(now, now));
        assert!(held(now - Duration::from_secs(119), now));
        assert!(!held(now - HOLD_FOR, now));
        assert!(!held(now - Duration::from_secs(3600), now));
        // A touch dated ahead of the clock must not hold the unit for good.
        assert!(held(now + Duration::from_secs(30), now));
        assert!(!held(now + Duration::from_secs(3600), now));
    }

    #[test]
    fn only_missing_dbus_interfaces_trigger_the_compatibility_fallback() {
        assert!(unsupported("org.freedesktop.DBus.Error.UnknownObject: no such object"));
        assert!(unsupported("org.freedesktop.DBus.Error.UnknownMethod: no such method"));
        for error in ["org.freedesktop.DBus.Error.AccessDenied: denied",
                      "org.freedesktop.DBus.Error.InvalidArgs: wrong signature", "no answer"] {
            assert!(!unsupported(error));
        }
    }

    const TABLE: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:01BB 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 4318 1
   1: 2A00000A:C350 0F00000A:075B 06 00000000:00000000 00:00000000 00000000     0        0 0 1
   2: 2A00000A:D431 0F00000A:075B 01 00000000:00000000 00:00000000 00000000     0        0 5120 1
   3: 0100007F:01BB 0100007F:9A10 01 00000000:00000000 00:00000000 00000000     0        0 5200 1
";

    #[test]
    fn unacknowledged_bytes_are_the_brokers_connections_send_queues() {
        let row = |port: &str, state: &str, queues: &str| {
            format!("   2: 2A00000A:D431 0F00000A:{port} {state} {queues} 01:00000014 00000000     0        0 5120 2\n")
        };
        let table = |rows: &[String]| format!("  sl  local_address rem_address   st tx_queue rx_queue\n{}", rows.concat());
        assert_eq!(unacked(TABLE, 1883), Some(0));
        assert_eq!(unacked(TABLE, 8883), None, "no connection to it");
        assert_eq!(unacked("", 1883), None);
        assert_eq!(unacked(&table(&[row("075B", "01", "0000012C:00000005")]), 1883), Some(300), "not what is unread");
        assert_eq!(unacked(&table(&[row("075B", "01", "00000000:00000000"), row("075B", "01", "00000010:00000000")]), 1883), Some(16));
        assert_eq!(unacked(&table(&[row("075B", "04", "00000010:00000000"), row("01BB", "01", "00000010:00000000")]), 1883), None);
        assert_eq!(unacked(&table(&[row("075B", "01", "?")]), 1883), Some(u64::MAX), "not taken for none");
    }

    /// A packet from 10.0.0.15:1883 to port 54321, with TCP header and data.
    fn packet(from_port: u16, to_port: u16) -> Vec<u8> {
        let mut p = vec![0u8; 60];
        p[0] = 0x45;
        p[9] = 6;
        p[12..16].copy_from_slice(&[10, 0, 0, 15]);
        p[20..22].copy_from_slice(&from_port.to_be_bytes());
        p[22..24].copy_from_slice(&to_port.to_be_bytes());
        p[40..].fill(0xAA);
        p
    }

    #[test]
    fn proc_net_tcp_addresses_are_little_endian_words_and_big_endian_ports() {
        assert_eq!(hex_addr("0F00000A:075B"), Some(([10, 0, 0, 15], 1883)));
        assert_eq!(hex_addr("0100007F:01BB"), Some(([127, 0, 0, 1], 443)));
        for bad in ["0F00000A", "0F00000:075B", "0F00000A:75B", "XX00000A:075B", ""] {
            assert_eq!(hex_addr(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_broker_connection_is_the_established_one_to_its_port() {
        // Row 1 is in TIME_WAIT (06), row 2 established (01).
        assert_eq!(broker_conn(TABLE, 1883), Some(TcpConn { local: 0xD431, remote: 1883, remote_ip: [10, 0, 0, 15] }));
        assert_eq!(broker_conn(TABLE, 8883), None);
        assert_eq!(broker_conn("", 1883), None);
    }

    #[test]
    fn only_the_brokers_packets_on_the_connection_are_kept() {
        let wake = Wake::new(1883);
        // Nothing registered yet: nothing kept.
        wake.sniffed(&packet(1883, 0xD431));
        assert!(wake.last_packet().is_empty());
        assert_eq!(wake.update(TABLE).map(|(c, changed)| (c.local, changed)), Some((0xD431, true)));
        assert_eq!(wake.update(TABLE).map(|(_, changed)| changed), Some(false));
        for other in [packet(1883, 9999), packet(80, 0xD431), { let mut p = packet(1883, 0xD431); p[0] = 0x46; p },
                      { let mut p = packet(1883, 0xD431); p[9] = 17; p }, packet(1883, 0xD431)[..39].to_vec()] {
            wake.sniffed(&other);
        }
        assert!(wake.last_packet().is_empty());
        let mut p = packet(1883, 0xD431);
        wake.sniffed(&p);
        assert_eq!(wake.last_packet(), p[..HEADER_LEN]);
        p[30] = 7;
        wake.sniffed(&p);
        assert_eq!(wake.last_packet()[30], 7);
        // The connection gone: its last packet is forgotten.
        assert_eq!(wake.update(""), None);
        assert!(wake.last_packet().is_empty() && wake.conn().is_none());
    }
}
