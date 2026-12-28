//! What the ring and button do, as a state machine apart from the unit: it
//! takes turns, presses and time, and says what should happen (Effect).
//!
//! One rule throughout: zoomed out on the cards (the chooser), the ring
//! moves between devices; opened, it works the device: nothing is done to
//! a device from the cards themselves, a press only opens it. Waking shows the
//! chooser on the thermostat, or what Home Assistant chose (Wake). A press
//! opens the card; inside, a press acts, or opens a ring of actions whose
//! first is Back. A long press goes back a level. Going back is the hand's
//! alone: left untouched, the screen times out wherever it is, and the next
//! wake starts again from the top.

use std::time::{Duration, Instant};

use super::focus::{Focus, Happened, Order, Phase, Plan};
use super::model::{past, Ring, AlarmCard, AlarmResult, Alert, Card, Cards, ClimateCard, ClimateChoice, Code, Command, Far, FocusCard, Glance, Near, Nest, Sound, Wake};
use crate::motion::Sensor;
use crate::logf;
use crate::tr;

/// Ring counts per step, by what a step moves: a card, a list row, a value.
/// REL_DIAL reports the ADC's raw counts; a step is a deliberate movement.
pub const CARD_STEP: i32 = 500;
pub const ROW_STEP: i32 = 250;
/// A device's ring of actions: an icon a step, never two at once (a quick
/// hand's reading can hold several rows' worth), and what's left over after
/// a step doesn't count towards the next.
pub const MENU_STEP: i32 = 400;
/// And at most an icon this often: the menu takes a while to draw, and an
/// icon passed quicker than it shows is skipped as far as the eye goes.
pub const MENU_EVERY: Duration = Duration::from_millis(220);
/// The off thermostat asks for a mode only for a turn meant as one: this
/// much, and none of it from before a press (a hand coming off the ring).
pub const PROMPT_TURN: i32 = 250;
/// A percent of brightness or volume; a thermostat's step (half a degree).
pub const VALUE_STEP: i32 = 30;

/// What a turn does to a ring's value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// It moves there.
    To(i32),
    /// It's at a limit that gives way: the turn pushes on it.
    Push,
    /// Nothing: an end, or a limit that holds.
    Stop,
}

/// `value` on `ring` turned `steps`. Within its ends it stops at them; at a
/// limit that can be pushed past, the turn pushes. Past an end already: a
/// limit that gives way lets it move on out there and back, landing on the
/// limit as it returns; one that holds takes it to that end at the first
/// turn back, and turning on out does nothing.
pub fn stepped(value: i32, steps: i32, ring: &Ring) -> Step {
    let [low, high] = ring.ends;
    let side = steps.signum() as i8;
    let next = match ring.past(value) {
        0 => {
            let next = (value + steps).clamp(low, high);
            if next == value && ring.pushes(side) {
                return Step::Push;
            }
            next
        }
        over if ring.pushes(over) => {
            let next = (value + steps).clamp(ring.whole[0], ring.whole[1]);
            if over > 0 { next.max(high) } else { next.min(low) }
        }
        1 if steps < 0 => high,
        -1 if steps > 0 => low,
        _ => value,
    };
    if next == value { Step::Stop } else { Step::To(next) }
}

/// Clicks on at a limit that gives way before it does, and how long the
/// push lasts if the ring rests. A turn that runs into the limit stops
/// there: the push starts only with a fresh turn, the ring having rested
/// PUSH_REST, so a quick spin can't carry on through.
pub const PUSH_CLICKS: u8 = 5;
pub const PUSH_FADE: Duration = Duration::from_millis(1500);
pub const PUSH_REST: Duration = Duration::from_millis(400);
/// The arrows past a limit, lit as the push goes on.
pub const PUSH_ARROWS: u8 = 3;
pub const CLIMATE_STEP: i32 = 90;
/// The thermostat's target mark moves this often: twice a step, following
/// the hand between, as the Nest's ring does. It clicks once a step.
pub const CLIMATE_CLICK: i32 = CLIMATE_STEP / 2;

/// Whether `card` shows the device `id`: a light (or group member), a
/// player, a climate, a blind or a fan.
fn holds(card: &Card, id: &str) -> bool {
    match card {
        Card::Lights(c) => c.lights.iter().chain(c.members.iter()).any(|l| l.id == id),
        Card::Media(c) => c.id == id,
        Card::Climate(c) => c.id == id,
        Card::Cover(c) => c.id == id,
        Card::Fan(c) => c.id == id,
        _ => false,
    }
}

/// What of a device a command sets, to follow Home Assistant's reports of it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Aspect {
    /// A light's level: 0 off, else its brightness.
    Level,
    Kelvin,
    Hue,
    Volume,
    Target,
    Position,
    /// A fan's speed: 0 off, else its percentage.
    Percentage,
}

impl Aspect {
    /// The device a command sets, what of it, and to what (None: on, at
    /// whatever brightness).
    fn of(command: &Command) -> Option<(&str, Aspect, Option<f64>)> {
        Some(match command {
            Command::Brightness(id, v) => (id, Aspect::Level, Some(f64::from(*v))),
            Command::Off(id) => (id, Aspect::Level, Some(0.0)),
            Command::On(id) => (id, Aspect::Level, None),
            Command::Kelvin(id, v) => (id, Aspect::Kelvin, Some(f64::from(*v))),
            Command::Hue(id, v) => (id, Aspect::Hue, Some(f64::from(*v))),
            Command::Volume(id, v) => (id, Aspect::Volume, Some(f64::from(*v))),
            Command::Temperature(id, v) => (id, Aspect::Target, Some(*v)),
            Command::Position(id, v) => (id, Aspect::Position, Some(f64::from(*v))),
            Command::Percentage(id, v) => (id, Aspect::Percentage, Some(f64::from(*v))),
            _ => return None,
        })
    }

    /// How far a report may stray from a value and still be it (a percent
    /// rounded through 255 on the way).
    fn slack(self) -> f64 {
        match self {
            Aspect::Target => 0.05,
            Aspect::Kelvin => 50.0,
            _ => 1.0,
        }
    }

    /// What `cards` say of it.
    fn read(self, cards: &Cards, id: &str) -> Option<f64> {
        cards.cards.iter().find_map(|card| match (self, card) {
            (Aspect::Level | Aspect::Kelvin | Aspect::Hue, Card::Lights(c)) => {
                let l = c.lights.iter().chain(c.members.iter()).find(|l| l.id == id)?;
                match self {
                    Aspect::Level => if l.on { l.brightness.map(f64::from) } else { Some(0.0) },
                    Aspect::Kelvin => l.kelvin.map(f64::from),
                    _ => l.hue.map(f64::from),
                }
            }
            (Aspect::Volume, Card::Media(c)) if c.id == id => c.volume.map(f64::from),
            (Aspect::Target, Card::Climate(c)) if c.id == id => c.target,
            (Aspect::Position, Card::Cover(c)) if c.id == id => c.position.map(f64::from),
            (Aspect::Percentage, Card::Fan(c)) if c.id == id => Some(if c.on { f64::from(c.percentage.unwrap_or(0)) } else { 0.0 }),
            _ => None,
        })
    }
}

/// What the Nest has lately sent a device: what Home Assistant said of it
/// before, and each value since. A report on that way between is Home
/// Assistant catching up; one off it is a change made elsewhere.
#[derive(Debug, Clone)]
struct Trail {
    id: String,
    aspect: Aspect,
    before: Option<f64>,
    sent: Vec<f64>,
    /// Sent on, at whatever brightness.
    on: bool,
    /// Home Assistant has reported a value sent: what it said before no
    /// longer comes back by itself.
    caught: bool,
    at: Instant,
}

impl Trail {
    /// Whether Home Assistant saying `is` is its catching up.
    fn explains(&mut self, is: Option<f64>) -> bool {
        let Some(is) = is else { return true };
        let slack = self.aspect.slack();
        if self.sent.iter().any(|v| (v - is).abs() <= slack) || (self.on && is > 0.0) {
            self.caught = true;
            return true;
        }
        let way = self.sent.iter().copied().chain(self.before.filter(|_| !self.caught));
        let (low, high) = way.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| (lo.min(v), hi.max(v)));
        low - slack <= is && is <= high + slack
    }
}

/// `t` to the nearest `step` (a thermostat's half degree).
pub fn on_step(t: f64, step: f64) -> f64 {
    (t / step).round() * step
}
/// A pause this long ends a movement (for the log); this long, its counts
/// towards the next step.
const GESTURE: Duration = Duration::from_millis(400);
const TURN_KEPT: Duration = Duration::from_millis(1500);
/// Between cards, a turn that stops this long settles: on the next card if
/// it went past halfway, else back where it was.
/// How often a camera full screen asks for a picture, and how long it
/// stays with nothing pressed.
pub const CAMERA_EVERY: Duration = Duration::from_secs(3);
pub const CAMERA_IDLE: Duration = Duration::from_secs(60);
/// How long the glance shows with nothing touched.
pub const GLANCE_IDLE: Duration = Duration::from_secs(20);
/// How long a glance tried from the panel shows.
pub const TRY_SHOWN: Duration = Duration::from_secs(20);
/// The display lit this soon after an approach reading lit it for someone
/// close, not across the room.
pub const NEAR_LIT: Duration = Duration::from_secs(2);
/// How long a scene's card says it ran.
pub const RAN_SHOWN: Duration = Duration::from_secs(2);
/// A step of a light's warmth dial, in kelvin, and of its colour's, in degrees.
pub const KELVIN_STEP: i32 = 50;
pub const HUE_STEP: i32 = 4;
/// The colour dial's far end, a step short of where it began (red).
pub const HUE_MAX: u16 = 356;
/// How long a dimmer turned down holds at its lowest before turning on
/// down turns the light off: a quick spin that only meant to dim stops there.
const DETENT: Duration = Duration::from_millis(250);
/// How far the cards follow a turn past either end, in counts.
pub const END_GIVE: i32 = CARD_STEP / 6;
pub const SNAP: Duration = Duration::from_millis(250);
/// How long the screen stays, untouched, on the cards or anything opened
/// from them, before it times out (Home Assistant's card_idle, if set).
pub const CARD_IDLE: Duration = Duration::from_secs(20);
/// Back to the thermostat this long after the last input on nlclient's
/// screens, once nlclient shows its home dial again.
pub const NATIVE_IDLE: Duration = Duration::from_secs(5);
/// What Home Assistant wakes the Nest to changed: a screen left this long
/// untouched moves to it (an automation's choice, or Automatic's).
pub const FOLLOW_WAKE: Duration = Duration::from_secs(5);
/// Following it, each step of the way (out to the cards, across to its
/// card, into it) shows at least this long, and until the cards rest.
pub const JOURNEY_STEP: Duration = Duration::from_millis(450);
/// How often the unit is held awake again while a card shows.
pub const KEEP: Duration = Duration::from_secs(4);
/// The least time between commands while turning.
pub const SEND_EVERY: Duration = Duration::from_millis(300);
/// How long a woken display has to light before dark means it went out.
pub const LIGHTING: Duration = Duration::from_millis(1500);
/// The thermostat's target goes to nlclient once the ring has rested this
/// long, not at every step: each change is a bucket write it acts on.
pub const SETTLE: Duration = Duration::from_millis(700);
/// An open screen's number follows its device once the ring has rested
/// this long: a change made elsewhere (a phone, an automation) shows, and
/// one the hand just made has gone out and come back first.
pub const FOLLOW_AFTER: Duration = Duration::from_secs(2);
/// How long a media player's volume shows large after the ring turns.
pub const VOLUME_SHOWN: Duration = Duration::from_millis(1500);
/// How long the thermostat's dial says "Heat set to" after the ring turns.
pub const SET_SHOWN: Duration = Duration::from_secs(3);
/// How long a value the thermostat sent (a light's brightness, a speaker's
/// volume, a blind's position) stands on its card over what Home Assistant
/// last said, while Home Assistant catches up: the card shows it at once,
/// and an older report arriving meanwhile doesn't put it back.
pub const EXPECT: Duration = Duration::from_secs(4);
/// The minutes a hot water boost runs from the thermostat's menu.
/// An alarm's code pad: the digits round the ring in rotary-phone order,
/// then (when the code's length isn't known) a ✓ that sends it; the marker
/// starts on 5.
pub const DIGITS: [char; 10] = ['1', '2', '3', '4', '5', '6', '7', '8', '9', '0'];
pub const PAD_START: u8 = 4;
/// One of an alarm's options, as its state offers them (alarm_options).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AlarmOption {
    /// Back to the cards.
    Back,
    /// Armed to one of its modes, by its place in its card's.
    Arm(u8),
    Disarm,
    /// The exit delay stopped: disarmed again.
    Cancel,
}

/// An alarm's options, Back first: disarmed, its modes; arming, Cancel;
/// armed, coming in or going off, Disarm.
pub fn alarm_options(card: &AlarmCard) -> Vec<AlarmOption> {
    let mut options = vec![AlarmOption::Back];
    match card.state.as_str() {
        "disarmed" => options.extend((0..card.modes.len().min(5)).map(|i| AlarmOption::Arm(i as u8))),
        "arming" => options.push(AlarmOption::Cancel),
        _ if card.armed().is_some() || card.urgent() => options.push(AlarmOption::Disarm),
        _ => {}
    }
    options
}

/// Wrong Settings PINs before it locks, and for how long.
pub const SETTINGS_TRIES: u8 = 5;
pub const SETTINGS_LOCKOUT: Duration = Duration::from_secs(300);

/// The most digits a code takes before it goes by itself.
pub const CODE_MAX: usize = 12;
/// How long an alarm command waits for Home Assistant's answer, and how
/// long what it said shows.
pub const ALARM_WAIT: Duration = Duration::from_secs(8);
pub const ALARM_NOTE: Duration = Duration::from_secs(4);
/// The code entered to arm is kept (in memory only) this long at most, so
/// one press cancels the exit delay, or arms anyway with a door open.
pub const CODE_KEPT: Duration = Duration::from_secs(180);
/// How often an alarm with a countdown or going off is drawn again.
pub const ALARM_FRAME: Duration = Duration::from_millis(250);

/// A row of the thermostat's own Settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Setting {
    /// Eco's lowest temperature, and highest (with cooling).
    EcoLow,
    EcoHigh,
    HomeAway,
    /// Auto-Schedule: the thermostat learns a schedule.
    Learning,
    EarlyOn,
    Sunblock,
    HotWaterSchedule,
    /// How the screens look: the Nest's own, or Fledge's.
    Theme,
    /// °C or °F.
    Scale,
    /// Nest's own dial in place of the thermostat card.
    NestDial,
    /// Fledge's version; pressed, it looks for an update, or installs one.
    Software,
    /// nlclient's own Settings, for the rest (Wi-Fi, equipment, reset).
    More,
    Done,
}

impl Setting {
    /// The ones set on their own dial (temperatures), with their range.
    pub fn range(self, fahrenheit: bool) -> Option<(f64, f64, f64)> {
        let c = |low: f64, high: f64| if fahrenheit {
            ((low * 1.8 + 32.0).round(), (high * 1.8 + 32.0).round(), 1.0)
        } else {
            (low, high, 0.5)
        };
        match self {
            Setting::EcoLow => Some(c(crate::commands::ECO_LOW.0, crate::commands::ECO_LOW.1)),
            Setting::EcoHigh => Some(c(crate::commands::ECO_HIGH.0, crate::commands::ECO_HIGH.1)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Slot {
    Thermostat,
    Card(usize),
    Settings,
}

/// What an item of a device's ring of actions does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Back to the cards.
    Back,
    /// Switches the light on (true) or off.
    Switch(bool),
    /// Plays (true) or pauses the media player.
    Play(bool),
    /// A light's white: its own dial.
    Warmth,
    /// A light's colour: its own dial.
    Colour,
    /// A media player's next and previous tracks.
    Next,
    Previous,
    /// A media player's sources: a list to choose from.
    Source,
    /// A climate's modes, fan speeds, presets, swing or horizontal swing:
    /// a list to choose from.
    Choose(ClimateChoice),
    /// A light group's own lights, each to switch.
    Members,
    /// A cover opened or closed whole.
    Open,
    Close,
    /// A fan's direction, flipped.
    Direction,
    /// A fan's oscillation, flipped.
    Oscillate,
    /// A fan's presets: a list to choose from.
    Presets,
    /// The thermostat's own, beyond what every thermostat card's menu has:
    /// Nest's own dial (its schedule, its menus). (Its hot water boost is a
    /// list, as a climate's are: Choose(HotWater).)
    NestDial,
    /// A scene, script or button run.
    Run,
    /// A glance face's action, by its place among them: run, or switched.
    Face(usize),
    /// The Focus card's: on past the block on show, back to ready, and
    /// busy started (true) or ended.
    FocusSkip,
    FocusStop,
    FocusBusy(bool),
}

/// The off thermostat's prompt, as the Nest's words, and its choices: on
/// (heat), left off, or not now. Listed under it as Settings are, from row 1
/// (row 0 is the question).
pub const PROMPT_ON: usize = 1;
#[cfg(test)]
pub const PROMPT_OFF: usize = 2;
pub const PROMPT_CANCEL: usize = 3;

/// Which thermostat a dial is: this one, or a Home Assistant climate's
/// card. Both are the same card, drawn and turned alike; only what a change
/// sends differs (nestlocal's own commands, or Home Assistant's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dial {
    Nest,
    Card(usize),
}

impl Dial {
    pub fn slot(self) -> Slot {
        match self {
            Dial::Nest => Slot::Thermostat,
            Dial::Card(slot) => Slot::Card(slot),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// No cards, or no nlclient: everything as stock.
    Idle,
    /// nlclient's screen with the ring held, the UI not showing: asleep, or
    /// lit by something other than the ring.
    Home,
    /// nlclient's screen and ring: the thermostat opened (its temperature,
    /// menus and settings).
    Native,
    /// The cards zoomed out, on the one at this place in the deck.
    Chooser(usize),
    LightList { slot: usize, selected: usize },
    LightDim { slot: usize, light: usize, on: bool, value: u8 },
    /// A light's white, in kelvin, and its colour, by hue: dials of their own.
    LightWarmth { slot: usize, light: usize, value: u16 },
    LightHue { slot: usize, light: usize, value: u16 },
    Volume { slot: usize, value: u8 },
    /// A camera, full screen, its picture refreshed while it shows.
    Camera { slot: usize },
    /// A select's options, `selected` highlighted (its last row Back).
    OptionList { slot: usize, selected: usize },
    /// A thermostat's modes, fan speeds, presets or swings, listed as a
    /// select's options are (its last row Back).
    DialList { of: Dial, list: ClimateChoice, selected: usize },
    /// A light group's own lights, `selected` highlighted (its last row Back).
    Members { slot: usize, selected: usize },
    /// A media player's sources, its Back row after them.
    Sources { slot: usize, selected: usize },
    /// A cover, the ring setting how open (percent).
    CoverSet { slot: usize, value: u8 },
    /// A fan, the ring setting its speed (percent) where it has one.
    /// `value` 0: off, or on at a speed Home Assistant hasn't given yet.
    FanSet { slot: usize, on: bool, value: u8 },
    /// A fan's presets, its Back row after them.
    FanList { slot: usize, selected: usize },
    /// The time, the weather and what's on, as someone comes near; a touch
    /// shows what waking does.
    Glance,
    /// A thermostat's dial, the ring setting its target (as it shows it).
    Dial { of: Dial, target: f64 },
    /// Its Settings, `selected` highlighted, and one set on its own dial.
    Settings { selected: usize },
    SettingSet { setting: Setting, value: f64 },
    /// Settings' Theme: the two side by side, `fledge` chosen.
    ThemePick { fledge: bool },
    /// A thermostat off and its ring turned: change the mode? Over its dial
    /// at `target`, `selected` (PROMPT_ON..=PROMPT_CANCEL) highlighted.
    Prompt { of: Dial, target: f64, selected: usize },
    /// A notification over `back`, which shows again once it goes.
    Alert { id: String, back: Box<Mode> },
    /// A device's ring of actions over `view`, `selected` chosen.
    Menu { view: Box<Mode>, actions: Vec<Action>, selected: usize },
    /// A scene, script or button opened: a press its menu, a hold runs it.
    ActionView { slot: usize },
    /// A glance face opened, full screen: a press its actions (Back first),
    /// a hold the one it holds for, if it has one.
    FaceView { slot: usize },
    /// An alarm opened: its state, a countdown while one runs.
    AlarmView { slot: usize },
    /// The Focus card opened: its timer. A hold starts, pauses or carries
    /// on, the ring sets the length (or a minute on or off a block), a
    /// press its options.
    FocusView { slot: usize },
    /// Its options round the ring (alarm_options): Back first, then its
    /// modes to arm to, Disarm or Cancel, as its state has them.
    AlarmModes { slot: usize, selected: usize },
    /// Its code pad: to arm to its mode `arm` (by place), else to disarm;
    /// the marker on digit `at` (10: the ✓), `entered` so far.
    AlarmPad { slot: usize, arm: Option<u8>, at: u8, entered: Code },
    /// The Settings PIN's pad (#34): the marker on `at`, `entered` so far,
    /// then on to `then` (Settings, or the Nest's own dial).
    SettingsPad { at: u8, entered: Code, then: Box<Mode> },
    /// Arming to `arm` refused with a door or window open: arm anyway?
    AlarmOpen { slot: usize, arm: u8 },
}

impl Mode {
    /// Whether the UI owns the display in this mode.
    pub fn owning(&self) -> bool {
        !matches!(self, Mode::Idle | Mode::Home | Mode::Native)
    }

    fn holding(&self) -> bool {
        !matches!(self, Mode::Idle | Mode::Native)
    }

    /// The card a device's own screen belongs to.
    pub fn card_slot(&self) -> Option<Slot> {
        match self {
            Mode::LightList { slot, .. } | Mode::LightDim { slot, .. } | Mode::LightWarmth { slot, .. }
            | Mode::LightHue { slot, .. } | Mode::Camera { slot }
            | Mode::Volume { slot, .. } | Mode::OptionList { slot, .. } | Mode::Members { slot, .. } | Mode::Sources { slot, .. }
            | Mode::CoverSet { slot, .. } | Mode::FanSet { slot, .. } | Mode::FanList { slot, .. }
            | Mode::ActionView { slot } | Mode::FaceView { slot } | Mode::AlarmView { slot } | Mode::AlarmPad { slot, .. }
            | Mode::AlarmModes { slot, .. } | Mode::FocusView { slot }
            | Mode::AlarmOpen { slot, .. } => Some(Slot::Card(*slot)),
            Mode::Dial { of, .. } | Mode::DialList { of, .. } | Mode::Prompt { of, .. } => Some(of.slot()),
            Mode::Menu { view, .. } => view.card_slot(),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    /// Ring counts, clockwise positive.
    Turn(i32),
    Press,
    /// The button held (LONG_PRESS): back a level.
    LongPress,
    /// Back chosen in nlclient's own menu, which is now on its dial.
    NativeBack,
    /// nlclient's Settings, opened from the cards, left for its dial.
    SettingsDone,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Take the display, keeping nlclient's frame, or give it back with it.
    Own(bool),
    /// Hold the ring and button, or leave them to nlclient.
    Hold(bool),
    /// Asks nlclient to light its display (a turn while it was dark). While
    /// the UI owns the display, nlclient keeps it lit by itself.
    WakeDisplay,
    /// The Nest's click, for a step of the ring or a press.
    Click,
    /// A lower click: a light turned off by turning past its lowest.
    ClickLow,
    /// Holds the unit awake while a card shows.
    KeepAwake,
    /// nlclient's Settings, from its menu: opened, Back checked as chosen,
    /// one step on to Settings, checked again, and pressed.
    OpenNestSettings,
    /// A notification's chime.
    Chime,
    /// Nest's own dial for the thermostat (true), or the thermostat card:
    /// kept for the next start.
    NestDial(bool),
    /// The Fledge theme (true), or the Nest's: kept for the next start.
    Theme(bool),
    /// The Focus card's timer changed: kept, and told to Home Assistant.
    FocusChanged,
    /// Something happened to it, for Home Assistant's automations.
    FocusEvent(Happened),
    /// A block ran out: this many tones, rising for focus done.
    FocusTones(u8, bool),
    Send(Command),
}

pub struct Machine {
    pub mode: Mode,
    pub cards: Cards,
    /// Set when a turn or press woke the display: what shows first appears
    /// at once, as the display lights.
    pub woke: bool,
    /// Set until the first input after waking to the cards: the hint.
    pub hint: bool,
    dirty: bool,
    last_input: Instant,
    /// When the unit was last held awake under a card; None: now.
    last_keep: Option<Instant>,
    turn: i32,
    /// The turn that woke the screen (from dark or the glance) is still
    /// going: the ring stays held and its counts are dropped until the hand
    /// pauses, so it doesn't run on into what opened (#25).
    waking_turn: bool,
    movement: i32,
    pending: Option<Command>,
    /// A dimmer that reached its lowest turning down, and when: turning on
    /// down from there after DETENT turns it off (B2).
    floor: Option<(usize, usize, Instant)>,
    /// A limit being pushed on: which end, the clicks so far, the last one.
    push: Option<(i8, u8, Instant)>,
    last_sent: Instant,
    /// What was last said of the display and the ring (Effect::Own, Hold).
    owned: bool,
    held: bool,
    /// Until when the display, just woken, may still be dark.
    lighting: Option<Instant>,
    /// The notification showing, and until when.
    pub alert: Option<Alert>,
    alert_until: Option<Instant>,
    /// A glance to try (the panel's, unsaved) and until when it shows.
    trial: Option<(Glance, Instant)>,
    /// A scene or script just run from its card, and when: its card says
    /// so for a moment.
    pub ran: Option<(usize, Instant)>,
    /// When a camera showing full screen last asked for a picture.
    pictured: Option<Instant>,
    /// nlclient's Settings opened from the cards: on its dial again, the
    /// cards (SettingsDone), not the thermostat.
    pub settings_open: bool,
    /// Whether the display was lit at the last tick: lighting by itself
    /// (someone coming near) wakes to the cards as a turn would.
    was_lit: Option<bool>,
    /// This thermostat's own state, once nestlocal has it, and whether its
    /// card gives way to Nest's own dial (the thermostat as it was).
    pub nest: Option<Nest>,
    pub nest_dial: bool,
    /// When the thermostat's ring last turned: its dial says what it's set
    /// to for SET_SHOWN after.
    pub set_at: Option<Instant>,
    /// When the ring last stepped a ring of actions on (MENU_EVERY).
    menu_stepped: Option<Instant>,
    /// How far the thermostat's ring has gone towards its next step (-1..1),
    /// its mark following, and staying there at rest, as the Nest's does.
    pub dial_offset: f64,
    /// When a media player's ring last turned: its volume shows large for
    /// VOLUME_SHOWN after, its track the rest of the time.
    pub volume_at: Option<Instant>,
    /// The Fledge theme rather than the Nest's.
    pub fledge: bool,
    /// nlclient's screen patch lets the UI hold the display at rest, its own
    /// timing putting it out (keeper.rests): the UI never hands it back but
    /// to nlclient's own screens (holds_screen).
    pub rests: bool,
    /// When the thermostat last saw someone close.
    near_at: Option<Instant>,
    /// Lit by the Nest for someone across the room and kept dark, as Home
    /// Assistant asks (Far::Dark): the backlight goes off until anything
    /// shows (backlight_off).
    kept_dark: bool,
    /// Home Assistant keeps the screen on (set/screen_on): nothing times out
    /// to black but as it chose for across the room (keep_on).
    pub kept_on: bool,
    /// The battery runs low (battery.rs): what shows is left alone for
    /// CARD_IDLE at most, whoever is close, and the Focus card doesn't hold
    /// the screen.
    pub battery_low: bool,
    /// What waking shows changed, and the screen hasn't followed yet
    /// (FOLLOW_WAKE); a hand on it drops it.
    wake_moved: bool,
    /// Following what waking shows, the way a hand would: out to the cards
    /// (stage 0), across to its card (1), then into it; and since when.
    pub journey: Option<(u8, Instant)>,
    /// Whether the cards on screen have come to rest (the runtime says;
    /// a journey's next step waits for it).
    pub cards_settled: bool,
    /// Each alarm's state as last heard, by entity: one coming to need
    /// whoever's there (its entry delay, going off) takes the screen.
    alarm_states: std::collections::HashMap<String, String>,
    alarm_takeover: Option<usize>,
    /// The code just entered to arm, and when: see CODE_KEPT.
    alarm_code: Option<(Code, Instant)>,
    /// The alarm and mode last armed to, for an answer that a door is open.
    alarm_arming: Option<(usize, u8)>,
    /// An alarm command sent and not yet answered, since when.
    pub alarm_wait: Option<Instant>,
    /// What Home Assistant last said of one, while it shows.
    pub alarm_note: Option<(String, Instant)>,
    /// The code locked out after too many tries, until when.
    pub alarm_locked: Option<Instant>,
    /// The Settings PIN entered since the screen was last at the cards;
    /// wrong ones in a row; locked out until when; what to say of the last.
    settings_unlocked: bool,
    settings_tries: u8,
    pub settings_locked: Option<Instant>,
    pub settings_note: Option<String>,
    /// What's open, as arming was refused for it.
    pub alarm_open: Vec<String>,
    alarm_drawn: Option<Instant>,
    /// Values sent to Home Assistant's devices, and when (EXPECT).
    expected: Vec<(Command, Instant)>,
    /// The cards as Home Assistant last sent them, before what was sent
    /// stood over them: its word again once those run out.
    reported: Cards,
    /// What was lately sent each device (EXPECT), to see a change made
    /// elsewhere at once.
    trails: Vec<Trail>,
    /// Each light's brightness as Home Assistant last said while it was on:
    /// it says none while a light is off, and one switched on comes back
    /// at it, so its dimmer shows that, not full.
    levels: std::collections::HashMap<String, u8>,
    /// The Focus card's timer (focus.rs), the runtime's to load and keep.
    pub focus: Focus,
    /// The wall clock (Unix seconds) at an instant: the timer runs by it.
    wall: (Instant, f64),
    /// Its seconds as last drawn, for the next to show.
    focus_drawn: Option<i64>,
}

impl Machine {
    pub fn new(now: Instant) -> Machine {
        Machine {
            mode: Mode::Idle, cards: Cards::default(), woke: false, hint: false, dirty: false, last_input: now,
            last_keep: None, turn: 0, waking_turn: false, movement: 0, pending: None, last_sent: now, owned: false, held: false,
            lighting: None, was_lit: None, alert: None, alert_until: None, trial: None, ran: None, pictured: None, settings_open: false,
            nest: None, nest_dial: false, set_at: None, menu_stepped: None, dial_offset: 0.0, volume_at: None, fledge: false,
            rests: false, near_at: None, kept_dark: false, kept_on: false, battery_low: false, wake_moved: false, journey: None, cards_settled: true, floor: None, push: None, alarm_states: Default::default(), alarm_takeover: None,
            alarm_code: None, alarm_arming: None, alarm_wait: None, alarm_note: None, alarm_locked: None,
            settings_unlocked: false, settings_tries: 0, settings_locked: None, settings_note: None,
            alarm_open: Vec::new(), alarm_drawn: None, expected: Vec::new(), reported: Cards::default(), trails: Vec::new(),
            levels: Default::default(), focus: Focus::default(), wall: (now, 1_800_000_000.0), focus_drawn: None,
        }
    }

    /// How long since the last turn or press.
    pub fn idle(&self, now: Instant) -> Duration {
        now.duration_since(self.last_input)
    }

    /// The wall clock now is `unix` (Unix seconds), as the runtime reads it.
    pub fn set_wall(&mut self, now: Instant, unix: f64) {
        self.wall = (now, unix);
    }

    /// Unix seconds at `at`.
    pub fn unix(&self, at: Instant) -> f64 {
        let (then, unix) = self.wall;
        if at >= then { unix + at.duration_since(then).as_secs_f64() } else { unix - then.duration_since(at).as_secs_f64() }
    }

    /// The Focus card, and where it is among the cards.
    pub fn focus_card(&self) -> Option<(usize, &FocusCard)> {
        self.cards.cards.iter().enumerate().find_map(|(slot, card)| match card {
            Card::Focus(card) => Some((slot, card)),
            _ => None,
        })
    }

    /// The timer's settings: its card's, or the usual ones without it.
    pub fn plan(&self) -> Plan {
        self.focus_card().map(|(_, card)| card.plan()).unwrap_or_default()
    }

    /// While anything runs on the Focus card and it asks to keep the screen
    /// on: its place. Not on a low battery.
    fn focus_keeps(&self) -> Option<usize> {
        self.focus_card().filter(|(_, card)| card.keep_on && self.focus.leads() && !self.battery_low).map(|(slot, _)| slot)
    }

    /// What waking shows: the Focus card while it leads (a block, or busy
    /// by hand: Focus::leads), if it
    /// asks; else what Home Assistant chose.
    fn wake_to(&self) -> Wake {
        match self.focus_card() {
            Some((slot, card)) if card.wake_to && self.focus.leads() => Wake::Card(slot),
            _ => self.cards.wake(),
        }
    }

    /// The timer changed (`happened`, if anything to tell): kept, told,
    /// drawn. Starting or ending, what waking shows may move with it.
    fn focus_changed(&mut self, was_active: bool, happened: Option<Happened>, out: &mut Vec<Effect>) {
        if let Some(happened) = happened {
            logf!("ui: focus: {}", happened.name());
            out.push(Effect::FocusEvent(happened));
        }
        out.push(Effect::FocusChanged);
        self.dirty = true;
        self.focus_drawn = None;
        if was_active != self.focus.leads() && self.focus_card().is_some_and(|(_, c)| c.wake_to) && !self.cards.cards.is_empty() {
            self.wake_moved = true;
        }
    }

    /// Home Assistant's command for the timer (<base>/set/focus).
    pub fn focus_order(&mut self, order: &Order, now: Instant, out: &mut Vec<Effect>) {
        let (plan, unix, was) = (self.plan(), self.unix(now), self.focus.leads());
        match order.apply(&mut self.focus, &plan, unix) {
            Ok((happened, changed)) if changed || happened.is_some() => self.focus_changed(was, happened, out),
            Ok(_) => {}
            Err(e) => logf!("ui: focus: {e}"),
        }
    }

    /// The Focus card's options, as its timer has them: Back first.
    fn focus_actions(&self) -> Vec<Action> {
        let mut actions = vec![Action::Back];
        match self.focus.phase {
            Phase::Ready => actions.push(Action::FocusBusy(true)),
            Phase::Busy => actions.push(Action::FocusBusy(false)),
            // A focus block waiting: nothing to skip to but its break.
            Phase::Focus if self.focus.waiting => actions.push(Action::FocusStop),
            _ => actions.extend([Action::FocusSkip, Action::FocusStop]),
        }
        actions
    }

    /// The clock moved on: a new day, a block run out (its tones, and its
    /// card shown, woken), and the card's seconds drawn as they go.
    fn focus_tick(&mut self, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        let unix = self.unix(now);
        let offset = self.cards.glance.as_ref().map_or(0, |g| g.offset);
        if self.focus.new_day((unix as i64 + offset).div_euclid(86_400)) {
            out.push(Effect::FocusChanged);
        }
        let (plan, was) = (self.plan(), self.focus.leads());
        if let Some((happened, late)) = self.focus.tick(&plan, unix) {
            self.focus_changed(was, Some(happened), out);
            let tones = self.focus_card().map_or(3, |(_, card)| card.tones());
            if !late && tones > 0 {
                out.push(Effect::FocusTones(tones, happened == Happened::FocusDone));
            }
            // Its card, to say so: woken for it, unless something that
            // needs whoever's there shows.
            let slot = self.focus_card().map(|(slot, _)| slot);
            let free = !matches!(self.mode, Mode::Idle | Mode::Native | Mode::Alert { .. }) && !self.alarm_urgent();
            if let (Some(slot), true, false) = (slot, free, late) {
                if !lit {
                    out.push(Effect::WakeDisplay);
                    self.lighting = Some(now + LIGHTING);
                }
                self.last_input = now;
                self.journey = None;
                self.go(Mode::FocusView { slot }, out);
            }
        }
        // Its seconds, on screen as they go.
        let shows = match &self.mode {
            Mode::FocusView { .. } => true,
            Mode::Glance => self.focus.active() && self.focus_card().is_some(),
            _ => false,
        };
        let moving = self.focus.running() || self.focus.phase == Phase::Busy;
        if shows && moving {
            let second = unix.floor() as i64;
            if self.focus_drawn != Some(second) {
                self.focus_drawn = Some(second);
                self.dirty = true;
            }
        }
    }

    /// Whether the thermostat is our own card, rather than Nest's dial.
    pub fn own_thermostat(&self) -> bool {
        !self.nest_dial && self.nest.is_some()
    }

    /// Whether the thermostat has a card: it acts as one, and Home
    /// Assistant hasn't hidden it.
    pub fn thermostat_card(&self) -> bool {
        self.cards.show_thermostat() && self.nest.as_ref().is_none_or(|n| n.acting)
    }

    /// Whether Nest's own dial stands in for the thermostat's card: only
    /// while it has one.
    fn nest_dial_shown(&self) -> bool {
        self.nest_dial && self.thermostat_card()
    }

    /// The thermostat's state, as nestlocal has it now.
    pub fn set_nest(&mut self, mut nest: Nest) {
        nest.limit(self.cards.thermostat_limits());
        nest.card.rooms = self.cards.thermostat_rooms().iter().map(|r| r.in_scale(nest.fahrenheit)).collect();
        if self.nest.as_ref() != Some(&nest) {
            self.nest = Some(nest);
            self.dirty = true;
            // No longer a thermostat: off its screens, to rest.
            if !self.thermostat_card() && self.mode.card_slot() == Some(Slot::Thermostat) {
                self.mode = Mode::Home;
            }
        }
    }

    /// The rows of Settings, for what this thermostat has.
    pub fn settings(&self) -> Vec<Setting> {
        let nest = self.nest.as_ref();
        if nest.is_some_and(|n| !n.acting) {
            // A panel on the wall: nothing of heating.
            return vec![Setting::Theme, Setting::Scale, Setting::Software, Setting::More, Setting::Done];
        }
        let mut rows = vec![Setting::EcoLow];
        if nest.is_some_and(|n| n.can_cool) {
            rows.push(Setting::EcoHigh);
        }
        rows.extend([Setting::HomeAway, Setting::Learning, Setting::EarlyOn]);
        if nest.is_none_or(|n| n.can_heat) {
            rows.push(Setting::Sunblock);
        }
        if nest.is_some_and(|n| n.hot_water) {
            rows.push(Setting::HotWaterSchedule);
        }
        rows.push(Setting::Theme);
        rows.push(Setting::Scale);
        if self.thermostat_card() {
            rows.push(Setting::NestDial);
        }
        rows.extend([Setting::Software, Setting::More, Setting::Done]);
        rows
    }

    /// The thermostat opened: its own dial, or Nest's.
    fn thermostat(&mut self) -> Mode {
        self.dial_offset = 0.0;
        match &self.nest {
            Some(_) if !self.nest_dial_shown() => self.dial_at(Dial::Nest),
            _ => Mode::Native,
        }
    }

    /// Settings, on `setting`'s row.
    fn settings_at(&self, setting: Setting) -> Mode {
        Mode::Settings { selected: self.settings().iter().position(|s| *s == setting).unwrap_or(0) }
    }

    /// Sends one of the thermostat's own commands.
    fn nest_command(&mut self, name: &str, arg: impl Into<String>, out: &mut Vec<Effect>) {
        out.push(Effect::Send(Command::Nest(name.into(), arg.into())));
    }

    /// The cards in turning order: Home Assistant's, with the thermostat
    /// where it put it (first, unless it says), then settings.
    pub fn deck(&self) -> Vec<Slot> {
        let count = self.cards.cards.len();
        let mut deck: Vec<Slot> = (0..count).map(Slot::Card).collect();
        if self.thermostat_card() {
            deck.insert(self.cards.thermostat().min(count), Slot::Thermostat);
        }
        // Hidden from Home Assistant, unless there'd be nothing to show.
        if self.cards.show_settings() || deck.is_empty() {
            deck.push(Slot::Settings);
        }
        deck
    }

    /// Where `slot` is in the deck.
    pub fn place(&self, slot: Slot) -> usize {
        self.deck().iter().position(|s| *s == slot).unwrap_or(0)
    }

    /// Whether the display needs drawing; clears it.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// New cards from Home Assistant: keeps the mode if what it shows exists.
    pub fn set_cards(&mut self, cards: Cards, out: &mut Vec<Effect>) {
        // A device reported off the way the Nest was taking it: changed
        // elsewhere (a phone, straight after a turn). What was sent stops
        // standing over it, and an open screen shows it now.
        let mut elsewhere = false;
        // A light switched on, and not turned since: what Home Assistant
        // says of it while it comes on (its own brightness, a fade, another
        // integration setting it) its open dimmer takes at once.
        let mut came_on = Vec::new();
        let mut trails = std::mem::take(&mut self.trails);
        trails.retain_mut(|trail| {
            if trail.explains(trail.aspect.read(&cards, &trail.id)) {
                if trail.on && trail.sent.is_empty() && trail.caught {
                    came_on.push(trail.id.clone());
                }
                return true;
            }
            self.expected.retain(|(c, _)| Aspect::of(c).is_none_or(|(id, aspect, _)| id != trail.id || aspect != trail.aspect));
            elsewhere = true;
            false
        });
        self.trails = trails;
        for card in &cards.cards {
            if let Card::Lights(card) = card {
                for light in card.lights.iter().chain(card.members.iter()) {
                    if let (true, Some(level)) = (light.on, light.brightness) {
                        self.levels.insert(light.id.clone(), level);
                    }
                }
            }
        }
        self.reported = cards.clone();
        self.wake_moved |= cards.wake() != self.cards.wake() && !self.cards.cards.is_empty();
        self.cards = cards;
        if self.mode == Mode::Home && self.kept_dark && self.cards.far() != Far::Dark {
            self.kept_dark = false;
            self.dirty = true;
        }
        // Its own ring's limits come with the cards.
        if let Some(nest) = self.nest.as_mut() {
            nest.limit(self.cards.thermostat_limits());
            nest.card.rooms = self.cards.thermostat_rooms().iter().map(|r| r.in_scale(nest.fahrenheit)).collect();
        }
        // What was just sent stands until Home Assistant has caught up.
        for (command, _) in self.expected.clone() {
            self.apply_sent(&command);
        }
        self.remember_levels();
        self.alarms_changed(out);
        let (deck, card) = (self.deck().len(), self.thermostat_card());
        let fine = |mode: &Mode, cards: &Cards| match mode {
            Mode::Chooser(index) => *index < deck,
            Mode::Dial { of, .. } | Mode::DialList { of, .. } | Mode::Prompt { of, .. } => match of {
                Dial::Nest => card,
                Dial::Card(slot) => matches!(cards.cards.get(*slot), Some(Card::Climate(_))),
            },
            Mode::LightList { slot, .. } => matches!(cards.cards.get(*slot), Some(Card::Lights(_))),
            Mode::Volume { slot, .. } | Mode::Sources { slot, .. } => matches!(cards.cards.get(*slot), Some(Card::Media(_))),
            Mode::Camera { slot } => matches!(cards.cards.get(*slot), Some(Card::Camera(_))),
            Mode::OptionList { slot, .. } => matches!(cards.cards.get(*slot), Some(Card::Options(_))),
            Mode::CoverSet { slot, .. } => matches!(cards.cards.get(*slot), Some(Card::Cover(_))),
            Mode::FanSet { slot, .. } | Mode::FanList { slot, .. } => matches!(cards.cards.get(*slot), Some(Card::Fan(_))),
            Mode::AlarmView { slot } | Mode::AlarmPad { slot, .. } | Mode::AlarmOpen { slot, .. } => {
                matches!(cards.cards.get(*slot), Some(Card::Alarm(_)))
            }
            Mode::AlarmModes { slot, selected } => {
                matches!(cards.cards.get(*slot), Some(Card::Alarm(a)) if *selected < alarm_options(a).len())
            }
            Mode::ActionView { slot } => matches!(cards.cards.get(*slot), Some(Card::Action(_))),
            Mode::FaceView { slot } => matches!(cards.cards.get(*slot), Some(Card::Face(_))),
            Mode::FocusView { slot } => matches!(cards.cards.get(*slot), Some(Card::Focus(_))),
            Mode::Members { slot, .. } => matches!(cards.cards.get(*slot), Some(Card::Lights(c)) if !c.members.is_empty()),
            Mode::LightDim { slot, light, .. } | Mode::LightWarmth { slot, light, .. }
            | Mode::LightHue { slot, light, .. } => match cards.cards.get(*slot) {
                Some(Card::Lights(card)) => *light < card.lights.len(),
                _ => false,
            },
            _ => true,
        };
        let shown = match &self.mode {
            Mode::Menu { view, .. } => view.as_ref(),
            mode => mode,
        };
        let dimming = match self.mode {
            Mode::LightDim { slot, light, .. } => match self.card(slot) {
                Some(Card::Lights(card)) => card.lights.get(light).is_some_and(|l| came_on.contains(&l.id)),
                _ => false,
            },
            _ => false,
        };
        if !fine(shown, &self.cards) {
            self.go(Mode::Home, out);
        } else if elsewhere || dimming {
            self.follow();
        }
        self.dirty = true;
    }

    /// A light off shows the brightness it last had (levels): Home
    /// Assistant gives none for it, and it comes back on at that.
    fn remember_levels(&mut self) {
        for card in &mut self.cards.cards {
            if let Card::Lights(card) = card {
                for light in card.lights.iter_mut().chain(card.members.iter_mut()) {
                    if light.brightness.is_none() {
                        light.brightness = self.levels.get(&light.id).copied();
                    }
                }
            }
        }
    }

    /// Whether the cards should run: there are some, and nlclient is up.
    pub fn set_active(&mut self, nlclient: bool, now: Instant, out: &mut Vec<Effect>) {
        let active = nlclient && !self.cards.cards.is_empty();
        if !active && self.mode != Mode::Idle {
            logf!("ui: {}", if nlclient { "no cards: the thermostat as it was" } else { "standing aside: nlclient stopped, or the display is Doom's" });
            self.go(Mode::Idle, out);
        } else if active && self.mode == Mode::Idle {
            logf!("ui: {} home screen cards", self.cards.cards.len());
            // nlclient may be anywhere; the cards start from its home dial.
            self.go(Mode::Native, out);
            self.last_input = now - NATIVE_IDLE;
        }
    }

    fn card(&self, slot: usize) -> Option<&Card> {
        self.cards.cards.get(slot)
    }

    /// Whether Home Assistant decides when to heat (demand.rs).
    fn asked(&self) -> bool {
        self.nest.as_ref().is_some_and(|n| n.asked.is_some())
    }

    /// Whether the UI shows on the display: its own screens, and the cards
    /// while a turn from the lit thermostat is under way; at rest too, dark,
    /// when it holds the screen.
    pub fn owns(&self) -> bool {
        self.mode.owning() || (self.mode == Mode::Home && (self.turn != 0 || self.holds_screen()))
    }

    /// Whether the UI keeps the display at rest (Home, black) rather than
    /// handing it back to nlclient's dial: unless Nest's own dial is the
    /// thermostat, and only with a screen patch that lets it go dark.
    pub fn holds_screen(&self) -> bool {
        self.rests && !self.nest_dial_shown()
    }

    /// Whether nlclient's own timing puts the display out (the UI not
    /// keeping it lit): at rest, and under the glance, which lasts as long
    /// as nlclient keeps it lit for whoever's in the room.
    pub fn resting(&self) -> bool {
        // A glance being tried is kept lit for as long as it's tried.
        self.holds_screen() && self.turn == 0 && matches!(self.mode, Mode::Home | Mode::Glance) && self.trial.is_none()
    }

    /// The thermostat saw someone: across the room (its PIR), or close (its
    /// approach reading, about each second while they're there). Across the
    /// room, a lit display at rest (black) shows the glance again. Close, it
    /// shows what Home Assistant asked for, lit if dark; the cards stay
    /// while someone is close.
    pub fn sensed(&mut self, sensor: Sensor, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        match sensor {
            Sensor::Motion => {
                if lit && self.mode == Mode::Home && self.turn == 0 && self.holds_screen()
                    && self.cards.far() == Far::Glance {
                    self.last_input = now;
                    self.go(Mode::Glance, out);
                }
                return;
            }
            Sensor::Near => {
                // On a low battery someone coming close lights it, and
                // someone staying there doesn't again.
                let stayed = self.near_at.replace(now).is_some_and(|at| now.duration_since(at) < CARD_IDLE);
                if self.battery_low && stayed {
                    return;
                }
            }
        }
        if !matches!(self.mode, Mode::Home | Mode::Glance) || self.turn != 0 {
            return;
        }
        let near = self.cards.near();
        if near == Near::None || (near == Near::Glance && self.mode == Mode::Glance) {
            return;
        }
        if !lit {
            out.push(Effect::WakeDisplay);
            self.lighting = Some(now + LIGHTING);
        }
        self.last_input = now;
        if near == Near::Glance {
            self.go(Mode::Glance, out);
        } else {
            logf!("ui: someone close: waking");
            self.wake(out);
        }
    }

    /// Where the cards go, left alone: the glance, if Home Assistant shows
    /// one, until nlclient puts the display out (as it would its Farsight),
    /// rather than black on a lit display; else rest.
    fn left_alone(&self) -> Mode {
        if self.cards.far() == Far::Glance && (self.holds_screen() || self.kept_on) {
            Mode::Glance
        } else {
            Mode::Home
        }
    }

    /// Home Assistant keeps the screen on, or leaves it as usual. Kept on,
    /// what shows follows the choice for across the room: the glance stays;
    /// what waking shows stays, its time-out off; nothing goes black, the
    /// backlight off. Turned on over black, it shows as being seen would.
    pub fn keep_on(&mut self, on: bool, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        if on == self.kept_on {
            return;
        }
        self.kept_on = on;
        // Either way, what shows times out afresh from now.
        self.last_input = now;
        if on {
            self.show_kept(now, lit, out);
        }
    }

    /// Kept on, at rest: what Home Assistant chose for across the room
    /// shows, as being seen would; black, the backlight off, for nothing. As
    /// it's turned on, and whenever the screen comes to rest while it's on
    /// (the cards ready after a restart, the Nest's own screens left).
    fn show_kept(&mut self, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        if self.mode != Mode::Home || self.turn != 0 {
            return;
        }
        let far = self.cards.far();
        if far == Far::Dark {
            self.kept_dark = lit;
            return;
        }
        if !lit {
            out.push(Effect::WakeDisplay);
            self.lighting = Some(now + LIGHTING);
        }
        match far {
            Far::Glance => self.go(Mode::Glance, out),
            _ => self.wake(out),
        }
    }

    /// Whether nlclient's screen patch lets the display rest held.
    pub fn set_rests(&mut self, rests: bool, out: &mut Vec<Effect>) {
        self.rests = rests;
        self.dirty = true;
        self.sync(out);
    }

    /// The Nest shows one of its alerts (its log said so): its screen and
    /// ring until it's done, as Nest's own dial is.
    pub fn nest_alert(&mut self, now: Instant, out: &mut Vec<Effect>) {
        if matches!(self.mode, Mode::Idle | Mode::Native) {
            return;
        }
        logf!("ui: the Nest shows an alert: its screen");
        self.alert = None;
        self.alert_until = None;
        self.settings_open = false;
        self.last_input = now;
        self.go(Mode::Native, out);
        out.push(Effect::WakeDisplay);
    }

    /// Where the cards are as the ring turns: the card's place in the deck,
    /// plus how far the turn has gone towards the next (-1..1). None off
    /// the cards.
    pub fn position(&self) -> Option<f32> {
        let partial = self.turn as f32 / CARD_STEP as f32;
        match self.mode {
            Mode::Home if self.turn == 0 && self.holds_screen() => None,
            Mode::Home => Some(self.place(Slot::Thermostat) as f32 + partial),
            Mode::Chooser(index) => Some(index as f32 + partial),
            _ => None,
        }
    }

    /// Moves to `mode`.
    fn go(&mut self, mode: Mode, out: &mut Vec<Effect>) {
        if let Some(command) = self.pending.take() {
            self.sent_target(&command);
            out.push(Effect::Send(command));
        }
        if !matches!(mode, Mode::Home | Mode::Chooser(_)) {
            self.turn = 0;
        }
        if mode != Mode::Home {
            self.kept_dark = false;
        }
        if matches!(mode, Mode::Chooser(_) | Mode::Home | Mode::Glance | Mode::Idle) {
            self.settings_unlocked = false;
        }
        self.mode = mode;
        self.dirty = true;
        self.sync(out);
    }

    /// Whether going to `mode` asks for the Settings PIN first: Settings
    /// and the Nest's own dial, with a PIN set and not yet entered.
    fn asks_pin(&self, mode: &Mode) -> bool {
        matches!(mode, Mode::Settings { .. } | Mode::Native)
            && self.cards.settings_lock().is_some() && !self.settings_unlocked
    }

    /// Goes to `mode`, through the Settings PIN's pad if it asks for one.
    fn go_unlocked(&mut self, mode: Mode, out: &mut Vec<Effect>) {
        if self.asks_pin(&mode) {
            self.settings_note = None;
            self.go(Mode::SettingsPad { at: PAD_START, entered: Code::default(), then: Box::new(mode) }, out);
        } else {
            self.go(mode, out);
        }
    }

    /// Whether the Settings PIN is locked out at `now`.
    pub fn settings_locked(&self, now: Instant) -> bool {
        self.settings_locked.is_some_and(|until| now < until)
    }

    /// A digit pressed on the Settings PIN's pad: with all of them, on to
    /// what it guards, or one more wrong try.
    fn settings_digit(&mut self, digit: char, then: Mode, mut entered: Code, at: u8, out: &mut Vec<Effect>) {
        let Some(lock) = self.cards.settings_lock().cloned() else {
            return self.go(then, out);
        };
        entered.0.push(digit);
        self.settings_note = None;
        if entered.0.len() < lock.length as usize {
            self.mode = Mode::SettingsPad { at, entered, then: Box::new(then) };
            return;
        }
        if lock.accepts(&entered.0) {
            logf!("ui: the Settings PIN entered");
            (self.settings_unlocked, self.settings_tries) = (true, 0);
            return self.go(then, out);
        }
        self.settings_tries += 1;
        let left = SETTINGS_TRIES.saturating_sub(self.settings_tries);
        logf!("ui: a wrong Settings PIN, {left} tries left");
        if left == 0 {
            self.settings_tries = 0;
            self.settings_locked = Some(self.last_input + SETTINGS_LOCKOUT);
        } else {
            self.settings_note = Some(if left == 1 { tr!("alarm.note_rejected_one_try").to_owned() }
                                      else { tr!("alarm.note_rejected_tries", tries = left) });
        }
        self.mode = Mode::SettingsPad { at, entered: Code::default(), then: Box::new(then) };
    }

    /// Whether the display's backlight should be off: lit for someone
    /// across the room, kept dark as asked, and still nothing to show. A
    /// black screen with the backlight on visibly glows; off, it's dark.
    pub fn backlight_off(&self) -> bool {
        self.kept_dark && self.mode == Mode::Home
    }

    /// Hands the display and the ring over as what the UI shows now needs.
    fn sync(&mut self, out: &mut Vec<Effect>) {
        let (own, hold) = (self.owns(), self.mode.holding() || self.waking_turn);
        if own != self.owned || hold != self.held {
            logf!("ui: {} the ring, {} the display", if hold { "holds" } else { "leaves nlclient" },
                  if own { "owns" } else { "nlclient has" });
        }
        if own != self.owned {
            out.push(Effect::Own(own));
            if own {
                self.last_keep = None;
            }
        }
        if hold != self.held {
            out.push(Effect::Hold(hold));
        }
        (self.owned, self.held) = (own, hold);
    }

    pub fn input(&mut self, input: Input, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        let pause = now.duration_since(self.last_input);
        self.last_input = now;
        if self.waking_turn {
            if matches!(input, Input::Turn(_)) && pause < GESTURE {
                return;
            }
            self.waking_turn = false;
            self.sync(out);
        }
        // A hand on it: whatever it does shows, lit; Home Assistant's new
        // choice waits for the next wake, and the hand takes over a journey.
        self.wake_moved = false;
        self.journey = None;
        let was_dark = self.kept_dark;
        self.kept_dark = false;
        match (&self.mode, input) {
            (Mode::Idle, _) => return,
            // A notification: a press answers it, a long press puts it away.
            (Mode::Alert { id, .. }, Input::Press) => {
                let id = id.clone();
                out.push(Effect::Click);
                self.end_alert(Some(Command::AlertPressed(id)), now, out);
                return;
            }
            (Mode::Alert { id, .. }, Input::LongPress) => {
                let id = id.clone();
                out.push(Effect::Click);
                self.end_alert(Some(Command::AlertDismissed(id)), now, out);
                return;
            }
            (Mode::Alert { .. }, _) => return,
            // A touch on the glance: what waking shows.
            (Mode::Glance, Input::Turn(_) | Input::Press | Input::LongPress) => {
                self.wake_by(input, out);
                return;
            }
            // The thermostat opened: nlclient has the ring; its menu's Back,
            // or a long press, brings the cards back.
            (Mode::Native, Input::LongPress) => {
                out.push(Effect::Click);
                let back = if std::mem::take(&mut self.settings_open) { self.settings_at(Setting::More) } else { Mode::Chooser(self.place(Slot::Thermostat)) };
                self.go(back, out);
                return;
            }
            (Mode::Native, Input::NativeBack) => {
                self.go(Mode::Chooser(self.place(Slot::Thermostat)), out);
                return;
            }
            (Mode::Native, Input::SettingsDone) => {
                self.settings_open = false;
                let back = self.settings_at(Setting::More);
                self.go(back, out);
                return;
            }
            (_, Input::SettingsDone) => return,
            (_, Input::NativeBack) => return,
            (Mode::Native, _) => return,
            (Mode::Home, _) if !lit || was_dark => {
                // Dark: the turn or press wakes the display, onto what
                // Home Assistant chose.
                if !lit {
                    out.push(Effect::WakeDisplay);
                    self.lighting = Some(now + LIGHTING);
                }
                self.wake_by(input, out);
                return;
            }
            _ => {}
        }
        self.hint = false;
        match input {
            Input::Press => self.press(out),
            Input::LongPress => self.back(out),
            Input::NativeBack | Input::SettingsDone => {}
            Input::Turn(0) => {}
            Input::Turn(value) => {
                if pause > GESTURE && self.movement != 0 {
                    logf!("ui: turned {} counts", self.movement);
                    self.movement = 0;
                }
                // A slow turn keeps what it has, until it stops or reverses;
                // between cards, which follow the hand, it runs on both ways.
                let cards = matches!(self.mode, Mode::Home | Mode::Chooser(_));
                let reversed = self.turn != 0 && value.signum() != self.turn.signum();
                if pause > TURN_KEPT || (reversed && !cards) {
                    self.turn = 0;
                }
                self.turn += value;
                if cards {
                    // At an end the cards give a little, then spring back.
                    let at = if let Mode::Chooser(index) = self.mode { index } else { self.place(Slot::Thermostat) };
                    if at == 0 {
                        self.turn = self.turn.max(-END_GIVE);
                    }
                    if at + 1 == self.deck().len() {
                        self.turn = self.turn.min(END_GIVE);
                    }
                }
                self.movement += value;
                if matches!(self.mode, Mode::Volume { .. }) {
                    self.volume_at = Some(now);
                }
                if matches!(self.mode, Mode::Dial { of: Dial::Nest, .. }) && self.asked() {
                    // Home Assistant decides when to heat: nothing to set here.
                    self.turn = 0;
                    return;
                }
                if let Mode::Dial { of, target } = self.mode {
                    if self.climate(of).is_some_and(|c| c.mode == "off") {
                        // Nothing to set while it's off: a turn meant as one
                        // asks for a mode, as the Nest does.
                        if self.turn.abs() < PROMPT_TURN {
                            return;
                        }
                        self.turn = 0;
                        out.push(Effect::Click);
                        self.mode = Mode::Prompt { of, target, selected: PROMPT_ON };
                        self.dirty = true;
                        self.sync(out);
                        return;
                    }
                }
                if let Mode::Dial { of, target } = self.mode {
                    self.set_at = Some(now);
                    self.turn_thermostat(of, target, out);
                    self.dirty = true;
                    self.sync(out);
                    return;
                }
                let step = match self.mode {
                    Mode::Home | Mode::Chooser(_) => CARD_STEP,
                    Mode::Menu { .. } => MENU_STEP,
                    Mode::LightList { .. } | Mode::OptionList { .. } | Mode::DialList { .. } | Mode::Members { .. }
                    | Mode::Sources { .. } | Mode::FanList { .. } | Mode::Settings { .. } | Mode::ThemePick { .. } | Mode::Prompt { .. }
                    | Mode::AlarmPad { .. } | Mode::SettingsPad { .. } | Mode::AlarmModes { .. } | Mode::FocusView { .. } => ROW_STEP,
                    Mode::Dial { .. } | Mode::SettingSet { .. } => CLIMATE_STEP,
                    _ => VALUE_STEP,
                };
                let steps = self.turn / step;
                if steps != 0 && step == MENU_STEP {
                    self.turn = 0;
                    if self.menu_stepped.is_some_and(|at| now.duration_since(at) < MENU_EVERY) {
                        return;
                    }
                    self.menu_stepped = Some(now);
                    self.turned(steps.signum(), out);
                } else if steps != 0 {
                    self.turn -= steps * step;
                    self.turned(steps, out);
                }
                self.dirty = true;
                self.sync(out);
            }
        }
    }

    /// Home Assistant asks for the display: lit, if it isn't, and on what
    /// it wakes to, unless something already shows.
    pub fn wake_up(&mut self, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        if self.mode == Mode::Idle {
            return;
        }
        if !lit {
            out.push(Effect::WakeDisplay);
            self.lighting = Some(now + LIGHTING);
        }
        if self.mode == Mode::Home {
            self.last_input = now;
            self.wake(out);
        }
    }

    /// What waking shows changed: an untouched screen of the cards moves to
    /// it, as waking would show it. The glance, black and nlclient's own
    /// screens stay (the next wake shows it), as do alerts and an alarm
    /// that needs whoever's there.
    fn follow_wake(&mut self, now: Instant, out: &mut Vec<Effect>) {
        self.wake_moved = false;
        if matches!(self.mode, Mode::Idle | Mode::Native | Mode::Home | Mode::Glance | Mode::Alert { .. })
            || self.alarm_urgent() || (matches!(self.mode, Mode::Chooser(_)) && self.turn != 0) {
            return;
        }
        let shows = match self.wake_to() {
            Wake::Card(slot) => self.mode.card_slot() == Some(Slot::Card(slot))
                || self.mode == Mode::Chooser(self.place(Slot::Card(slot))),
            Wake::Thermostat => matches!(self.mode, Mode::Dial { of: Dial::Nest, .. }),
            Wake::Chooser => matches!(self.mode, Mode::Chooser(_)),
        };
        if shows {
            return;
        }
        logf!("ui: Home Assistant's wake changed: following it");
        self.last_input = now;
        if !matches!(self.mode, Mode::Chooser(_)) {
            // Out to the cards, on the card this was.
            let from = match &self.mode {
                Mode::Dial { of: Dial::Nest, .. } => Slot::Thermostat,
                mode => mode.card_slot().unwrap_or(Slot::Thermostat),
            };
            self.go(Mode::Chooser(self.place(from)), out);
        }
        self.journey = Some((0, now));
    }

    /// The journey's next step, once the last has shown long enough and
    /// the cards rest: across to the card waking shows, then into it as a
    /// press would (zooming in). Anything else showing ends it.
    fn journey_step(&mut self, now: Instant, out: &mut Vec<Effect>) {
        let Some((stage, at)) = self.journey else { return };
        if !matches!(self.mode, Mode::Chooser(_)) || self.alarm_urgent() {
            self.journey = None;
            return;
        }
        if now.duration_since(at) < JOURNEY_STEP || !self.cards_settled {
            return;
        }
        self.last_input = now;
        let target = self.landing();
        if stage == 0 && self.mode != Mode::Chooser(target) {
            self.journey = Some((1, now));
            self.go(Mode::Chooser(target), out);
            return;
        }
        self.journey = None;
        self.show_wake(out);
    }

    /// The display lit: what Home Assistant chose shows, as it lights.
    /// Wakes for a hand on the ring. A turn that opens something it would
    /// change (a dial, a dimmer, the Nest's own dial) stops there until the
    /// hand pauses; onto the cards, the turn carries on through them.
    fn wake_by(&mut self, input: Input, out: &mut Vec<Effect>) {
        self.waking_turn = matches!(input, Input::Turn(_));
        self.wake(out);
        if matches!(self.mode, Mode::Chooser(_) | Mode::Home) {
            self.waking_turn = false;
        }
    }

    /// Whether the turn that woke the display still goes on, and moves
    /// nothing until the hand pauses (wake_by).
    pub fn waking_turn(&self) -> bool {
        self.waking_turn
    }

    /// The place in the deck of the card waking shows, or shows first.
    pub fn landing(&self) -> usize {
        match self.wake_to() {
            Wake::Card(slot) => self.place(Slot::Card(slot)),
            Wake::Thermostat | Wake::Chooser => self.place(Slot::Thermostat),
        }
    }

    fn wake(&mut self, out: &mut Vec<Effect>) {
        self.woke = true;
        self.show_wake(out);
    }

    /// What waking shows, from wherever the screen is.
    fn show_wake(&mut self, out: &mut Vec<Effect>) {
        match self.wake_to() {
            Wake::Chooser => {
                self.hint = true;
                self.go(Mode::Chooser(self.place(Slot::Thermostat)), out);
            }
            Wake::Thermostat if self.thermostat_card() => {
                let mode = self.thermostat();
                if self.asks_pin(&mode) {
                    // The Nest's own dial is a press from its menus.
                    self.hint = true;
                    self.go(Mode::Chooser(self.place(Slot::Thermostat)), out);
                } else {
                    self.go(mode, out);
                }
            }
            Wake::Thermostat => {
                self.hint = true;
                self.go(Mode::Chooser(0), out);
            }
            // A scene or a camera isn't opened: that would run it.
            Wake::Card(slot) if matches!(self.card(slot), Some(Card::Action(_) | Card::Camera(_) | Card::Alarm(_))) => {
                self.go(Mode::Chooser(self.place(Slot::Card(slot))), out);
            }
            Wake::Card(slot) => self.open(self.place(Slot::Card(slot)), out),
        }
    }

    /// A notification from Home Assistant: over whatever shows, the display
    /// woken for it, with a chime; one already showing gives way to it.
    pub fn show_alert(&mut self, alert: Alert, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        if self.mode == Mode::Idle || self.alarm_urgent() {
            return;
        }
        if alert.dismiss {
            if matches!(&self.mode, Mode::Alert { id, .. } if *id == alert.id) {
                self.end_alert(None, now, out);
            }
            return;
        }
        if !lit {
            out.push(Effect::WakeDisplay);
            self.lighting = Some(now + LIGHTING);
        }
        match alert.sound.unwrap_or(self.cards.alert_sound()) {
            Sound::Chime => out.push(Effect::Chime),
            Sound::Click => out.push(Effect::Click),
            Sound::None => {}
        }
        let back = match self.mode.clone() {
            Mode::Alert { back, .. } => back,
            Mode::Native | Mode::Home => Box::new(Mode::Home),
            mode => Box::new(mode),
        };
        self.alert_until = Some(now + Duration::from_secs_f64(alert.timeout.clamp(3.0, 3600.0)));
        self.last_input = now;
        let id = alert.id.clone();
        self.alert = Some(alert);
        self.go(Mode::Alert { id, back }, out);
    }

    /// The glance showing: one being tried, else Home Assistant's.
    pub fn glance(&self) -> Option<&Glance> {
        self.trial.as_ref().map(|(glance, _)| glance).or(self.cards.glance.as_ref())
    }

    /// Shows `glance` for a while (TRY_SHOWN), lit if it isn't, as the
    /// panel tries it on the real screen; None ends it. Not over a
    /// notification, an alarm or Nest's own screens.
    pub fn try_glance(&mut self, glance: Option<Glance>, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        let Some(glance) = glance else {
            if self.trial.take().is_some() && self.mode == Mode::Glance {
                self.dirty = true;
                let back = self.left_alone();
                self.go(back, out);
            }
            return;
        };
        if matches!(self.mode, Mode::Idle | Mode::Native | Mode::Alert { .. }) || self.alarm_urgent() {
            return;
        }
        if !lit {
            out.push(Effect::WakeDisplay);
            self.lighting = Some(now + LIGHTING);
        }
        self.trial = Some((glance, now + TRY_SHOWN));
        self.last_input = now;
        self.dirty = true;
        self.go(Mode::Glance, out);
    }

    /// The notification goes, saying why (`said`: pressed or dismissed; None
    /// when Home Assistant took it back), and what it covered shows again.
    /// The notification gone: what it covered shows again, as it was, its
    /// time-out starting afresh (the notification's own time isn't its).
    fn end_alert(&mut self, said: Option<Command>, now: Instant, out: &mut Vec<Effect>) {
        let Mode::Alert { back, .. } = self.mode.clone() else { return };
        if let Some(command) = said {
            out.push(Effect::Send(command));
        }
        self.alert = None;
        self.alert_until = None;
        self.last_input = now;
        self.go(*back, out);
    }

    fn turned(&mut self, steps: i32, out: &mut Vec<Effect>) {
        let deck = self.deck().len() as i32;
        if let Mode::Home | Mode::Chooser(_) = self.mode {
            // The cards stop at either end, as Nest settings do.
            let from = if let Mode::Chooser(index) = self.mode { index } else { self.place(Slot::Thermostat) } as i32;
            let index = (from + steps).clamp(0, deck - 1);
            if index != from {
                out.push(Effect::Click);
                self.go(Mode::Chooser(index as usize), out);
            }
            return;
        }
        // Nothing to turn: a switch has no dimmer (but turns off left and
        // on right, if Home Assistant says so), and the colour dial stops at
        // either end, as the white one does.
        match self.mode {
            Mode::LightDim { slot, light, on, value } => {
                let Some(Card::Lights(card)) = self.card(slot) else { return };
                let dim_off = self.cards.dim_off();
                if !card.lights[light].dimmable {
                    if dim_off && (steps < 0) == on {
                        out.push(if on { Effect::ClickLow } else { Effect::Click });
                        self.switch_light(slot, light, !on, out);
                        self.mode = Mode::LightDim { slot, light, on: !on, value };
                    }
                    return;
                }
                if !on && steps < 0 {
                    // Off already: turning on down leaves it off (it would
                    // come back on at the lowest, and go off again).
                    return;
                }
                let start = if on { value as i32 } else { 0 };
                let ring = card.lights[light].brightness_ring();
                // Its lowest: under a limit that gives way, the lowest it goes at all.
                let low = if ring.pushes(-1) { ring.whole[0] } else { ring.ends[0] };
                if dim_off && on && steps < 0 && start + steps < low {
                    // Past the lowest: it holds there for a moment, then
                    // turning on down turns it off.
                    let now = self.last_input;
                    match self.floor {
                        Some((s, l, at)) if (s, l) == (slot, light) && start <= low => {
                            if now.duration_since(at) >= DETENT {
                                self.floor = None;
                                self.pending = None;
                                out.push(Effect::ClickLow);
                                self.switch_light(slot, light, false, out);
                                self.mode = Mode::LightDim { slot, light, on: false, value: 1 };
                            }
                            return;
                        }
                        _ => self.floor = Some((slot, light, now)),
                    }
                } else if !(on && start <= low && steps < 0) {
                    self.floor = None;
                }
                if !(dim_off && on && steps < 0) && stepped(start, steps, &ring) == Step::Stop {
                    // At an end, or past one that holds and turned on out: nothing.
                    return;
                }
            }
            Mode::LightWarmth { slot, light, value } => {
                let Some(Card::Lights(card)) = self.card(slot) else { return };
                if stepped(value as i32, steps * KELVIN_STEP, &card.lights[light].kelvin_ring()) == Step::Stop {
                    return;
                }
            }
            Mode::Volume { slot, value } => {
                let Some(Card::Media(card)) = self.card(slot) else { return };
                if stepped(value as i32, steps, &card.volume_ring()) == Step::Stop {
                    return;
                }
            }
            Mode::CoverSet { slot, value } => {
                let Some(Card::Cover(card)) = self.card(slot) else { return };
                if card.positionable && stepped(value as i32, steps, &card.position_ring()) == Step::Stop {
                    return;
                }
            }
            Mode::FanSet { slot, on, value } => {
                self.turn_fan(slot, on, value, steps, out);
                return;
            }
            Mode::LightHue { value, .. } if (steps < 0 && value == 0) || (steps > 0 && value >= HUE_MAX) => return,
            // A code pad stops at either end; locked, or waiting, it doesn't turn.
            Mode::AlarmPad { slot, at, .. } => {
                let last = self.pad_positions(slot) as i32 - 1;
                let to = (at as i32 + steps).clamp(0, last);
                if to == at as i32 || self.alarm_wait.is_some() || self.locked(self.last_input) {
                    return;
                }
            }
            Mode::SettingsPad { at, .. } => {
                let to = (at as i32 + steps).clamp(0, DIGITS.len() as i32 - 1);
                if to == at as i32 || self.settings_locked(self.last_input) {
                    return;
                }
            }
            Mode::AlarmModes { slot, selected } => {
                let last = self.alarm(slot).map_or(1, |card| alarm_options(card).len()) as i32 - 1;
                if (selected as i32 + steps).clamp(0, last) == selected as i32 || self.alarm_wait.is_some() {
                    return;
                }
            }
            // A face open: the ring does nothing (it has no value to set).
            Mode::AlarmView { .. } | Mode::AlarmOpen { .. } | Mode::ActionView { .. } | Mode::FaceView { .. } => return,
            // The Focus card: the length to start, or a minute a step on or
            // off a block; nothing while busy or waiting.
            Mode::FocusView { .. } => {
                let (plan, unix, was) = (self.plan(), self.unix(self.last_input), self.focus.leads());
                if self.focus.turn(&plan, steps, unix) {
                    out.push(Effect::Click);
                    self.focus_changed(was, None, out);
                }
                return;
            }
            _ => {}
        }
        out.push(Effect::Click);
        match self.mode.clone() {
            Mode::Home | Mode::Chooser(_) => {}
            Mode::LightList { slot, selected } => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    let rows = card.lights.len() as i32 + 1;
                    let selected = (selected as i32 + steps).clamp(0, rows - 1) as usize;
                    self.mode = Mode::LightList { slot, selected };
                }
            }
            Mode::LightDim { slot, light, on, value } => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    let start = if on { value as i32 } else { 0 };
                    let (ring, id) = (card.lights[light].brightness_ring(), card.lights[light].id.clone());
                    // Off, it comes on within its limits.
                    let next = if on { self.ring_turn(start, steps, ring) } else { Some(steps.clamp(ring.ends[0], ring.ends[1])) };
                    // Held at its lowest (on to off): where it is.
                    let value = next.unwrap_or(start.max(1)) as u8;
                    if next.is_some() || self.push.is_none() {
                        self.pending = Some(Command::Brightness(id, value));
                    }
                    self.mode = Mode::LightDim { slot, light, on: true, value };
                }
            }
            Mode::LightWarmth { slot, light, value } => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    let (ring, id) = (card.lights[light].kelvin_ring(), card.lights[light].id.clone());
                    if let Some(value) = self.ring_turn(value as i32, steps * KELVIN_STEP, ring) {
                        self.pending = Some(Command::Kelvin(id, value as u16));
                        self.mode = Mode::LightWarmth { slot, light, value: value as u16 };
                    }
                }
            }
            Mode::LightHue { slot, light, value } => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    let value = (value as i32 + steps * HUE_STEP).clamp(0, HUE_MAX as i32) as u16;
                    self.pending = Some(Command::Hue(card.lights[light].id.clone(), value));
                    self.mode = Mode::LightHue { slot, light, value };
                }
            }
            Mode::DialList { of, list, selected } => {
                let rows = self.choices(of, list).0.len() as i32 + 1;
                let selected = (selected as i32 + steps).clamp(0, rows - 1) as usize;
                self.mode = Mode::DialList { of, list, selected };
            }
            Mode::Volume { slot, value } => {
                if let Some(Card::Media(card)) = self.card(slot) {
                    let (ring, id) = (card.volume_ring(), card.id.clone());
                    if let Some(value) = self.ring_turn(value as i32, steps, ring) {
                        self.pending = Some(Command::Volume(id, value as u8));
                        self.mode = Mode::Volume { slot, value: value as u8 };
                    }
                }
            }
            Mode::OptionList { slot, selected } => {
                if let Some(Card::Options(card)) = self.card(slot) {
                    let selected = (selected as i32 + steps).clamp(0, card.options.len() as i32) as usize;
                    self.mode = Mode::OptionList { slot, selected };
                }
            }
            Mode::Members { slot, selected } => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    let selected = (selected as i32 + steps).clamp(0, card.members.len() as i32) as usize;
                    self.mode = Mode::Members { slot, selected };
                }
            }
            Mode::Sources { slot, selected } => {
                if let Some(Card::Media(card)) = self.card(slot) {
                    let selected = (selected as i32 + steps).clamp(0, card.sources.len() as i32) as usize;
                    self.mode = Mode::Sources { slot, selected };
                }
            }
            Mode::FanList { slot, selected } => {
                if let Some(Card::Fan(card)) = self.card(slot) {
                    let selected = (selected as i32 + steps).clamp(0, card.presets.len() as i32) as usize;
                    self.mode = Mode::FanList { slot, selected };
                }
            }
            Mode::FanSet { .. } => {}
            Mode::CoverSet { slot, value } => {
                if let Some(Card::Cover(card)) = self.card(slot) {
                    if card.positionable {
                        let (ring, id) = (card.position_ring(), card.id.clone());
                        if let Some(value) = self.ring_turn(value as i32, steps, ring) {
                            self.pending = Some(Command::Position(id, value as u8));
                            self.mode = Mode::CoverSet { slot, value: value as u8 };
                        }
                    }
                }
            }
            Mode::Menu { view, actions, selected } => {
                let selected = (selected as i32 + steps).clamp(0, actions.len() as i32 - 1) as usize;
                self.mode = Mode::Menu { view, actions, selected };
            }
            Mode::Dial { .. } => {}
            Mode::Prompt { of, target, selected } => {
                let selected = (selected as i32 + steps).clamp(PROMPT_ON as i32, PROMPT_CANCEL as i32) as usize;
                self.mode = Mode::Prompt { of, target, selected };
            }
            Mode::Settings { selected } => {
                let rows = self.settings().len() as i32;
                self.mode = Mode::Settings { selected: (selected as i32 + steps).clamp(0, rows - 1) as usize };
            }
            Mode::ThemePick { .. } => self.mode = Mode::ThemePick { fledge: steps > 0 },
            Mode::SettingSet { setting, value } => {
                let fahrenheit = self.nest.as_ref().is_some_and(|n| n.fahrenheit);
                if let Some((low, high, step)) = setting.range(fahrenheit) {
                    self.mode = Mode::SettingSet { setting, value: (value + steps as f64 * step).clamp(low, high) };
                }
            }
            Mode::AlarmPad { slot, arm, at, entered } => {
                let last = self.pad_positions(slot) as i32 - 1;
                let at = (at as i32 + steps).clamp(0, last) as u8;
                self.mode = Mode::AlarmPad { slot, arm, at, entered };
            }
            Mode::SettingsPad { at, entered, then } => {
                let at = (at as i32 + steps).clamp(0, DIGITS.len() as i32 - 1) as u8;
                self.mode = Mode::SettingsPad { at, entered, then };
            }
            Mode::AlarmModes { slot, selected } => {
                let last = self.alarm(slot).map_or(1, |card| alarm_options(card).len()) as i32 - 1;
                self.mode = Mode::AlarmModes { slot, selected: (selected as i32 + steps).clamp(0, last) as usize };
            }
            Mode::Idle | Mode::Native | Mode::Alert { .. } | Mode::Camera { .. } | Mode::Glance
            | Mode::AlarmView { .. } | Mode::AlarmOpen { .. } | Mode::ActionView { .. } | Mode::FaceView { .. }
            | Mode::FocusView { .. } => {}
        }
        self.dirty = true;
    }

    /// Opens the card at `index` in the deck: the thermostat hands nlclient
    /// the ring, Nest settings opens nlclient's menu, a device its controls.
    fn open(&mut self, index: usize, out: &mut Vec<Effect>) {
        match self.deck().get(index) {
            Some(Slot::Thermostat) => {
                let mode = self.thermostat();
                self.go_unlocked(mode, out);
            }
            Some(Slot::Settings) => self.go_unlocked(Mode::Settings { selected: 0 }, out),
            Some(&Slot::Card(slot)) => {
                let mode = match self.card(slot) {
                    // One light (or switch): its own screen. A switch's has no
                    // dimmer: held, it switches; pressed, its menu.
                    Some(Card::Lights(card)) if card.lights.len() == 1 => {
                        let light = &card.lights[0];
                        Mode::LightDim { slot, light: 0, on: light.on, value: light.brightness.unwrap_or(100) }
                    }
                    Some(Card::Lights(_)) => Mode::LightList { slot, selected: 0 },
                    Some(Card::Climate(_)) => self.dial_at(Dial::Card(slot)),
                    Some(Card::Media(card)) => {
                        let [low, high] = card.volume_ends();
                        Mode::Volume { slot, value: card.volume.unwrap_or(30.clamp(low, high)) }
                    }
                    // A scene, script or button: its own screen, to run from.
                    Some(Card::Action(_)) => Mode::ActionView { slot },
                    Some(Card::Camera(card)) => {
                        // Full screen, with a fresh picture on its way.
                        out.push(Effect::Send(Command::Snapshot(card.id.clone())));
                        self.pictured = Some(self.last_input);
                        Mode::Camera { slot }
                    }
                    Some(Card::Options(card)) => {
                        let at = card.current.as_ref().and_then(|c| card.options.iter().position(|o| o == c));
                        Mode::OptionList { slot, selected: at.unwrap_or(0) }
                    }
                    Some(Card::Cover(card)) => {
                        let open = if card.state == "open" { 100 } else { 0 };
                        Mode::CoverSet { slot, value: card.position.unwrap_or(open) }
                    }
                    Some(Card::Fan(card)) => Mode::FanSet { slot, on: card.on, value: card.percentage.unwrap_or(0) },
                    Some(Card::Alarm(_)) => Mode::AlarmView { slot },
                    // A glance face: full screen, to look at.
                    Some(Card::Face(_)) => Mode::FaceView { slot },
                    Some(Card::Focus(_)) => Mode::FocusView { slot },
                    Some(Card::Unknown) | None => return,
                };
                self.go(mode, out);
            }
            None => {}
        }
    }

    fn press(&mut self, out: &mut Vec<Effect>) {
        out.push(Effect::Click);
        // What the ring had turned is spent: it doesn't carry on past a press.
        self.turn = 0;
        match self.mode.clone() {
            // Lit by something else, the thermostat showing: open it.
            Mode::Home => {
                let mode = self.thermostat();
                self.go(mode, out);
            }
            Mode::Chooser(index) => self.open(index, out),
            Mode::LightList { slot, selected } => {
                let Some(Card::Lights(card)) = self.card(slot) else { return };
                match card.lights.get(selected).cloned() {
                    None => self.go(Mode::Chooser(self.place(Slot::Card(slot))), out),
                    Some(light) if light.dimmable => {
                        self.mode = Mode::LightDim { slot, light: selected, on: light.on,
                                                     value: light.brightness.unwrap_or(100) };
                    }
                    Some(light) => self.switch_light(slot, selected, !light.on, out),
                }
            }
            view @ Mode::LightDim { slot, light, on, .. } => {
                let mut actions = vec![Action::Back, Action::Switch(!on)];
                if let Some(Card::Lights(card)) = self.card(slot) {
                    if card.lights[light].kelvins.is_some() {
                        actions.push(Action::Warmth);
                    }
                    if card.lights[light].hues {
                        actions.push(Action::Colour);
                    }
                    if !card.members.is_empty() {
                        actions.push(Action::Members);
                    }
                }
                self.mode = Mode::Menu { view: Box::new(view), actions, selected: 0 };
            }
            Mode::LightWarmth { slot, light, .. } | Mode::LightHue { slot, light, .. } => {
                // Done: back to its dimmer.
                self.mode = self.dimmer(slot, light);
            }
            view @ Mode::Volume { slot, .. } => {
                let playing = matches!(self.card(slot), Some(Card::Media(m)) if m.state == "playing");
                let mut actions = vec![Action::Back, Action::Play(!playing), Action::Previous, Action::Next];
                if matches!(self.card(slot), Some(Card::Media(m)) if !m.sources.is_empty()) {
                    actions.push(Action::Source);
                }
                self.mode = Mode::Menu { view: Box::new(view), actions, selected: 0 };
            }
            view @ Mode::Dial { of, .. } => {
                // Its target goes now; then its menu: its modes, fan
                // speeds, presets and swings, where it has them, each a
                // list, and this thermostat's own extras.
                if let Some(command) = self.pending.take() {
                    self.sent_target(&command);
                    out.push(Effect::Send(command));
                }
                let mut actions = vec![Action::Back];
                // While Home Assistant decides when to heat, the thermostat's
                // own modes and presets aren't the household's to change.
                let asked = of == Dial::Nest && self.asked();
                if let Some(card) = self.climate(of).filter(|_| !asked) {
                    actions.extend(ClimateChoice::ALL.into_iter().filter(|c| card.offers(*c)).map(Action::Choose));
                }
                if let (Dial::Nest, Some(nest)) = (of, &self.nest) {
                    if nest.hot_water {
                        actions.push(Action::Choose(ClimateChoice::HotWater));
                    }
                    actions.push(Action::NestDial);
                }
                if actions.len() == 1 {
                    // Nothing to choose: done.
                    self.go(Mode::Chooser(self.place(of.slot())), out);
                } else {
                    self.mode = Mode::Menu { view: Box::new(view), actions, selected: 0 };
                }
            }
            Mode::Camera { slot } => self.go(Mode::Chooser(self.place(Slot::Card(slot))), out),
            Mode::OptionList { slot, selected } => {
                if let Some(Card::Options(card)) = self.cards.cards.get_mut(slot) {
                    if let Some(option) = card.options.get(selected).cloned() {
                        out.push(Effect::Send(Command::Select(card.id.clone(), option.clone())));
                        card.current = Some(option);
                    }
                }
                self.go(Mode::Chooser(self.place(Slot::Card(slot))), out);
            }
            Mode::Sources { slot, selected } => {
                // Chosen (or Back): back to its screen, the source on it.
                if let Some(Card::Media(card)) = self.cards.cards.get_mut(slot) {
                    if let Some(source) = card.sources.get(selected).cloned() {
                        out.push(Effect::Send(Command::Source(card.id.clone(), source.clone())));
                        card.source = Some(source);
                    }
                }
                if let Some(Card::Media(card)) = self.card(slot) {
                    let [low, high] = card.volume_ends();
                    self.mode = Mode::Volume { slot, value: card.volume.unwrap_or(30.clamp(low, high)) };
                }
            }
            Mode::DialList { of, list, selected } => {
                if let Some(choice) = self.choices(of, list).0.get(selected).cloned() {
                    self.choose(of, list, &choice, out);
                }
                // Back to its dial, the choice on it.
                self.mode = self.dial_at(of);
            }
            Mode::Members { slot, selected } => {
                let member = match self.cards.cards.get_mut(slot) {
                    Some(Card::Lights(card)) => card.members.get_mut(selected),
                    _ => None,
                };
                match member {
                    Some(light) => {
                        light.on = !light.on;
                        let id = light.id.clone();
                        out.push(Effect::Send(if light.on { Command::On(id) } else { Command::Off(id) }));
                    }
                    None => self.mode = self.dimmer(slot, 0),
                }
            }
            view @ Mode::CoverSet { .. } => {
                self.mode = Mode::Menu { view: Box::new(view), actions: vec![Action::Back, Action::Open, Action::Close], selected: 0 };
            }
            view @ Mode::FanSet { slot, on, .. } => {
                let mut actions = vec![Action::Back, Action::Switch(!on)];
                if let Some(Card::Fan(card)) = self.card(slot) {
                    if card.direction.is_some() {
                        actions.push(Action::Direction);
                    }
                    if card.oscillating.is_some() {
                        actions.push(Action::Oscillate);
                    }
                    if !card.presets.is_empty() {
                        actions.push(Action::Presets);
                    }
                }
                self.mode = Mode::Menu { view: Box::new(view), actions, selected: 0 };
            }
            Mode::FanList { slot, selected } => {
                if let Some(Card::Fan(card)) = self.cards.cards.get_mut(slot) {
                    if let Some(preset) = card.presets.get(selected).cloned() {
                        if card.preset.as_deref() != Some(preset.as_str()) {
                            out.push(Effect::Send(Command::Preset(card.id.clone(), preset.clone())));
                            card.preset = Some(preset);
                        }
                    }
                }
                self.mode = self.fan_set(slot);
            }
            Mode::Menu { view, actions, selected } => self.act(*view, actions[selected], out),
            Mode::AlarmView { slot } => self.alarm_press(slot, out),
            Mode::AlarmModes { slot, selected } => {
                let option = self.alarm(slot).and_then(|card| alarm_options(card).get(selected).copied());
                match option {
                    Some(AlarmOption::Back) => self.go(Mode::Chooser(self.place(Slot::Card(slot))), out),
                    Some(AlarmOption::Arm(arm)) => self.alarm_arm(slot, arm, out),
                    Some(AlarmOption::Disarm) => self.alarm_disarm(slot, out),
                    Some(AlarmOption::Cancel) => self.alarm_cancel(slot, out),
                    None => self.go(Mode::AlarmView { slot }, out),
                }
            }
            view @ Mode::ActionView { .. } => {
                self.mode = Mode::Menu { view: Box::new(view), actions: vec![Action::Back, Action::Run], selected: 0 };
            }
            view @ Mode::FocusView { .. } => {
                let actions = self.focus_actions();
                self.mode = Mode::Menu { view: Box::new(view), actions, selected: 0 };
            }
            view @ Mode::FaceView { slot } => {
                let count = match self.card(slot) {
                    Some(Card::Face(face)) => face.actions.len(),
                    _ => 0,
                };
                if count == 0 {
                    // Nothing to do: back to the cards, as Back would.
                    self.go(Mode::Chooser(self.place(Slot::Card(slot))), out);
                } else {
                    let actions = std::iter::once(Action::Back).chain((0..count).map(Action::Face)).collect();
                    self.mode = Mode::Menu { view: Box::new(view), actions, selected: 0 };
                }
            }
            Mode::AlarmPad { slot, arm, at, mut entered } => {
                if self.alarm_wait.is_some() || self.locked(self.last_input) {
                    return;
                }
                match DIGITS.get(at as usize) {
                    Some(&digit) => {
                        entered.0.push(digit);
                        self.alarm_note = None;
                        let length = match self.card(slot) {
                            Some(Card::Alarm(card)) => card.code_length.map(usize::from),
                            _ => None,
                        };
                        let full = length.is_some_and(|l| entered.0.len() >= l) || entered.0.len() >= CODE_MAX;
                        self.mode = Mode::AlarmPad { slot, arm, at, entered: entered.clone() };
                        if full {
                            self.alarm_send(slot, arm, Some(entered), false, out);
                        }
                    }
                    // The ✓: sends what's entered.
                    None if !entered.0.is_empty() => self.alarm_send(slot, arm, Some(entered), false, out),
                    None => {}
                }
            }
            Mode::SettingsPad { at, entered, then } => {
                if self.settings_locked(self.last_input) {
                    return;
                }
                if let Some(&digit) = DIGITS.get(at as usize) {
                    self.settings_digit(digit, *then, entered, at, out);
                }
            }
            Mode::AlarmOpen { slot, arm } => {
                let code = self.alarm_code.as_ref().map(|(code, _)| code.clone());
                self.alarm_send(slot, Some(arm), code, true, out);
                self.go(Mode::AlarmView { slot }, out);
            }
            Mode::Prompt { of, target, selected } => {
                if selected == PROMPT_ON {
                    if let Some(mode) = self.on_mode(of) {
                        self.choose(of, ClimateChoice::Mode, &mode, out);
                    }
                }
                // On its dial: to set, once on.
                let target = self.climate(of).and_then(|c| c.target).unwrap_or(target);
                self.mode = Mode::Dial { of, target };
            }
            Mode::Settings { selected } => {
                let Some(&setting) = self.settings().get(selected) else { return };
                self.choose_setting(setting, out);
            }
            Mode::ThemePick { fledge } => {
                // Kept: the screens in it from now on.
                if fledge != self.fledge {
                    self.fledge = fledge;
                    out.push(Effect::Theme(fledge));
                }
                self.mode = self.settings_at(Setting::Theme);
            }
            Mode::SettingSet { setting, value } => {
                if let Some(nest) = &mut self.nest {
                    let celsius = nest.celsius(value);
                    let name = if setting == Setting::EcoHigh { "away_temperature_high" } else { "away_temperature_low" };
                    match setting {
                        Setting::EcoHigh => nest.eco_high = Some(value),
                        _ => nest.eco_low = Some(value),
                    }
                    self.nest_command(name, celsius.to_string(), out);
                }
                self.mode = self.settings_at(setting);
            }
            Mode::Idle | Mode::Native | Mode::Alert { .. } | Mode::Glance => {}
        }
        self.dirty = true;
    }

    /// A row of Settings pressed: a switch switched, a temperature's dial
    /// opened, the rest done.
    fn choose_setting(&mut self, setting: Setting, out: &mut Vec<Effect>) {
        let Some(nest) = self.nest.clone() else {
            // Not heard from nlclient yet: only its own Settings, and Done.
            match setting {
                Setting::Done => self.go(Mode::Chooser(self.deck().len() - 1), out),
                Setting::More => self.open_nest_settings(out),
                Setting::Theme => self.mode = Mode::ThemePick { fledge: self.fledge },
                _ => {}
            }
            return;
        };
        let switch = |on: bool| if on { "OFF" } else { "ON" };
        match setting {
            Setting::EcoLow | Setting::EcoHigh => {
                let fahrenheit = nest.fahrenheit;
                let (low, high, _) = setting.range(fahrenheit).expect("a temperature");
                let now = if setting == Setting::EcoLow { nest.eco_low } else { nest.eco_high };
                let value = now.unwrap_or(if setting == Setting::EcoLow { low } else { high }).clamp(low, high);
                self.mode = Mode::SettingSet { setting, value };
            }
            Setting::HomeAway => {
                self.nest_command("auto_away_enable", switch(nest.home_away), out);
                if let Some(n) = &mut self.nest { n.home_away = !nest.home_away; }
            }
            Setting::Learning => {
                self.nest_command("learning_mode", switch(nest.learning), out);
                if let Some(n) = &mut self.nest { n.learning = !nest.learning; }
            }
            Setting::EarlyOn => {
                self.nest_command("preconditioning_enabled", switch(nest.early_on), out);
                if let Some(n) = &mut self.nest { n.early_on = !nest.early_on; }
            }
            Setting::Sunblock => {
                self.nest_command("sunlight_correction_enabled", switch(nest.sunblock), out);
                if let Some(n) = &mut self.nest { n.sunblock = !nest.sunblock; }
            }
            Setting::HotWaterSchedule => {
                self.nest_command("hot_water_schedule", switch(nest.hot_water_schedule), out);
                if let Some(n) = &mut self.nest { n.hot_water_schedule = !nest.hot_water_schedule; }
            }
            Setting::Scale => {
                self.nest_command("temperature_scale", if nest.fahrenheit { "C" } else { "F" }, out);
            }
            Setting::NestDial => {
                self.nest_dial = !self.nest_dial;
                out.push(Effect::NestDial(self.nest_dial));
                self.dirty = true;
            }
            Setting::Theme => self.mode = Mode::ThemePick { fledge: self.fledge },
            Setting::Software => match nest.update {
                Some(_) => self.nest_command("update", "install", out),
                None => self.nest_command("check_update", "", out),
            },
            Setting::More => self.open_nest_settings(out),
            Setting::Done => self.go(Mode::Chooser(self.deck().len() - 1), out),
        }
    }

    /// nlclient's own Settings, from its menu on its home dial.
    fn open_nest_settings(&mut self, out: &mut Vec<Effect>) {
        self.go(Mode::Native, out);
        self.settings_open = true;
        out.push(Effect::OpenNestSettings);
    }

    /// The fan's screen, as the card has it now.
    fn fan_set(&self, slot: usize) -> Mode {
        match self.card(slot) {
            Some(Card::Fan(card)) => Mode::FanSet { slot, on: card.on, value: card.percentage.unwrap_or(0) },
            _ => self.mode.clone(),
        }
    }

    /// The ring turning a fan's speed. A click is a percent, or one stop.
    /// Past the bottom turns it off; from off, the first click is the
    /// lowest percent or the first stop. Not speedable: the ring does nothing.
    fn turn_fan(&mut self, slot: usize, on: bool, value: u8, steps: i32, out: &mut Vec<Effect>) {
        let (speedable, stops) = match self.card(slot) {
            Some(Card::Fan(card)) => (card.speedable, card.stops()),
            _ => return,
        };
        if !speedable {
            return;
        }
        if stops.is_empty() {
            self.turn_fan_percent(slot, on, value, steps, out);
        } else {
            self.turn_fan_stops(slot, on, value, steps, &stops, out);
        }
    }

    /// A continuous fan: one percent a click.
    fn turn_fan_percent(&mut self, slot: usize, on: bool, value: u8, steps: i32, out: &mut Vec<Effect>) {
        let (ring, id) = match self.card(slot) {
            Some(Card::Fan(card)) => (card.percentage_ring(), card.id.clone()),
            _ => return,
        };
        if !on && steps < 0 {
            return;
        }
        let low = if ring.pushes(-1) { ring.whole[0] } else { ring.ends[0] };
        let start = if on { value as i32 } else { 0 };
        let passing = on && steps < 0 && start + steps < low;
        if passing && start <= low {
            self.fan_below(slot, out);
            return;
        }
        if !passing && stepped(start, steps, &ring) == Step::Stop {
            return;
        }
        out.push(Effect::Click);
        let next = if on { self.ring_turn(start, steps, ring) } else { Some(steps.clamp(ring.ends[0], ring.ends[1])) };
        let value = next.unwrap_or(start.max(low)) as u8;
        // Landing on the bottom holds a moment, so a spin stops there.
        self.floor = (steps < 0 && value as i32 == low).then_some((slot, 0, self.last_input));
        if next.is_some() || self.push.is_none() {
            self.pending = Some(Command::Percentage(id, value));
        }
        self.fan_show(slot, true, value);
    }

    /// A stepped fan: a click is the next stop, or the one before.
    fn turn_fan_stops(&mut self, slot: usize, on: bool, value: u8, steps: i32, stops: &[u8], out: &mut Vec<Effect>) {
        let id = match self.card(slot) {
            Some(Card::Fan(card)) => card.id.clone(),
            _ => return,
        };
        if stops.is_empty() || !on && steps < 0 {
            return;
        }
        if !on {
            let index = (steps as usize).saturating_sub(1).min(stops.len() - 1);
            out.push(Effect::Click);
            self.floor = None;
            self.pending = Some(Command::Percentage(id, stops[index]));
            self.fan_show(slot, true, stops[index]);
            return;
        }
        let index = stops.iter().position(|stop| value <= *stop).unwrap_or(stops.len() - 1);
        let dest = index as i32 + steps;
        if dest < 0 && index == 0 {
            self.fan_below(slot, out);
            return;
        }
        // A spin down past the bottom lands on the lowest stop.
        let dest = (dest.max(0) as usize).min(stops.len() - 1);
        if dest == index {
            return;
        }
        self.floor = (steps < 0 && dest == 0).then_some((slot, 0, self.last_input));
        out.push(Effect::Click);
        self.pending = Some(Command::Percentage(id, stops[dest]));
        self.fan_show(slot, true, stops[dest]);
    }

    /// Already at the bottom. The click that just arrived holds, so a spin
    /// stops; a fresh click turns the fan off.
    fn fan_below(&mut self, slot: usize, out: &mut Vec<Effect>) {
        if self.floor.is_some_and(|(s, _, at)| s == slot && self.last_input.duration_since(at) < DETENT) {
            return;
        }
        // As a light's: only where turning down past the lowest turns off.
        if !self.cards.dim_off() {
            return;
        }
        self.floor = None;
        self.pending = None;
        out.push(Effect::ClickLow);
        self.fan_switch(slot, false, out);
    }

    /// Shows a fan at `value`, on, until Home Assistant says.
    fn fan_show(&mut self, slot: usize, on: bool, value: u8) {
        if let Some(Card::Fan(card)) = self.cards.cards.get_mut(slot) {
            card.on = on;
            card.percentage = on.then_some(value).filter(|v| *v > 0);
        }
        self.mode = Mode::FanSet { slot, on, value };
        self.dirty = true;
    }

    /// Turns a fan on or off. On comes back at its last speed, which Home
    /// Assistant sends; until then the screen says On.
    fn fan_switch(&mut self, slot: usize, on: bool, out: &mut Vec<Effect>) {
        self.pending = None;
        let id = match self.cards.cards.get_mut(slot) {
            Some(Card::Fan(card)) => {
                card.on = on;
                if !on {
                    card.percentage = None;
                }
                card.id.clone()
            }
            _ => return,
        };
        self.mode = Mode::FanSet { slot, on, value: 0 };
        out.push(Effect::Send(if on { Command::On(id) } else { Command::Off(id) }));
        self.dirty = true;
    }

    /// Held, or its menu's on/off: the other way. False if it isn't a fan.
    fn fan_toggle(&mut self, slot: usize, out: &mut Vec<Effect>) -> bool {
        let Some(Card::Fan(card)) = self.card(slot) else { return false };
        let on = !card.on;
        self.fan_switch(slot, on, out);
        true
    }

    /// Direction, the other way. Unknown becomes forward.
    fn fan_direction(&mut self, slot: usize, out: &mut Vec<Effect>) {
        let Some(Card::Fan(card)) = self.cards.cards.get_mut(slot) else { return };
        let next = match card.direction.as_ref().and_then(|way| way.as_deref()) {
            Some("reverse") => "forward",
            Some("forward") => "reverse",
            _ => "forward",
        };
        card.direction = Some(Some(next.to_owned()));
        out.push(Effect::Send(Command::Direction(card.id.clone(), next.to_owned())));
    }

    /// Oscillation, the other way.
    fn fan_oscillate(&mut self, slot: usize, out: &mut Vec<Effect>) {
        let Some(Card::Fan(card)) = self.cards.cards.get_mut(slot) else { return };
        let next = !card.oscillating.unwrap_or(false);
        card.oscillating = Some(next);
        out.push(Effect::Send(Command::Oscillate(card.id.clone(), next)));
    }

    /// A ring's value turned: where it goes. None: it stays, pushing on a
    /// limit that gives way after PUSH_CLICKS more.
    fn ring_turn(&mut self, value: i32, steps: i32, ring: Ring) -> Option<i32> {
        match stepped(value, steps, &ring) {
            Step::To(next) => {
                let side = steps.signum() as i8;
                let end = ring.ends[if side > 0 { 1 } else { 0 }];
                self.stopped_at_limit(ring.past(value) == 0 && next == end && ring.pushes(side), side);
                Some(next)
            }
            Step::Stop => None,
            Step::Push => self.pushed_through(steps.signum() as i8)
                .then(|| (value + steps).clamp(ring.whole[0], ring.whole[1])),
        }
    }

    /// A turn moved the value: if `onto` it's now at a limit that gives
    /// way (on `side`), that turn stops there and pushes nothing yet.
    fn stopped_at_limit(&mut self, onto: bool, side: i8) {
        self.push = onto.then_some((side, 0, self.last_input));
    }

    /// A click on at a limit that gives way: whether that's it through.
    /// Clicks of the turn that ran into it count for nothing, however
    /// many, until the ring rests.
    fn pushed_through(&mut self, side: i8) -> bool {
        let now = self.last_input;
        let count = match self.push {
            Some((s, 0, at)) if s == side && now.duration_since(at) < PUSH_REST => 0,
            Some((s, n, at)) if s == side && now.duration_since(at) < PUSH_FADE => n + 1,
            _ => 1,
        };
        self.dirty = true;
        self.push = (count <= PUSH_CLICKS).then_some((side, count, now));
        count > PUSH_CLICKS
    }

    /// The push on a limit under way: its end's side times the arrows lit
    /// so far (-2: two at the lowest), 0 for none.
    pub fn pushing(&self) -> i8 {
        match self.push {
            Some((side, count, at)) if at.elapsed() < PUSH_FADE => {
                side * (count * PUSH_ARROWS).div_ceil(PUSH_CLICKS) as i8
            }
            _ => 0,
        }
    }

    /// The side of a limit that gives way where a turn has just stopped
    /// (one more turn pushes on it), 0 for none.
    pub fn stopped(&self) -> i8 {
        match self.push {
            Some((side, 0, at)) if at.elapsed() < PUSH_FADE => side,
            _ => 0,
        }
    }

    /// The thermostat's ring turned (self.turn, counts since the last
    /// click): it clicks twice a step, its mark following the hand between
    /// (dial_offset, in steps); its target moves a whole step once the hand
    /// has gone one, as the Nest's does.
    fn turn_thermostat(&mut self, of: Dial, target: f64, out: &mut Vec<Effect>) {
        // A mode with no temperature (dry, fan only): nothing to set.
        let Some(card) = self.climate(of).filter(|c| c.target.is_some()) else { return };
        let (step, id, ring, whole) = (card.step, card.id.clone(), card.ring(), card.whole());
        let (mut min, mut max) = (card.min, card.max);
        let clicks = self.turn / CLIMATE_CLICK;
        if clicks == 0 {
            return;
        }
        let side = clicks.signum() as i8;
        let over = past(target, [min, max]);
        if over != 0 && ring.pushes(over) {
            // Past a limit that gives way: on out as far as it goes, and
            // back to the limit.
            (min, max) = if over > 0 { (max, whole[1]) } else { (whole[0], min) };
        } else if over == side {
            // Past an end that holds and turned on out: nothing.
            self.turn = 0;
            return;
        }
        self.turn %= CLIMATE_CLICK;
        if over == 0 && ring.pushes(side) && ((side > 0 && target >= max) || (side < 0 && target <= min)) {
            // At a limit that gives way: each click pushes on it.
            out.push(Effect::Click);
            if self.pushed_through(side) {
                let next = (target + step * side as f64).clamp(whole[0], whole[1]);
                self.dial_offset = 0.0;
                self.mode = Mode::Dial { of, target: next };
                self.pending = Some(Command::Temperature(id, next));
            }
            return;
        }
        let mut offset = self.dial_offset + clicks as f64 * CLIMATE_CLICK as f64 / CLIMATE_STEP as f64;
        let mut next = target;
        while offset >= 1.0 - 1e-9 {
            next += step;
            offset -= 1.0;
        }
        while offset <= -1.0 + 1e-9 {
            next -= step;
            offset += 1.0;
        }
        if next >= max || next <= min {
            (next, offset) = (next.clamp(min, max), 0.0);
        }
        if next == target && offset == self.dial_offset {
            return;
        }
        let at_limit = if side > 0 { next >= max } else { next <= min };
        self.stopped_at_limit(over == 0 && at_limit && ring.pushes(side), side);
        self.dial_offset = offset;
        self.mode = Mode::Dial { of, target: next };
        if next == target {
            // The mark follows the hand between steps, silently.
            return;
        }
        // A click a step: a half degree, as the Nest's ring.
        out.push(Effect::Click);
        if of != Dial::Nest {
            // A climate's: Home Assistant's set_temperature, as the ring rests.
            self.pending = Some(Command::Temperature(id, next));
            return;
        }
        if self.nest.as_ref().is_some_and(|n| n.eco) {
            // As on the Nest: setting a temperature leaves Eco.
            self.nest_command("preset", "none", out);
            if let Some(nest) = &mut self.nest {
                nest.eco = false;
                nest.card.preset = Some("none".to_owned());
            }
        }
        if let Some(nest) = &self.nest {
            self.pending = Some(Command::Nest("target".into(), nest.celsius(next).to_string()));
        }
    }

    /// The thermostat's target just sent: its card shows it at once.
    fn sent_target(&mut self, command: &Command) {
        let Mode::Dial { of, target } = self.mode else { return };
        let sent = match command {
            Command::Nest(name, _) => name == "target" && of == Dial::Nest,
            Command::Temperature(..) => of != Dial::Nest,
            _ => false,
        };
        if let (true, Some(card)) = (sent, self.climate_mut(of)) {
            card.target = Some(on_step(target, card.step));
        }
    }

    /// The card a thermostat's dial shows: this one's, or a climate's.
    pub fn climate(&self, of: Dial) -> Option<&ClimateCard> {
        match of {
            Dial::Nest => self.nest.as_ref().map(|n| &n.card),
            Dial::Card(slot) => match self.card(slot) {
                Some(Card::Climate(card)) => Some(card),
                _ => None,
            },
        }
    }

    fn climate_mut(&mut self, of: Dial) -> Option<&mut ClimateCard> {
        match of {
            Dial::Nest => self.nest.as_mut().map(|n| &mut n.card),
            Dial::Card(slot) => match self.cards.cards.get_mut(slot) {
                Some(Card::Climate(card)) => Some(card),
                _ => None,
            },
        }
    }

    /// A thermostat's list: its options, and the one it's on. Its hot water
    /// boost's are this thermostat's (off, or minutes, as nestlocal's
    /// command takes them); a boost running is on none, so much being left.
    pub fn choices(&self, of: Dial, list: ClimateChoice) -> (Vec<String>, Option<String>) {
        if list == ClimateChoice::HotWater {
            let Some(nest) = self.nest.as_ref().filter(|_| of == Dial::Nest) else { return (Vec::new(), None) };
            let mut options = vec!["off".to_owned()];
            options.extend(crate::bridge::HOT_WATER_BOOST_MINUTES.iter().map(|m| m.to_string()));
            return (options, nest.hot_water_boost.is_none().then(|| "off".to_owned()));
        }
        match self.climate(of) {
            Some(card) => {
                let (options, now) = card.choices(list);
                (options.to_vec(), now.map(str::to_owned))
            }
            None => (Vec::new(), None),
        }
    }

    /// A thermostat's dial, as it is now.
    fn dial_at(&self, of: Dial) -> Mode {
        let target = self.climate(of).map_or(0.0, |c| c.target.unwrap_or((c.min + c.max) / 2.0));
        Mode::Dial { of, target }
    }

    /// The mode the off prompt's first row turns a thermostat on in: heat,
    /// else cool (else its first mode).
    fn on_mode(&self, of: Dial) -> Option<String> {
        match of {
            Dial::Nest => self.nest.as_ref().map(|n| n.on_mode().to_owned()),
            Dial::Card(_) => self.climate(of).map(|c| Nest::of_card(c).on_mode().to_owned()),
        }
    }

    /// `choice` set to `option` on a thermostat: sent as its own command
    /// (nestlocal's, or Home Assistant's), and on its card at once.
    fn choose(&mut self, of: Dial, choice: ClimateChoice, option: &str, out: &mut Vec<Effect>) {
        match of {
            Dial::Nest => {
                let name = match choice {
                    ClimateChoice::Mode => "mode",
                    ClimateChoice::Fan => "fan_mode",
                    ClimateChoice::Preset => "preset",
                    ClimateChoice::HotWater => "hot_water_boost",
                    // The Nest has no swing.
                    ClimateChoice::Swing | ClimateChoice::SwingHorizontal => return,
                };
                self.nest_command(name, option, out);
                if let Some(nest) = &mut self.nest {
                    match choice {
                        ClimateChoice::Preset => nest.eco = option == "eco",
                        ClimateChoice::HotWater => nest.hot_water_boost = option.parse().ok(),
                        _ => {}
                    }
                }
            }
            Dial::Card(_) => {
                if let Some(card) = self.climate(of) {
                    out.push(Effect::Send(Command::Climate(card.id.clone(), choice, option.to_owned())));
                }
            }
        }
        if let Some(card) = self.climate_mut(of) {
            card.set(choice, option);
        }
    }

    /// Does what a ring of actions' chosen item says.
    fn act(&mut self, view: Mode, action: Action, out: &mut Vec<Effect>) {
        match (action, view) {
            (Action::Back, view) => {
                if let Some(slot) = view.card_slot() {
                    self.go(Mode::Chooser(self.place(slot)), out);
                }
            }
            (Action::Switch(on), Mode::LightDim { slot, light, value, .. }) => {
                self.switch_light(slot, light, on, out);
                self.mode = Mode::LightDim { slot, light, on, value };
            }
            (Action::Warmth, Mode::LightDim { slot, light, .. }) => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    let one = &card.lights[light];
                    // Past its limits, as it is: the dial waits at that end.
                    let [low, high] = one.kelvin_ends();
                    let value = one.kelvin.unwrap_or((low + high) / 2);
                    self.mode = Mode::LightWarmth { slot, light, value };
                }
            }
            (Action::Colour, Mode::LightDim { slot, light, .. }) => {
                if let Some(Card::Lights(card)) = self.card(slot) {
                    self.mode = Mode::LightHue { slot, light, value: (card.lights[light].hue.unwrap_or(30) % 360).min(HUE_MAX) };
                }
            }
            (Action::Play(_), Mode::Volume { slot, value }) => {
                self.toggle(slot, None, out);
                self.mode = Mode::Volume { slot, value };
            }
            (Action::Next | Action::Previous, view @ Mode::Volume { slot, .. }) => {
                if let Some(Card::Media(card)) = self.card(slot) {
                    let id = card.id.clone();
                    out.push(Effect::Send(if action == Action::Next { Command::Next(id) } else { Command::Previous(id) }));
                }
                self.mode = view;
            }
            (Action::Choose(list), Mode::Dial { of, .. }) => {
                let (choices, now) = self.choices(of, list);
                let selected = choices.iter().position(|c| Some(c) == now.as_ref()).unwrap_or(0);
                self.mode = Mode::DialList { of, list, selected };
            }
            (Action::Members, Mode::LightDim { slot, .. }) => self.mode = Mode::Members { slot, selected: 0 },
            (Action::Source, Mode::Volume { slot, .. }) => {
                // On the source it's on now, if it says.
                if let Some(Card::Media(card)) = self.card(slot) {
                    let at = card.source.as_ref().and_then(|s| card.sources.iter().position(|o| o == s));
                    self.mode = Mode::Sources { slot, selected: at.unwrap_or(0) };
                }
            }
            (Action::NestDial, _) => self.go_unlocked(Mode::Native, out),
            (Action::Run, view @ Mode::ActionView { slot }) => {
                self.run(slot, out);
                self.mode = view;
            }
            (Action::Face(action), view @ Mode::FaceView { slot }) => {
                self.face_action(slot, action, out);
                self.mode = view;
            }
            (Action::FocusSkip | Action::FocusStop | Action::FocusBusy(_), view @ Mode::FocusView { .. }) => {
                let (plan, unix, was) = (self.plan(), self.unix(self.last_input), self.focus.leads());
                let happened = match action {
                    Action::FocusSkip => self.focus.skip(&plan, unix),
                    Action::FocusStop => self.focus.stop(),
                    Action::FocusBusy(true) => self.focus.start_busy(false, "", unix),
                    _ => self.focus.end_busy(false, unix),
                };
                self.focus_changed(was, happened, out);
                self.mode = view;
            }
            (Action::Switch(on), Mode::FanSet { slot, .. }) => self.fan_switch(slot, on, out),
            (Action::Direction, view @ Mode::FanSet { slot, .. }) => {
                self.fan_direction(slot, out);
                self.mode = view;
            }
            (Action::Oscillate, view @ Mode::FanSet { slot, .. }) => {
                self.fan_oscillate(slot, out);
                self.mode = view;
            }
            (Action::Presets, Mode::FanSet { slot, .. }) => {
                let selected = match self.card(slot) {
                    Some(Card::Fan(card)) => {
                        card.preset.as_ref().and_then(|p| card.presets.iter().position(|o| o == p)).unwrap_or(0)
                    }
                    _ => 0,
                };
                self.mode = Mode::FanList { slot, selected };
            }
            (Action::Open | Action::Close, view @ Mode::CoverSet { slot, .. }) => {
                if let Some(Card::Cover(card)) = self.cards.cards.get_mut(slot) {
                    let (id, open) = (card.id.clone(), action == Action::Open);
                    out.push(Effect::Send(if open { Command::Open(id) } else { Command::Close(id) }));
                    card.state = if open { "opening".into() } else { "closing".into() };
                }
                self.mode = view;
            }
            (_, view) => self.mode = view,
        }
    }

    /// Switches a card's device the way it has: a light (`light`, or all of
    /// a card's lights, off if any is on) on or off, a media player played
    /// or paused. False if it has no such way (a thermostat, Back).
    fn toggle(&mut self, slot: usize, light: Option<usize>, out: &mut Vec<Effect>) -> bool {
        if matches!(self.cards.cards.get(slot), Some(Card::Fan(_))) {
            return self.fan_toggle(slot, out);
        }
        match self.cards.cards.get_mut(slot) {
            Some(Card::Lights(card)) => {
                let (lights, on) = match light {
                    Some(index) if index < card.lights.len() => (index..index + 1, !card.lights[index].on),
                    Some(_) => return false,
                    None => (0..card.lights.len(), !card.lights.iter().any(|l| l.on)),
                };
                let changing: Vec<usize> = lights.filter(|&i| card.lights[i].on != on).collect();
                for index in changing {
                    self.switch_light(slot, index, on, out);
                }
                true
            }
            Some(Card::Cover(card)) => {
                let id = card.id.clone();
                let open = card.state == "open" || card.state == "opening";
                out.push(Effect::Send(if open { Command::Close(id) } else { Command::Open(id) }));
                card.state = if open { "closing".into() } else { "opening".into() };
                true
            }
            Some(Card::Media(card)) => {
                out.push(Effect::Send(Command::PlayPause(card.id.clone())));
                card.state = if card.state == "playing" { "paused".into() } else { "playing".into() };
                true
            }
            _ => false,
        }
    }

    /// A long press: a device's on/off or play/pause, or a scene run, on its
    /// own screen (never from the cards). Otherwise back: out of a ring of
    /// actions to its device, out of a device to the cards, and from the
    /// cards to the thermostat.
    fn back(&mut self, out: &mut Vec<Effect>) {
        let toggled = match self.mode.clone() {
            // Held on a scene's own screen: it runs.
            Mode::ActionView { slot } => {
                self.run(slot, out);
                true
            }
            // Held on a face: the action it holds for, if it has one; else
            // nothing (it has no main action), as below.
            Mode::FaceView { slot } => {
                let hold = match self.card(slot) {
                    Some(Card::Face(face)) => face.hold(),
                    _ => None,
                };
                let Some(action) = hold else { return };
                self.face_action(slot, action, out);
                true
            }
            // Held on the Focus card: starts, pauses, carries on, ends busy.
            Mode::FocusView { .. } => {
                let (plan, unix, was) = (self.plan(), self.unix(self.last_input), self.focus.leads());
                let happened = self.focus.hold(&plan, unix);
                self.focus_changed(was, happened, out);
                true
            }
            Mode::LightList { slot, selected } => self.toggle(slot, Some(selected), out),
            Mode::LightDim { slot, light, value, .. } => {
                let toggled = self.toggle(slot, Some(light), out);
                if let Some(Card::Lights(card)) = self.card(slot) {
                    self.mode = Mode::LightDim { slot, light, on: card.lights[light].on, value };
                }
                toggled
            }
            Mode::LightWarmth { slot, light, .. } | Mode::LightHue { slot, light, .. } => self.toggle(slot, Some(light), out),
            Mode::Volume { slot, .. } => self.toggle(slot, None, out),
            // A blind's own screen: held, it opens or closes whole.
            Mode::CoverSet { slot, .. } => self.toggle(slot, None, out),
            // A fan's own screen: held, it turns on or off.
            Mode::FanSet { slot, .. } => self.toggle(slot, None, out),
            _ => false,
        };
        if toggled {
            out.push(Effect::Click);
            self.dirty = true;
            return;
        }
        if let Mode::AlarmPad { slot, arm, at, mut entered } = self.mode.clone() {
            // Held: rubs out the last digit; with none, back to the alarm.
            out.push(Effect::Click);
            if entered.0.pop().is_some() && self.alarm_wait.is_none() {
                self.mode = Mode::AlarmPad { slot, arm, at, entered };
                self.dirty = true;
            } else {
                self.go(Mode::AlarmView { slot }, out);
            }
            return;
        }
        if let Mode::SettingsPad { at, mut entered, then } = self.mode.clone() {
            // Held: rubs out the last digit; with none, back to the cards.
            out.push(Effect::Click);
            if entered.0.pop().is_some() {
                self.mode = Mode::SettingsPad { at, entered, then };
                self.dirty = true;
            } else {
                let slot = if matches!(*then, Mode::Settings { .. }) { Slot::Settings } else { Slot::Thermostat };
                self.go(Mode::Chooser(self.place(slot)), out);
            }
            return;
        }
        if let Mode::AlarmModes { slot, .. } = self.mode {
            out.push(Effect::Click);
            self.go(Mode::AlarmView { slot }, out);
            return;
        }
        if matches!(self.mode, Mode::Dial { .. } | Mode::AlarmView { .. }
                    | Mode::Camera { .. } | Mode::OptionList { .. } | Mode::DialList { .. } | Mode::Members { .. }
                    | Mode::Sources { .. } | Mode::FanList { .. }) {
            // An open card with no main action to hold for: nothing. Its
            // menu's Back (or a press, on a camera) goes back.
            return;
        }
        if let Mode::AlarmOpen { slot, .. } = self.mode {
            // Held: left disarmed.
            out.push(Effect::Click);
            self.alarm_code = None;
            self.go(Mode::AlarmView { slot }, out);
            return;
        }
        let back = match self.mode.clone() {
            // Held: as Cancel.
            Mode::Prompt { of, target, .. } => {
                out.push(Effect::Click);
                self.mode = Mode::Dial { of, target };
                self.dirty = true;
                return;
            }
            Mode::Menu { view, .. } => {
                out.push(Effect::Click);
                self.mode = *view;
                self.dirty = true;
                return;
            }
            Mode::Chooser(_) => Mode::Home,
            Mode::Settings { .. } => Mode::Chooser(self.deck().len() - 1),
            Mode::SettingSet { setting, .. } => self.settings_at(setting),
            Mode::ThemePick { .. } => self.settings_at(Setting::Theme),
            mode => match mode.card_slot() {
                Some(slot) => Mode::Chooser(self.place(slot)),
                None => return,
            },
        };
        out.push(Effect::Click);
        self.go(back, out);
    }

    /// Does a glance face's action: runs it, or switches it the other way
    /// (shown switched until Home Assistant says).
    fn face_action(&mut self, slot: usize, action: usize, out: &mut Vec<Effect>) {
        let Some(Card::Face(face)) = self.cards.cards.get_mut(slot) else { return };
        let Some(one) = face.actions.get_mut(action) else { return };
        let command = if one.switched() {
            let on = !one.on.unwrap_or(false);
            one.on = Some(on);
            if on { Command::On(one.id.clone()) } else { Command::Off(one.id.clone()) }
        } else {
            Command::Run(one.id.clone())
        };
        out.push(Effect::Send(command));
        self.ran = Some((slot, self.last_input));
        self.dirty = true;
    }

    /// Runs a scene, script or button: its screen says so for a moment.
    fn run(&mut self, slot: usize, out: &mut Vec<Effect>) {
        if let Some(Card::Action(card)) = self.card(slot) {
            out.push(Effect::Send(Command::Run(card.id.clone())));
            self.ran = Some((slot, self.last_input));
            self.dirty = true;
        }
    }

    /// The open screen's number as its device has it now, while the ring
    /// rests: what the screen was opened on, or the hand set, is not held
    /// against a change made elsewhere. What the hand sent stands on the
    /// card until Home Assistant catches up (apply_sent), so it doesn't
    /// jump back; the count (D3) takes the number to where it is.
    fn follow(&mut self) {
        // Counts the hand left short of a step don't hold it: past
        // TURN_KEPT the next turn drops them anyway.
        if self.pending.is_some() {
            return;
        }
        let next = match self.mode {
            Mode::Dial { of, target } => {
                let Some(card) = self.climate(of) else { return };
                let Some(is) = card.target.map(|t| on_step(t, card.step)) else { return };
                if is == on_step(target, card.step) {
                    return;
                }
                // A part step the hand left on the mark goes with it.
                self.dial_offset = 0.0;
                Mode::Dial { of, target: is }
            }
            Mode::LightDim { slot, light, .. } => match self.card(slot) {
                Some(Card::Lights(card)) if light < card.lights.len() => self.dimmer(slot, light),
                _ => return,
            },
            Mode::LightWarmth { slot, light, value } => match self.card(slot) {
                Some(Card::Lights(card)) => match card.lights.get(light).and_then(|l| l.kelvin) {
                    Some(k) => Mode::LightWarmth { slot, light, value: k },
                    None => Mode::LightWarmth { slot, light, value },
                },
                _ => return,
            },
            Mode::LightHue { slot, light, value } => match self.card(slot) {
                Some(Card::Lights(card)) => match card.lights.get(light).and_then(|l| l.hue) {
                    Some(h) => Mode::LightHue { slot, light, value: (h % 360).min(HUE_MAX) },
                    None => Mode::LightHue { slot, light, value },
                },
                _ => return,
            },
            Mode::Volume { slot, value } => match self.card(slot) {
                Some(Card::Media(card)) => Mode::Volume { slot, value: card.volume.unwrap_or(value) },
                _ => return,
            },
            Mode::CoverSet { slot, value } => match self.card(slot) {
                Some(Card::Cover(card)) => Mode::CoverSet { slot, value: card.position.unwrap_or(value) },
                _ => return,
            },
            Mode::FanSet { slot, .. } => self.fan_set(slot),
            _ => return,
        };
        if next != self.mode {
            self.turn = 0;
            self.floor = None;
            self.mode = next;
            self.dirty = true;
        }
    }

    /// A light's dimmer, as it is now.
    fn dimmer(&self, slot: usize, light: usize) -> Mode {
        let (on, value) = match self.card(slot) {
            Some(Card::Lights(card)) => (card.lights[light].on, card.lights[light].brightness.unwrap_or(100)),
            _ => (false, 100),
        };
        Mode::LightDim { slot, light, on, value }
    }

    /// Switches a light, showing it switched until Home Assistant says.
    fn switch_light(&mut self, slot: usize, index: usize, on: bool, out: &mut Vec<Effect>) {
        self.pending = None;
        if let Some(Card::Lights(card)) = self.cards.cards.get_mut(slot) {
            let light = &mut card.lights[index];
            light.on = on;
            out.push(Effect::Send(if on { Command::On(light.id.clone()) } else { Command::Off(light.id.clone()) }));
        }
    }

    fn alarm(&self, slot: usize) -> Option<&AlarmCard> {
        match self.card(slot) {
            Some(Card::Alarm(card)) => Some(card),
            _ => None,
        }
    }

    /// How many places an alarm's code pad has: the digits, and the ✓ when
    /// the code's length isn't known.
    pub fn pad_positions(&self, slot: usize) -> usize {
        let known = self.alarm(slot).is_some_and(|card| card.code_length.is_some());
        DIGITS.len() + usize::from(!known)
    }

    /// Whether the code is locked out at `now`.
    pub fn locked(&self, now: Instant) -> bool {
        self.alarm_locked.is_some_and(|until| now < until)
    }

    /// Whether what shows is an alarm needing whoever's there.
    fn alarm_urgent(&self) -> bool {
        match &self.mode {
            Mode::AlarmView { slot } | Mode::AlarmPad { slot, .. } | Mode::AlarmOpen { slot, .. } => {
                self.alarm(*slot).is_some_and(AlarmCard::urgent)
            }
            _ => false,
        }
    }

    /// The open alarm pressed: its options (Back, then what its state
    /// offers), except while someone is coming in or it's going off, when
    /// the press goes straight to disarming it.
    fn alarm_press(&mut self, slot: usize, out: &mut Vec<Effect>) {
        let Some(card) = self.alarm(slot).cloned() else { return };
        if self.alarm_wait.is_some() {
            return self.go(Mode::AlarmView { slot }, out);
        }
        if card.urgent() {
            return self.alarm_disarm(slot, out);
        }
        self.go(Mode::AlarmModes { slot, selected: 0 }, out);
    }

    /// Disarm chosen: the code pad if the alarm wants a code, else
    /// disarmed now, its own screen showing it come about.
    fn alarm_disarm(&mut self, slot: usize, out: &mut Vec<Effect>) {
        let Some(card) = self.alarm(slot).cloned() else { return };
        if card.wants_digits() {
            self.alarm_note = None;
            return self.go(Mode::AlarmPad { slot, arm: None, at: PAD_START, entered: Code::default() }, out);
        }
        if card.wants_text() {
            self.alarm_note = Some((tr!("alarm.note_disarm_in_ha").into(), self.last_input));
        } else {
            self.alarm_send(slot, None, None, false, out);
        }
        self.go(Mode::AlarmView { slot }, out);
    }

    /// Cancel chosen while it arms: with the code just entered to arm, if it
    /// took one; else as Disarm.
    fn alarm_cancel(&mut self, slot: usize, out: &mut Vec<Effect>) {
        match self.alarm_code.as_ref().map(|(code, _)| code.clone()) {
            Some(code) => {
                self.alarm_send(slot, None, Some(code), false, out);
                self.go(Mode::AlarmView { slot }, out);
            }
            None => self.alarm_disarm(slot, out),
        }
    }

    /// A mode chosen to arm to: the code pad first if the alarm wants a
    /// code, else armed now, its own screen showing it come about.
    fn alarm_arm(&mut self, slot: usize, arm: u8, out: &mut Vec<Effect>) {
        let Some(card) = self.alarm(slot) else { return };
        if card.wants_digits() {
            self.alarm_note = None;
            self.go(Mode::AlarmPad { slot, arm: Some(arm), at: PAD_START, entered: Code::default() }, out);
            return;
        }
        if card.wants_text() {
            self.alarm_note = Some((tr!("alarm.note_arm_in_ha").into(), self.last_input));
        } else {
            self.alarm_send(slot, Some(arm), None, false, out);
        }
        self.go(Mode::AlarmView { slot }, out);
    }

    /// Sends an alarm command: armed to mode `arm` (by place), else
    /// disarmed; waits for Home Assistant's answer.
    fn alarm_send(&mut self, slot: usize, arm: Option<u8>, code: Option<Code>, force: bool, out: &mut Vec<Effect>) {
        let Some(card) = self.alarm(slot) else { return };
        let id = card.id.clone();
        let mode = arm.and_then(|i| card.modes.get(i as usize)).map(|m| m.mode.clone());
        let command = match arm {
            Some(i) => {
                let Some(mode) = mode else { return };
                if let Some(code) = &code {
                    self.alarm_code = Some((code.clone(), self.last_input));
                }
                self.alarm_arming = Some((slot, i));
                Command::AlarmArm { id, mode, code, force }
            }
            None => Command::AlarmDisarm { id, code },
        };
        out.push(Effect::Send(command));
        self.alarm_wait = Some(self.last_input);
        self.alarm_note = None;
        self.dirty = true;
    }

    /// Home Assistant's answer to an alarm command: done, back to the alarm;
    /// the code not taken, the pad cleared to try again (or locked out); a
    /// door or window open, whether to arm anyway.
    pub fn alarm_result(&mut self, result: AlarmResult, now: Instant, out: &mut Vec<Effect>) {
        let Some(slot) = self.cards.cards.iter().position(|c| matches!(c, Card::Alarm(a) if a.id == result.alarm)) else {
            return;
        };
        self.alarm_wait = None;
        self.dirty = true;
        let on_it = self.mode.card_slot() == Some(Slot::Card(slot));
        if result.ok {
            self.alarm_note = None;
            self.alarm_locked = None;
            if on_it && matches!(self.mode, Mode::AlarmPad { .. } | Mode::AlarmOpen { .. }) {
                self.go(Mode::AlarmView { slot }, out);
            }
            return;
        }
        self.alarm_locked = result.locked_for.filter(|s| *s > 0).map(|s| now + Duration::from_secs(s));
        let note = match result.error.as_str() {
            "open_sensors" => {
                let arm = self.alarm_arming.filter(|(s, _)| *s == slot).map(|(_, arm)| arm);
                if let (Some(arm), true) = (arm, self.alarm(slot).is_some_and(|c| c.can_force)) {
                    self.alarm_open = result.sensors;
                    out.push(Effect::ClickLow);
                    return self.go(Mode::AlarmOpen { slot, arm }, out);
                }
                match result.sensors.first() {
                    Some(sensor) => tr!("alarm.note_not_armed_one", name = sensor),
                    None => tr!("alarm.note_not_armed").into(),
                }
            }
            "locked" => tr!("alarm.too_many_tries").into(),
            "rejected" => match result.tries {
                Some(1) => tr!("alarm.note_rejected_one_try").into(),
                Some(tries) if tries > 0 => tr!("alarm.note_rejected_tries", tries = tries),
                _ => tr!("alarm.note_rejected").into(),
            },
            _ => tr!("alarm.note_failed").into(),
        };
        out.push(Effect::ClickLow);
        self.alarm_note = Some((note, now));
        if let Mode::AlarmPad { slot: s, arm, at, .. } = self.mode.clone() {
            if s == slot {
                self.mode = Mode::AlarmPad { slot, arm, at, entered: Code::default() };
            }
        }
    }

    /// The cards came: an alarm whose state changed to need whoever's there
    /// takes the screen (at the next tick); the code kept for the exit
    /// delay goes once it's over.
    fn alarms_changed(&mut self, out: &mut Vec<Effect>) {
        let mut seen = std::collections::HashMap::new();
        let alarms: Vec<(usize, AlarmCard)> = self.cards.cards.iter().enumerate()
            .filter_map(|(slot, card)| match card {
                Card::Alarm(card) => Some((slot, card.clone())),
                _ => None,
            }).collect();
        for (slot, card) in alarms {
            let before = self.alarm_states.get(&card.id);
            if before != Some(&card.state) && card.urgent() && card.takeover {
                self.alarm_takeover = Some(slot);
            }
            if before.is_some_and(|b| b == "arming") && card.state != "arming"
                && !matches!(self.mode, Mode::AlarmOpen { .. }) {
                self.alarm_code = None;
            }
            // Disarmed elsewhere (Home Assistant's app): the pad has nothing
            // left to do.
            if card.state == "disarmed" && matches!(self.mode, Mode::AlarmPad { slot: s, arm: None, .. } if s == slot) {
                self.go(Mode::AlarmView { slot }, out);
            }
            seen.insert(card.id, card.state);
        }
        self.alarm_states = seen;
    }

    /// An alarm's time passing: taking the screen as it needs whoever's
    /// there, an answer not coming, the kept code going, and its countdown
    /// or its going off drawn as they move.
    fn alarm_tick(&mut self, now: Instant, lit: bool, out: &mut Vec<Effect>) {
        if let Some(slot) = self.alarm_takeover.take() {
            let card = self.alarm(slot).cloned();
            let on_pad = matches!(self.mode, Mode::AlarmPad { slot: s, arm: None, .. } if s == slot);
            if let (Some(card), false, false) = (card, on_pad, self.mode == Mode::Idle) {
                logf!("ui: the alarm is {}: its screen", card.state);
                if !lit {
                    out.push(Effect::WakeDisplay);
                    self.lighting = Some(now + LIGHTING);
                }
                self.alert = None;
                self.alert_until = None;
                self.settings_open = false;
                self.last_input = now;
                let pad = card.state == "pending" && card.wants_digits();
                self.go(if pad { Mode::AlarmPad { slot, arm: None, at: PAD_START, entered: Code::default() } }
                        else { Mode::AlarmView { slot } }, out);
            }
        }
        if self.alarm_wait.is_some_and(|at| now.duration_since(at) >= ALARM_WAIT) {
            self.alarm_wait = None;
            self.alarm_note = Some((tr!("alarm.note_no_answer").into(), now));
            if let Mode::AlarmPad { slot, arm, at, .. } = self.mode.clone() {
                self.mode = Mode::AlarmPad { slot, arm, at, entered: Code::default() };
            }
            self.dirty = true;
        }
        if self.alarm_note.as_ref().is_some_and(|(_, at)| now.duration_since(*at) >= ALARM_NOTE) {
            self.alarm_note = None;
            self.dirty = true;
        }
        if self.alarm_locked.is_some_and(|until| now >= until) {
            self.alarm_locked = None;
            self.dirty = true;
        }
        if self.alarm_code.as_ref().is_some_and(|(_, at)| now.duration_since(*at) >= CODE_KEPT) {
            self.alarm_code = None;
        }
        let moving = match &self.mode {
            Mode::AlarmView { slot } | Mode::AlarmPad { slot, .. } => self.alarm(*slot).is_some_and(|card| {
                matches!(card.state.as_str(), "arming" | "pending" | "triggered" | "disarming")
            }) || self.locked(now),
            _ => false,
        };
        if moving && self.alarm_drawn.is_none_or(|at| now.duration_since(at) >= ALARM_FRAME) {
            self.alarm_drawn = Some(now);
            self.dirty = true;
        }
    }

    /// A command went to Home Assistant: a value it sets shows on its card
    /// at once, and stands for EXPECT.
    pub fn sent(&mut self, command: &Command, now: Instant) {
        if self.apply_sent(command) {
            let same = |c: &Command| std::mem::discriminant(c) == std::mem::discriminant(command)
                && c.payload()["id"] == command.payload()["id"];
            self.expected.retain(|(c, _)| !same(c));
            if matches!(command, Command::On(_) | Command::Off(_)) {
                // On and off replace each other, and a level (a light's brightness, a fan's speed).
                let id = command.payload()["id"].clone();
                self.expected.retain(|(c, _)| !(matches!(c, Command::On(_) | Command::Off(_) | Command::Brightness(..)
                                                         | Command::Percentage(..)) && c.payload()["id"] == id));
            }
            if matches!(command, Command::Percentage(..)) {
                let id = command.payload()["id"].clone();
                self.expected.retain(|(c, _)| !(matches!(c, Command::On(_) | Command::Off(_)) && c.payload()["id"] == id));
            }
            self.expected.push((command.clone(), now));
            if let Some((id, aspect, value)) = self.tracked(command) {
                if !self.trails.iter().any(|t| t.id == id && t.aspect == aspect) {
                    let before = aspect.read(&self.reported, id);
                    self.trails.push(Trail { id: id.to_owned(), aspect, before, sent: Vec::new(), on: false, caught: false, at: now });
                }
                if let Some(trail) = self.trails.iter_mut().find(|t| t.id == id && t.aspect == aspect) {
                    match value {
                        Some(v) => trail.sent.push(v),
                        None => trail.on = true,
                    }
                    trail.at = now;
                }
            }
            self.dirty = true;
        }
    }

    /// What a command sets, for the trail that follows Home Assistant's
    /// report of it. A fan's on and off are its speed (0 off), not a light's.
    fn tracked<'a>(&self, command: &'a Command) -> Option<(&'a str, Aspect, Option<f64>)> {
        let fan = |id: &str| self.cards.cards.iter().any(|c| matches!(c, Card::Fan(f) if f.id == id));
        match command {
            Command::On(id) if fan(id) => Some((id, Aspect::Percentage, None)),
            Command::Off(id) if fan(id) => Some((id, Aspect::Percentage, Some(0.0))),
            _ => Aspect::of(command),
        }
    }

    /// Puts a value sent onto its card; false for a command that sets none.
    fn apply_sent(&mut self, command: &Command) -> bool {
        fn lights(cards: &mut [Card], id: &str, f: impl Fn(&mut super::model::Light)) {
            for card in cards {
                if let Card::Lights(card) = card {
                    for light in card.lights.iter_mut().chain(card.members.iter_mut()).filter(|l| l.id == id) {
                        f(light);
                    }
                }
            }
        }
        // A face's action switched: shown so on its ring too.
        fn fan_cards(cards: &mut [Card], id: &str, f: impl Fn(&mut super::model::FanCard)) {
            for card in cards {
                if let Card::Fan(card) = card {
                    if card.id == id {
                        f(card);
                    }
                }
            }
        }
        fn faces(cards: &mut [Card], id: &str, on: bool) {
            for card in cards {
                if let Card::Face(face) = card {
                    for action in face.actions.iter_mut().filter(|a| a.id == id && a.switched()) {
                        action.on = Some(on);
                    }
                }
            }
        }
        let cards = &mut self.cards.cards;
        match command {
            Command::On(id) => {
                lights(cards, id, |l| l.on = true);
                faces(cards, id, true);
                fan_cards(cards, id, |f| f.on = true);
            }
            Command::Off(id) => {
                lights(cards, id, |l| l.on = false);
                faces(cards, id, false);
                fan_cards(cards, id, |f| {
                    f.on = false;
                    f.percentage = None;
                });
            }
            Command::Brightness(id, value) => lights(cards, id, |l| {
                l.on = true;
                l.brightness = Some(*value);
            }),
            Command::Kelvin(id, value) => lights(cards, id, |l| {
                l.kelvin = Some(*value);
                l.hue = None;
            }),
            Command::Hue(id, value) => lights(cards, id, |l| l.hue = Some(*value)),
            Command::Volume(id, value) => {
                for card in cards.iter_mut() {
                    if let Card::Media(card) = card {
                        if card.id == *id {
                            card.volume = Some(*value);
                        }
                    }
                }
            }
            Command::Temperature(id, value) => {
                for card in cards.iter_mut() {
                    if let Card::Climate(card) = card {
                        if card.id == *id {
                            card.target = Some(*value);
                        }
                    }
                }
            }
            Command::Climate(id, choice, value) => {
                for card in cards.iter_mut() {
                    if let Card::Climate(card) = card {
                        if card.id == *id {
                            card.set(*choice, value);
                        }
                    }
                }
            }
            Command::Position(id, value) => {
                for card in cards.iter_mut() {
                    if let Card::Cover(card) = card {
                        if card.id == *id {
                            card.position = Some(*value);
                        }
                    }
                }
            }
            Command::Percentage(id, value) => fan_cards(cards, id, |f| {
                f.on = true;
                f.percentage = Some(*value);
            }),
            Command::Direction(id, way) => fan_cards(cards, id, |f| f.direction = Some(Some(way.clone()))),
            Command::Oscillate(id, on) => fan_cards(cards, id, |f| f.oscillating = Some(*on)),
            Command::Preset(id, name) => fan_cards(cards, id, |f| f.preset = Some(name.clone())),
            _ => return false,
        }
        true
    }

    /// Time passing: going back when left alone, keeping nlclient's display
    /// awake under a card, sending what turning asked for. `home_dial` says
    /// whether nlclient shows its home dial (only asked for when it matters).
    pub fn tick(&mut self, now: Instant, lit: bool, home_dial: &mut dyn FnMut() -> bool, out: &mut Vec<Effect>) {
        self.alarm_tick(now, lit, out);
        if self.waking_turn && now.duration_since(self.last_input) >= GESTURE {
            self.waking_turn = false;
            self.sync(out);
        }
        // The timer runs whatever shows (a block ends while Doom plays too).
        self.focus_tick(now, lit, out);
        let ran_out: Vec<String> = self.expected.iter().filter(|(_, at)| now.duration_since(*at) >= EXPECT)
            .filter_map(|(c, _)| c.payload()["id"].as_str().map(str::to_owned)).collect();
        self.expected.retain(|(_, at)| now.duration_since(*at) < EXPECT);
        self.trails.retain(|t| now.duration_since(t.at) < EXPECT);
        if !ran_out.is_empty() {
            // What was sent no longer stands over Home Assistant's word: a
            // change made elsewhere meanwhile (a phone, while the ring was
            // turning) shows, and the open screen follows it. Only those
            // devices' cards: a choice made on another just now stays.
            for (index, card) in self.cards.cards.iter_mut().enumerate() {
                if ran_out.iter().any(|id| holds(card, id)) {
                    if let Some(reported) = self.reported.cards.get(index).filter(|r| ran_out.iter().any(|id| holds(r, id))) {
                        *card = reported.clone();
                    }
                }
            }
            for (command, _) in self.expected.clone() {
                self.apply_sent(&command);
            }
            self.remember_levels();
            self.dirty = true;
        }
        if let Mode::Alert { id, .. } = &self.mode {
            let dark = !lit && !self.lighting.is_some_and(|until| now < until);
            if dark || self.alert_until.is_some_and(|until| now >= until) {
                let id = id.clone();
                self.end_alert(Some(Command::AlertDismissed(id)), now, out);
            }
        }
        if let Some((_, until)) = &self.trial {
            // Tried long enough, or something else shows now: the saved glance.
            if now >= *until || self.mode != Mode::Glance {
                self.trial = None;
                self.dirty = true;
                if self.mode == Mode::Glance {
                    self.last_input = now;
                    let back = self.left_alone();
                    self.go(back, out);
                }
            }
        }
        if self.push.is_some_and(|(.., at)| now.duration_since(at) >= PUSH_FADE) {
            self.push = None;
            self.dirty = true;
        }
        if self.ran.is_some_and(|(_, at)| now.duration_since(at) >= RAN_SHOWN) {
            self.ran = None;
            self.dirty = true;
        }
        let idle = now.duration_since(self.last_input);
        if idle >= FOLLOW_AFTER && now.duration_since(self.last_sent) >= FOLLOW_AFTER {
            self.follow();
        }
        if !lit {
            // Out: the next light starts with the backlight on, as nlclient's own.
            self.kept_dark = false;
        }
        if self.was_lit.replace(lit) == Some(false) && lit && self.mode == Mode::Home {
            // Lit by itself, as someone came near: for someone close, what
            // Home Assistant asked for them; across the room, the glance,
            // waking as a turn would, or nothing, as it asks.
            self.last_input = now;
            let close = self.near_at.is_some_and(|at| now.duration_since(at) < NEAR_LIT) && self.cards.near() != Near::None;
            match if close { if self.cards.near() == Near::Glance { Far::Glance } else { Far::Wake } } else { self.cards.far() } {
                Far::Glance => self.go(Mode::Glance, out),
                Far::Wake => self.wake(out),
                Far::Dark => self.kept_dark = true,
            }
            return;
        }
        // Dark, unless the display was just woken and is still lighting.
        let dark = !lit && !self.lighting.is_some_and(|until| now < until);
        if matches!(self.mode, Mode::Home | Mode::Chooser(_)) && self.turn != 0 && idle >= SNAP {
            let (past_half, sign) = (self.turn.abs() * 2 >= CARD_STEP, self.turn.signum());
            self.turn = 0;
            if past_half {
                self.turned(sign, out);
            }
            self.dirty = true;
            self.sync(out);
        }
        match self.mode.clone() {
            Mode::Native => {
                // Back to the thermostat's dial once nlclient is home; from
                // Settings opened from the cards, the runtime brings the cards.
                if dark || (!self.settings_open && idle >= NATIVE_IDLE && home_dial()) {
                    self.settings_open = false;
                    self.go(Mode::Home, out);
                }
                return;
            }
            // The Focus card keeps the screen on while anything runs on it.
            Mode::Home if lit && self.turn == 0 && self.focus_keeps().is_some() => {
                let slot = self.focus_keeps().unwrap_or(0);
                self.last_input = now;
                self.go(Mode::FocusView { slot }, out);
                return;
            }
            Mode::Home if self.kept_on && lit => {
                self.show_kept(now, lit, out);
                return;
            }
            Mode::Idle | Mode::Home => return,
            _ => {}
        }
        if dark {
            // Something else put the display out: give it back.
            logf!("ui: the display went out: {:?} put away", self.mode);
            self.go(Mode::Home, out);
            return;
        }
        if self.last_keep.is_none_or(|last| now.duration_since(last) >= KEEP) {
            self.last_keep = Some(now);
            out.push(Effect::KeepAwake);
        }
        // Someone close keeps what shows, as a touch would, unless being
        // close does nothing here or the battery is low.
        let idle = self.near_at.filter(|_| !self.battery_low && self.cards.near() != Near::None)
            .map_or(idle, |at| idle.min(now.duration_since(at)));
        // Left alone, the screen times out: the cards, or a device opened
        // from them, stay until then (going back is the hand's), and the
        // journey starts again from what waking shows.
        let timeout = self.cards.card_idle().unwrap_or(CARD_IDLE);
        let camera_timeout = timeout.max(CAMERA_IDLE);
        let (timeout, camera_timeout) = if self.battery_low { (timeout.min(CARD_IDLE), CARD_IDLE) } else { (timeout, camera_timeout) };
        let urgent = self.alarm_urgent();
        // Kept on with what waking shows for across the room: that stays,
        // but for a camera's full screen, whose pictures don't run all day.
        let kept = self.kept_on && self.cards.far() == Far::Wake;
        let focus = self.focus_keeps();
        let back = match self.mode {
            // An alarm coming in or going off stays until it's dealt with.
            _ if urgent => None,
            // While the Focus card keeps the screen on, it stays, and
            // anything else left alone goes back to it.
            Mode::FocusView { .. } | Mode::Glance | Mode::Alert { .. } if focus.is_some() => None,
            _ if focus.is_some() && idle >= timeout => focus.map(|slot| Mode::FocusView { slot }),
            _ if focus.is_some() => None,
            Mode::Glance if self.cards.far() == Far::Dark && self.cards.near() != Near::Glance && self.trial.is_none() => Some(Mode::Home),
            Mode::Glance if idle >= GLANCE_IDLE && !self.holds_screen() && !self.kept_on => Some(Mode::Home),
            Mode::Glance | Mode::Alert { .. } => None,
            Mode::Camera { slot } if kept && idle >= CAMERA_IDLE => Some(Mode::Chooser(self.place(Slot::Card(slot)))),
            Mode::Camera { .. } if idle >= camera_timeout => Some(self.left_alone()),
            Mode::Camera { .. } => None,
            _ if kept => None,
            _ if idle >= timeout => Some(self.left_alone()),
            _ => None,
        };
        if let Some(mode) = back {
            logf!("ui: left alone {} s: {:?} times out", idle.as_secs(), self.mode);
            self.last_input = now;
            // Nothing across the room (Far::Dark): black, the backlight off immediately.
            self.kept_dark |= mode == Mode::Home && self.cards.far() == Far::Dark;
            self.go(mode, out);
        }
        if self.wake_moved && idle >= FOLLOW_WAKE {
            self.follow_wake(now, out);
        }
        self.journey_step(now, out);
        if let Mode::Camera { slot } = self.mode {
            // While it shows, a new picture every few seconds.
            if self.pictured.is_none_or(|at| now.duration_since(at) >= CAMERA_EVERY) {
                if let Some(Card::Camera(card)) = self.card(slot) {
                    out.push(Effect::Send(Command::Snapshot(card.id.clone())));
                }
                self.pictured = Some(now);
            }
        }
        // The thermostat's target once the ring rests; Home Assistant's
        // devices as it turns.
        let settling = matches!(self.mode, Mode::Dial { .. }) && idle < SETTLE;
        if self.pending.is_some() && now.duration_since(self.last_sent) >= SEND_EVERY && !settling {
            self.last_sent = now;
            let command = self.pending.take().unwrap();
            self.sent_target(&command);
            out.push(Effect::Send(command));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn cards_waking(wake: &str) -> Cards {
        Cards::parse(format!(r#"{{"cards":[
            {{"kind":"lights","name":"Bedroom","icon":"","lights":[
                {{"id":"light.lamp","name":"Lamp","on":true,"dimmable":true,"brightness":60}},
                {{"id":"switch.fan","name":"Fan","on":false,"dimmable":false}}]}},
            {{"kind":"climate","id":"climate.kitchen","name":"Kitchen","target":19,"min":7,"max":30,"step":0.5}},
            {{"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":30}}],
            "wake":{wake}}}"#).as_bytes()).unwrap()
    }

    fn cards() -> Cards {
        cards_waking(r#""chooser""#)
    }

    /// The cards with the lamp and the speaker as Home Assistant says.
    fn reported(on: bool, brightness: u8, volume: u8) -> Cards {
        Cards::parse(format!(r#"{{"cards":[
            {{"kind":"lights","name":"Bedroom","icon":"","lights":[
                {{"id":"light.lamp","name":"Lamp","on":{on},"dimmable":true,"brightness":{brightness}}},
                {{"id":"switch.fan","name":"Fan","on":false,"dimmable":false}}]}},
            {{"kind":"climate","id":"climate.kitchen","name":"Kitchen","target":19,"min":7,"max":30,"step":0.5}},
            {{"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":{volume}}}],
            "wake":"chooser"}}"#).as_bytes()).unwrap()
    }

    fn speaker(volume: u8) -> Cards {
        reported(true, 60, volume)
    }

    fn lamp_at(on: bool, brightness: u8) -> Cards {
        reported(on, brightness, 30)
    }

    /// A machine with cards, nlclient's dial lit and the ring held.
    struct Rig {
        machine: Machine,
        now: Instant,
        lit: bool,
        dial: bool,
    }

    impl Rig {
        fn with(cards: Cards) -> Rig {
            let now = Instant::now();
            let mut machine = Machine::new(now);
            let mut out = vec![];
            machine.set_cards(cards, &mut out);
            machine.set_active(true, now, &mut out);
            let mut rig = Rig { machine, now, lit: true, dial: true };
            rig.tick();
            assert_eq!(rig.machine.mode, Mode::Home);
            rig
        }

        fn new() -> Rig {
            Rig::with(cards())
        }

        /// On the cards, as a turn on the dark display leaves them.
        fn woken() -> Rig {
            let mut rig = Rig::new();
            rig.lit = false;
            rig.press();
            rig.lit = true;
            rig
        }

        fn wait(&mut self, time: Duration) -> Vec<Effect> {
            let mut out = vec![];
            let end = self.now + time;
            while self.now < end {
                self.now += Duration::from_millis(50).min(end - self.now);
                out.extend(self.tick());
            }
            out
        }

        fn tick(&mut self) -> Vec<Effect> {
            let mut out = vec![];
            let dial = self.dial;
            self.machine.tick(self.now, self.lit, &mut || dial, &mut out);
            out
        }

        /// What an input does, its clicks aside (clicks_on_each_step_and_press).
        fn input(&mut self, input: Input) -> Vec<Effect> {
            self.input_with_clicks(input).into_iter().filter(|e| *e != Effect::Click).collect()
        }

        fn input_with_clicks(&mut self, input: Input) -> Vec<Effect> {
            self.now += 20 * MS;
            let mut out = vec![];
            self.machine.input(input, self.now, self.lit, &mut out);
            out
        }

        /// `rows` rows of a list, or icons of a ring of actions (an icon a
        /// step of the hand, as the ring takes them).
        fn rows(&mut self, rows: i32) -> Vec<Effect> {
            if matches!(self.machine.mode, Mode::Menu { .. }) {
                let mut out = Vec::new();
                for _ in 0..rows.abs() {
                    // A hand that lets each icon show.
                    self.now += MENU_EVERY;
                    out.extend(self.turn(rows.signum() * MENU_STEP));
                }
                out
            } else {
                self.turn(rows * ROW_STEP)
            }
        }

        fn turn(&mut self, counts: i32) -> Vec<Effect> {
            self.input(Input::Turn(counts))
        }

        fn press(&mut self) -> Vec<Effect> {
            self.input(Input::Press)
        }

        fn long(&mut self) -> Vec<Effect> {
            self.input(Input::LongPress)
        }

        fn sends(effects: &[Effect]) -> Vec<Command> {
            effects.iter().filter_map(|e| if let Effect::Send(c) = e { Some(c.clone()) } else { None }).collect()
        }
    }

    #[test]
    fn without_cards_or_nlclient_nothing_is_held() {
        let now = Instant::now();
        let mut machine = Machine::new(now);
        let mut out = vec![];
        machine.set_active(true, now, &mut out);
        assert_eq!((machine.mode.clone(), out.len()), (Mode::Idle, 0), "no cards");
        machine.set_cards(cards(), &mut out);
        machine.set_active(true, now, &mut out);
        assert_eq!(machine.mode, Mode::Native, "nlclient may be anywhere at first");
        out.clear();
        machine.set_active(false, now, &mut out);
        assert_eq!(machine.mode, Mode::Idle);
        assert!(!out.contains(&Effect::Hold(true)));
    }

    #[test]
    fn starts_on_the_dial_once_nlclient_shows_it() {
        let now = Instant::now();
        let mut machine = Machine::new(now);
        let mut out = vec![];
        machine.set_cards(cards(), &mut out);
        machine.set_active(true, now, &mut out);
        out.clear();
        machine.tick(now, true, &mut || false, &mut out);
        assert_eq!(machine.mode, Mode::Native, "not while a menu shows");
        machine.tick(now, true, &mut || true, &mut out);
        assert_eq!((machine.mode, out), (Mode::Home, vec![Effect::Hold(true)]));
    }

    #[test]
    fn waking_shows_the_cards_on_the_thermostat() {
        let mut rig = Rig::new();
        rig.lit = false;
        assert_eq!(rig.turn(CARD_STEP * 3), vec![Effect::WakeDisplay, Effect::Own(true)],
                   "the turn only wakes it, onto the cards");
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        assert!(rig.machine.woke && rig.machine.hint);
        rig.lit = true;
        rig.turn(CARD_STEP);
        assert_eq!(rig.machine.mode, Mode::Chooser(1));
        assert!(!rig.machine.hint, "the hint goes with the first turn");
    }

    #[test]
    fn a_card_of_one_light_opens_its_dimmer_or_its_switch() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[
            {"kind":"lights","name":"Lamp","icon":"","lights":[
                {"id":"light.lamp","name":"Lamp","on":true,"dimmable":true,"brightness":60}]},
            {"kind":"lights","name":"Fan","icon":"","lights":[
                {"id":"switch.fan","name":"Fan","on":false,"dimmable":false}]}]}"#).unwrap());
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 60 }, "straight to its dimmer");
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "Back: to the cards, no list");
        rig.turn(CARD_STEP);
        assert!(Rig::sends(&rig.press()).is_empty(), "pressed: not switched");
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 1, light: 0, on: false, value: 100 }, "its own screen");
        assert!(Rig::sends(&rig.turn(-VALUE_STEP * 3)).is_empty(), "off already: turning left does nothing");
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 1, light: 0, on: false, value: 100 });
        rig.press();
        let Mode::Menu { actions, .. } = rig.machine.mode.clone() else { panic!("pressed: its menu") };
        assert_eq!(actions, vec![Action::Back, Action::Switch(true)]);
        rig.input(Input::LongPress);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 1, light: 0, on: false, value: 100 }, "held in the menu: out of it");
        assert_eq!(Rig::sends(&rig.input(Input::LongPress)), vec![Command::On("switch.fan".into())], "held: switched");
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 1, light: 0, on: true, value: 100 });
    }

    /// One lamp's card, as Home Assistant says (no brightness while off).
    fn one_lamp(on: bool, brightness: Option<u8>) -> Cards {
        let brightness = brightness.map_or("null".to_owned(), |b| b.to_string());
        Cards::parse(format!(r#"{{"cards":[{{"kind":"lights","name":"Lamp","icon":"","lights":[
            {{"id":"light.lamp","name":"Lamp","on":{on},"dimmable":true,"brightness":{brightness}}}]}}]}}"#).as_bytes()).unwrap()
    }

    /// The lamp's card opened from the dark display.
    fn open_lamp(cards: Cards) -> Rig {
        let mut rig = Rig::with(cards);
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        rig
    }

    #[test]
    fn a_light_held_on_shows_the_brightness_it_last_had() {
        let mut rig = Rig::with(one_lamp(true, Some(30)));
        rig.machine.set_cards(one_lamp(false, None), &mut vec![]);
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        let dim = |on| Mode::LightDim { slot: 0, light: 0, on, value: 30 };
        assert_eq!(rig.machine.mode, dim(false), "off: at what it had");
        let sent = Rig::sends(&rig.long());
        assert_eq!(sent, vec![Command::On("light.lamp".into())], "held: on, nothing more");
        rig.machine.sent(&sent[0], rig.now);
        assert_eq!(rig.machine.mode, dim(true), "on at it, not full");
        rig.machine.set_cards(one_lamp(true, Some(30)), &mut vec![]);
        assert!(Rig::sends(&rig.wait(EXPECT * 2)).is_empty(), "and nothing goes after it");
        assert_eq!(rig.machine.mode, dim(true));
    }

    #[test]
    fn a_light_held_on_takes_home_assistant_s_brightness_at_once() {
        let mut rig = open_lamp(one_lamp(false, None));
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: false, value: 100 }, "never seen on");
        for command in Rig::sends(&rig.long()) {
            rig.machine.sent(&command, rig.now);
        }
        rig.wait(300 * MS);
        rig.machine.set_cards(one_lamp(true, Some(3)), &mut vec![]);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 3 }, "its own, not after FOLLOW_AFTER");
        assert!(Rig::sends(&rig.wait(EXPECT * 2)).is_empty());
        // Off, and again at that.
        for command in Rig::sends(&rig.long()) {
            rig.machine.sent(&command, rig.now);
        }
        rig.machine.set_cards(one_lamp(false, None), &mut vec![]);
        rig.wait(EXPECT * 2);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: false, value: 3 });
    }

    #[test]
    fn a_light_coming_on_at_another_level_shows_each_report_until_turned() {
        let mut rig = Rig::with(one_lamp(true, Some(30)));
        rig.machine.set_cards(one_lamp(false, None), &mut vec![]);
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        let dim = |value| Mode::LightDim { slot: 0, light: 0, on: true, value };
        for command in Rig::sends(&rig.long()) {
            rig.machine.sent(&command, rig.now);
        }
        assert_eq!(rig.machine.mode, dim(30), "what it last had");
        rig.wait(200 * MS);
        rig.machine.set_cards(one_lamp(true, Some(50)), &mut vec![]);
        assert_eq!(rig.machine.mode, dim(50), "changed while it was off: Home Assistant's, at once");
        rig.wait(400 * MS);
        rig.machine.set_cards(one_lamp(true, Some(80)), &mut vec![]);
        assert_eq!(rig.machine.mode, dim(80), "still coming on: at once too");
        // Turned: the hand's value stands over what comes back meanwhile.
        for command in Rig::sends(&rig.turn(VALUE_STEP * 5).into_iter().chain(rig.wait(SEND_EVERY)).collect::<Vec<_>>()) {
            rig.machine.sent(&command, rig.now);
        }
        assert_eq!(rig.machine.mode, dim(85));
        rig.machine.set_cards(one_lamp(true, Some(81)), &mut vec![]);
        assert_eq!(rig.machine.mode, dim(85), "Home Assistant catching up isn't followed");
    }

    fn lamp_and_fan(dim_off: &str) -> Rig {
        let mut rig = Rig::with(Cards::parse(format!(r#"{{"cards":[
            {{"kind":"lights","name":"Lamp","icon":"","lights":[
                {{"id":"light.lamp","name":"Lamp","on":true,"dimmable":true,"brightness":60}}]}},
            {{"kind":"lights","name":"Fan","icon":"","lights":[
                {{"id":"switch.fan","name":"Fan","on":false,"dimmable":false}}]}}]{dim_off}}}"#).as_bytes()).unwrap());
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 60 });
        rig
    }

    #[test]
    fn turning_a_dimmer_down_past_its_lowest_turns_the_light_off() {
        let mut rig = lamp_and_fan("");
        rig.turn(-VALUE_STEP * 80);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 1 }, "a spin stops at the lowest");
        let held = rig.input_with_clicks(Input::Turn(-VALUE_STEP));
        assert!(Rig::sends(&held).is_empty() && !held.contains(&Effect::Click), "held there a moment, quietly: {held:?}");
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 1 });
        rig.now += DETENT;
        let off = rig.input_with_clicks(Input::Turn(-VALUE_STEP));
        assert_eq!(Rig::sends(&off), vec![Command::Off("light.lamp".into())]);
        assert!(off.contains(&Effect::ClickLow), "a lower click: {off:?}");
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: false, value: 1 });
        for _ in 0..5 {
            rig.now += DETENT;
            let more = rig.input_with_clicks(Input::Turn(-VALUE_STEP * 4));
            assert!(more.is_empty(), "turning on left leaves it off, quietly: {more:?}");
        }
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: false, value: 1 });
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 1 }, "right from Off: on at the lowest");
    }

    #[test]
    fn coming_back_up_from_the_lowest_starts_the_hold_again() {
        let mut rig = lamp_and_fan("");
        rig.turn(-VALUE_STEP * 80);
        rig.turn(VALUE_STEP * 2);
        rig.now += DETENT;
        rig.turn(-VALUE_STEP * 5);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 1 }, "down to it again: held");
    }

    #[test]
    fn home_assistant_can_keep_the_lowest_on() {
        let mut rig = lamp_and_fan(r#","dim_off":false"#);
        rig.turn(-VALUE_STEP * 80);
        rig.now += DETENT;
        assert!(Rig::sends(&rig.turn(-VALUE_STEP * 3)).is_empty());
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 1 });
        rig.press();
        rig.press();
        rig.turn(CARD_STEP);
        rig.press();
        assert!(Rig::sends(&rig.turn(VALUE_STEP * 3)).is_empty(), "a switch's ring does nothing");
    }

    #[test]
    fn a_switch_s_ring_turns_it_on_and_off() {
        let mut rig = lamp_and_fan("");
        rig.press();
        rig.press();
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 1, light: 0, on: false, value: 100 });
        assert_eq!(Rig::sends(&rig.turn(VALUE_STEP)), vec![Command::On("switch.fan".into())], "right: on");
        assert!(Rig::sends(&rig.turn(VALUE_STEP)).is_empty(), "on already");
        let off = rig.input_with_clicks(Input::Turn(-VALUE_STEP));
        assert_eq!(Rig::sends(&off), vec![Command::Off("switch.fan".into())], "left: off");
        assert!(off.contains(&Effect::ClickLow));
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 1, light: 0, on: false, value: 100 });
    }

    #[test]
    fn a_light_s_warmth_and_colour_have_dials_of_their_own() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[
            {"kind":"lights","name":"Lamp","icon":"","lights":[
                {"id":"light.lamp","name":"Lamp","on":true,"dimmable":true,"brightness":60,
                 "kelvin":2700,"kelvins":[2200,6500],"hues":true,"hue":350}]},
            {"kind":"lights","name":"Strip","icon":"","lights":[
                {"id":"light.strip","name":"Strip","on":true,"dimmable":true,"brightness":60}]}]}"#).unwrap());
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        let Mode::Menu { actions, .. } = rig.machine.mode.clone() else { panic!() };
        assert_eq!(actions, vec![Action::Back, Action::Switch(false), Action::Warmth, Action::Colour]);
        rig.rows(2);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightWarmth { slot: 0, light: 0, value: 2700 });
        for _ in 0..3 {
            rig.turn(VALUE_STEP);
        }
        assert_eq!(Rig::sends(&rig.wait(SEND_EVERY)), vec![Command::Kelvin("light.lamp".into(), 2850)]);
        rig.turn(-VALUE_STEP * 40);
        assert_eq!(rig.machine.mode, Mode::LightWarmth { slot: 0, light: 0, value: 2200 }, "no warmer than it goes");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 60 }, "done: its dimmer");
        rig.press();
        rig.rows(3);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightHue { slot: 0, light: 0, value: 350 });
        rig.turn(VALUE_STEP * 4);
        assert_eq!(rig.machine.mode, Mode::LightHue { slot: 0, light: 0, value: HUE_MAX }, "it stops at the end");
        assert!(!rig.turn(VALUE_STEP).contains(&Effect::Click), "at the end: no click");
        rig.turn(-VALUE_STEP * 120);
        assert_eq!(rig.machine.mode, Mode::LightHue { slot: 0, light: 0, value: 0 }, "and at the start");
        rig.wait(CARD_IDLE - Duration::from_secs(1));
        assert!(matches!(rig.machine.mode, Mode::LightHue { .. }), "left alone: it stays");
        rig.press();
        assert!(matches!(rig.machine.mode, Mode::LightDim { .. }), "done: its dimmer");
        rig.press();
        rig.press();
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        let Mode::Menu { actions, .. } = rig.machine.mode.clone() else { panic!() };
        assert_eq!(actions, vec![Action::Back, Action::Switch(false)], "a light with neither: neither");
    }

    #[test]
    fn home_assistant_can_wake_it() {
        let mut rig = Rig::new();
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        let mut out = vec![];
        rig.machine.wake_up(rig.now, false, &mut out);
        assert_eq!(out, vec![Effect::WakeDisplay, Effect::Own(true)]);
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        rig.lit = true;
        rig.turn(CARD_STEP);
        let mut out = vec![];
        rig.machine.wake_up(rig.now, true, &mut out);
        assert!(out.is_empty() && rig.machine.mode == Mode::Chooser(1), "showing already: left as it is");
    }

    fn alert(id: &str, timeout: f64) -> Alert {
        Alert { id: id.into(), title: "Front door".into(), timeout, ..Default::default() }
    }

    #[test]
    fn a_notification_plays_its_own_sound_or_the_cards_default() {
        let sounds = |default: &str, sound: Option<Sound>| {
            let cards = format!(r#"{{"cards":[{{"kind":"climate","id":"climate.k","name":"K"}}]{default}}}"#);
            let mut rig = Rig::with(Cards::parse(cards.as_bytes()).unwrap());
            let mut out = vec![];
            rig.machine.show_alert(Alert { sound, ..alert("door", 30.0) }, rig.now, true, &mut out);
            out.into_iter().filter(|e| matches!(e, Effect::Chime | Effect::Click)).collect::<Vec<_>>()
        };
        let quiet = r#","alert_sound":"none""#;
        assert_eq!(sounds("", None), vec![Effect::Chime], "as before: the chime");
        assert_eq!(sounds(quiet, None), vec![], "the default turned off");
        assert_eq!(sounds(quiet, Some(Sound::Chime)), vec![Effect::Chime], "the notification's own wins");
        assert_eq!(sounds(r#","alert_sound":"click""#, None), vec![Effect::Click]);
        assert_eq!(sounds(r#","alert_sound":"trumpet""#, None), vec![Effect::Chime], "unknown: the chime");
        let alert = Alert::parse(br#"{"id":"a","title":"T","sound":"none"}"#).unwrap();
        assert_eq!(alert.sound, Some(Sound::None));
    }

    #[test]
    fn a_notification_shows_over_anything_and_goes() {
        let mut rig = Rig::new();
        rig.lit = false;
        let mut out = vec![];
        rig.machine.show_alert(alert("door", 30.0), rig.now, false, &mut out);
        assert_eq!(out, vec![Effect::WakeDisplay, Effect::Chime, Effect::Own(true)], "dark: woken, with a chime");
        rig.lit = true;
        rig.turn(CARD_STEP * 3);
        assert!(matches!(rig.machine.mode, Mode::Alert { .. }), "turning doesn't move it");
        assert_eq!(Rig::sends(&rig.press()), vec![Command::AlertPressed("door".into())], "a press answers it");
        assert_eq!(rig.machine.mode, Mode::Home, "and what was there shows again");

        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.press();
        let dimmer = rig.machine.mode.clone();
        let mut out = vec![];
        rig.machine.show_alert(alert("wash", 10.0), rig.now, true, &mut out);
        assert_eq!(Rig::sends(&rig.long()), vec![Command::AlertDismissed("wash".into())], "held: put away");
        assert_eq!(rig.machine.mode, dimmer, "back to the dimmer it covered");

        rig.machine.show_alert(alert("wash", 10.0), rig.now, true, &mut vec![]);
        assert_eq!(Rig::sends(&rig.wait(Duration::from_secs(11))), vec![Command::AlertDismissed("wash".into())],
                   "its time up");
        rig.machine.show_alert(alert("door", 30.0), rig.now, true, &mut vec![]);
        let mut gone = alert("door", 30.0);
        gone.dismiss = true;
        let mut out = vec![];
        rig.machine.show_alert(gone, rig.now, true, &mut out);
        assert!(Rig::sends(&out).is_empty() && rig.machine.mode == dimmer, "Home Assistant took it back");
    }

    #[test]
    fn a_notification_that_goes_by_itself_leaves_what_it_covered_its_whole_time_out() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.press();
        let dimmer = rig.machine.mode.clone();
        rig.machine.show_alert(alert("teams", 45.0), rig.now, true, &mut vec![]);
        rig.wait(Duration::from_secs(46));
        assert_eq!(rig.machine.mode, dimmer, "its time up: the dimmer it covered, not timed out behind it");
        rig.wait(CARD_IDLE - Duration::from_secs(2));
        assert_eq!(rig.machine.mode, dimmer, "a whole time-out of its own");
        rig.machine.show_alert(alert("door", 60.0), rig.now, true, &mut vec![]);
        rig.wait(Duration::from_secs(30));
        let mut gone = alert("door", 60.0);
        gone.dismiss = true;
        rig.machine.show_alert(gone, rig.now, true, &mut vec![]);
        rig.wait(Duration::from_secs(1));
        assert_eq!(rig.machine.mode, dimmer, "taken back by Home Assistant: the same");
        rig.wait(CARD_IDLE);
        assert_ne!(rig.machine.mode, dimmer, "then it times out as usual");
    }

    fn focus_rig(extra: &str) -> Rig {
        Rig::with(Cards::parse(format!(r#"{{"cards":[
            {{"kind":"focus","id":"fledge_focus","name":"Focus"{extra}}},
            {{"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":30}}],
            "card_idle":20}}"#).as_bytes()).unwrap())
    }

    /// Woken onto the cards, turned past the thermostat and opened.
    fn open_focus(rig: &mut Rig) {
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
    }

    fn focus_events(effects: &[Effect]) -> Vec<Happened> {
        effects.iter().filter_map(|e| if let Effect::FocusEvent(h) = e { Some(*h) } else { None }).collect()
    }

    #[test]
    fn the_focus_card_starts_pauses_and_turns_its_time_from_its_own_screen() {
        let mut rig = focus_rig("");
        open_focus(&mut rig);
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 }, "opened from the cards; nothing started");
        assert_eq!(rig.machine.focus.phase, Phase::Ready);
        rig.turn(ROW_STEP);
        assert_eq!(rig.machine.focus.focus_minutes(&rig.machine.plan()), 30, "ready: the ring sets the length");
        assert_eq!(focus_events(&rig.long()), vec![Happened::FocusStarted], "held: started");
        assert_eq!(rig.machine.focus.length, 30.0 * 60.0);
        let unix = rig.machine.unix(rig.now);
        rig.turn(-ROW_STEP * 2);
        assert!((rig.machine.focus.left_at(unix) - 28.0 * 60.0).abs() < 1.0, "running: a minute a step");
        assert_eq!(focus_events(&rig.long()), vec![Happened::Paused]);
        assert_eq!(focus_events(&rig.long()), vec![Happened::Resumed]);
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. }
                         if *actions == vec![Action::Back, Action::FocusSkip, Action::FocusStop]));
        rig.rows(2);
        assert_eq!(focus_events(&rig.press()), vec![Happened::Stopped], "its Stop");
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 });
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. }
                         if *actions == vec![Action::Back, Action::FocusBusy(true)]), "ready: Busy to start by hand");
    }

    #[test]
    fn a_focus_block_running_keeps_its_card_on_screen_and_says_when_it_ends() {
        let mut rig = focus_rig("");
        open_focus(&mut rig);
        rig.long();
        // Left alone: no time-out while it runs.
        rig.wait(Duration::from_secs(60));
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 }, "it stays on screen");
        // Another card left alone comes back to it.
        rig.press();
        rig.press();
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 1, value: 30 });
        rig.wait(Duration::from_secs(21));
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 }, "left alone, back to the Focus card");
        // Put away and dark: when it runs out, it wakes to say so.
        rig.machine.mode = Mode::Home;
        rig.lit = false;
        let mut out = vec![];
        while focus_events(&out).is_empty() && out.len() < 100_000 {
            rig.now += Duration::from_secs(1);
            out.extend(rig.tick());
        }
        // Woken for it, the display lights.
        rig.lit = true;
        assert_eq!(focus_events(&out), vec![Happened::FocusDone]);
        assert!(out.contains(&Effect::FocusTones(3, true)), "three rising tones");
        assert!(out.contains(&Effect::WakeDisplay));
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 });
        assert!(rig.machine.focus.waiting, "the break waits for a hold");
        rig.lit = true;
        assert_eq!(focus_events(&rig.long()), vec![Happened::BreakStarted]);
    }

    #[test]
    fn while_a_block_runs_waking_shows_the_focus_card_and_after_what_home_assistant_chose() {
        let mut rig = focus_rig(r#","sound":"off""#);
        assert_eq!(rig.machine.wake_to(), Wake::Chooser);
        let mut out = vec![];
        rig.machine.focus_order(&Order::parse(b"start").unwrap(), rig.now, &mut out);
        assert_eq!(focus_events(&out), vec![Happened::FocusStarted]);
        assert_eq!(rig.machine.wake_to(), Wake::Card(0));
        let out = rig.wait(Duration::from_secs(25 * 60 + 1));
        assert!(!out.iter().any(|e| matches!(e, Effect::FocusTones(..))), "sound off: no tones");
        let mut out = vec![];
        rig.machine.focus_order(&Order::parse(b"stop").unwrap(), rig.now, &mut out);
        assert_eq!(rig.machine.wake_to(), Wake::Chooser);
    }

    #[test]
    fn busy_from_home_assistant_pauses_the_block_and_its_entities_end_only_their_own() {
        let mut rig = focus_rig("");
        let mut out = vec![];
        rig.machine.focus_order(&Order::parse(b"start").unwrap(), rig.now, &mut out);
        rig.machine.focus_order(&Order::parse(br#"{"command":"busy_on","auto":true,"status":"In a call"}"#).unwrap(), rig.now, &mut out);
        assert_eq!(rig.machine.focus.phase, Phase::Busy);
        assert_eq!(rig.machine.wake_to(), Wake::Chooser, "busy by itself leaves waking to Home Assistant's choice");
        assert_eq!(rig.machine.focus_keeps(), None, "and doesn't hold the screen");
        rig.machine.focus_order(&Order::parse(b"busy_on").unwrap(), rig.now, &mut out);
        assert_eq!(rig.machine.wake_to(), Wake::Card(0), "asked by hand: it leads");
        // Woken to it (it's what waking shows while busy); the ring does
        // nothing while busy, a press its options.
        open_focus(&mut rig);
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. }
                         if *actions == vec![Action::Back, Action::FocusBusy(false)]), "busy: End busy");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "its Back: to the cards");
        let mut out = vec![];
        rig.machine.focus_order(&Order::parse(br#"{"command":"busy_off","auto":true}"#).unwrap(), rig.now, &mut out);
        assert!(focus_events(&out).is_empty(), "made busy by hand: the entities going quiet don't end it");
        rig.machine.focus_order(&Order::parse(b"busy_off").unwrap(), rig.now, &mut out);
        assert_eq!(focus_events(&out), vec![Happened::BusyEnded]);
        assert_eq!(rig.machine.focus.phase, Phase::Focus, "the block carries on");
        assert!(rig.machine.focus.running());
    }

    #[test]
    fn a_glance_face_opens_to_look_at_and_does_its_actions() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[
            {"kind":"face","id":"fledge_face.a1","name":"Clock","glance":{"layout":"clock"},
             "actions":[{"id":"scene.movie","name":"Movie Night","kind":"run"},
                        {"id":"light.hall","name":"Hall","kind":"switch","on":false}],"hold":1},
            {"kind":"face","id":"fledge_face.b2","name":"Weather","glance":{"layout":"weather"}}],"wake":0}"#).unwrap());
        rig.lit = false;
        rig.press();
        rig.lit = true;
        assert_eq!(rig.machine.mode, Mode::FaceView { slot: 0 }, "woken to a face: opened, to look at");
        assert!(Rig::sends(&rig.turn(CARD_STEP * 2)).is_empty());
        assert_eq!(rig.machine.mode, Mode::FaceView { slot: 0 }, "the ring does nothing while it's open");
        assert_eq!(Rig::sends(&rig.long()), vec![Command::On("light.hall".into())], "held: what it holds for");
        assert_eq!(rig.machine.mode, Mode::FaceView { slot: 0 }, "it stays open");
        assert_eq!(Rig::sends(&rig.long()), vec![Command::Off("light.hall".into())], "a switch the other way each time");
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. }
                         if *actions == vec![Action::Back, Action::Face(0), Action::Face(1)]), "Back first, then its actions");
        rig.rows(1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Run("scene.movie".into())], "its first action");
        assert_eq!(rig.machine.mode, Mode::FaceView { slot: 0 }, "back on its face");
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "its menu's Back");
        rig.turn(CARD_STEP);
        assert!(Rig::sends(&rig.press()).is_empty(), "pressed on the cards: opened, nothing done");
        assert_eq!(rig.machine.mode, Mode::FaceView { slot: 1 });
        assert!(Rig::sends(&rig.long()).is_empty());
        assert_eq!(rig.machine.mode, Mode::FaceView { slot: 1 }, "no hold: a hold does nothing");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(2), "no actions: a press goes back to the cards");
    }

    #[test]
    fn a_scene_runs_and_a_camera_takes_a_picture_from_their_cards() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[
            {"kind":"action","id":"scene.goodnight","name":"Goodnight"},
            {"kind":"camera","id":"camera.front_door","name":"Front door"},
            {"kind":"doorbell_from_the_future","id":"x"}],"wake":0}"#).unwrap());
        assert_eq!(rig.machine.cards.cards.len(), 2, "a kind it doesn't know is left out");
        rig.lit = false;
        rig.press();
        rig.lit = true;
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "woken to a scene: shown, not run");
        assert!(Rig::sends(&rig.press()).is_empty(), "pressed on the cards: opened, not run");
        assert_eq!(rig.machine.mode, Mode::ActionView { slot: 0 });
        assert_eq!(Rig::sends(&rig.long()), vec![Command::Run("scene.goodnight".into())], "held on its screen: run");
        assert_eq!(rig.machine.mode, Mode::ActionView { slot: 0 }, "it stays open");
        assert!(rig.machine.ran.is_some_and(|(slot, _)| slot == 0), "its screen says so");
        rig.wait(RAN_SHOWN);
        assert_eq!(rig.machine.ran, None, "for a moment");
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. } if *actions == vec![Action::Back, Action::Run]));
        rig.rows(1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Run("scene.goodnight".into())], "its menu's Run");
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "the menu's Back");
        rig.turn(CARD_STEP);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Snapshot("camera.front_door".into())]);
        assert_eq!(rig.machine.mode, Mode::Camera { slot: 1 }, "a camera opens full screen");
        assert_eq!(Rig::sends(&rig.wait(CAMERA_EVERY)), vec![Command::Snapshot("camera.front_door".into())],
                   "a new picture every few seconds");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(2), "a press: back to the cards");
        rig.press();
        rig.wait(CAMERA_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home, "left: the screen times out");
    }

    fn deck_of(json: &[u8]) -> Rig {
        let mut rig = Rig::with(Cards::parse(json).unwrap());
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig
    }

    #[test]
    fn a_value_past_its_limits_waits_at_that_end_until_turned_back() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":80,"volume_limits":[10,50]},
            {"kind":"climate","id":"climate.kitchen","name":"Kitchen","mode":"heat","target":16,"min":18,"max":25,"step":0.5},
            {"kind":"lights","name":"Lamp","lights":[{"id":"light.lamp","name":"Lamp","on":true,"dimmable":true,
             "brightness":5,"brightness_limits":[20,80]}]},
            {"kind":"cover","id":"cover.blind","name":"Blind","state":"open","position":40,"positionable":true,
             "position_limits":[0,40]}],"dim_off":false}"#);
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 80 }, "opened as it is, past its highest");
        let out = rig.input_with_clicks(Input::Turn(VALUE_STEP * 3));
        assert!(out.is_empty() && rig.machine.mode == Mode::Volume { slot: 0, value: 80 },
                "turned on out: nothing, not even a click: {out:?}");
        assert!(rig.input_with_clicks(Input::Turn(-VALUE_STEP)).contains(&Effect::Click));
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 }, "back: straight to its highest");
        assert_eq!(Rig::sends(&rig.wait(SEND_EVERY)), vec![Command::Volume("media_player.speaker".into(), 50)]);
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 }, "and it stops there");
        rig.turn(-VALUE_STEP * 60);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 10 }, "and at its lowest");

        rig.machine.go(Mode::Chooser(2), &mut vec![]);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 16.0 });
        rig.turn(-CLIMATE_STEP * 2);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 16.0 }, "under its lowest, turned down: nothing");
        rig.turn(CLIMATE_CLICK);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 18.0 }, "up: its lowest at the first click");

        rig.machine.go(Mode::Chooser(3), &mut vec![]);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 2, light: 0, on: true, value: 5 });
        assert!(rig.input_with_clicks(Input::Turn(-VALUE_STEP)).is_empty(), "under its lowest, turned down: nothing");
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 2, light: 0, on: true, value: 20 });
        rig.turn(VALUE_STEP * 90);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 2, light: 0, on: true, value: 80 }, "no brighter than its highest");

        rig.machine.go(Mode::Chooser(4), &mut vec![]);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::CoverSet { slot: 3, value: 40 });
        assert!(rig.input_with_clicks(Input::Turn(VALUE_STEP)).is_empty(), "at its highest: nothing");
    }

    #[test]
    fn stepped_keeps_a_value_within_its_ends() {
        let ring = Ring { ends: [10, 50], whole: [0, 100], push: [false, false] };
        assert_eq!(stepped(80, 1, &ring), Step::Stop);
        assert_eq!(stepped(80, -3, &ring), Step::To(50));
        assert_eq!(stepped(5, -1, &ring), Step::Stop);
        assert_eq!(stepped(5, 1, &ring), Step::To(10));
        assert_eq!(stepped(20, 5, &ring), Step::To(25));
        assert_eq!(stepped(48, 5, &ring), Step::To(50));
        assert_eq!(stepped(50, 1, &ring), Step::Stop);
        // Its highest gives way, its lowest holds.
        let ring = Ring { push: [false, true], ..ring };
        assert_eq!(stepped(50, 1, &ring), Step::Push);
        assert_eq!(stepped(10, -1, &ring), Step::Stop);
        assert_eq!(stepped(60, 5, &ring), Step::To(65));
        assert_eq!(stepped(98, 5, &ring), Step::To(100));
        assert_eq!(stepped(60, -5, &ring), Step::To(55));
        assert_eq!(stepped(53, -5, &ring), Step::To(50), "back: it lands on the limit");
        // No limit at the end: nothing to push.
        let ring = Ring { ends: [10, 100], whole: [0, 100], push: [true, true] };
        assert_eq!(stepped(100, 1, &ring), Step::Stop);
        assert_eq!(stepped(10, -1, &ring), Step::Push);
    }

    #[test]
    fn a_limit_that_gives_way_is_pushed_through_and_one_end_only() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":50,
             "volume_limits":[10,50],"volume_push":[false,true]},
            {"kind":"climate","id":"climate.kitchen","name":"Kitchen","mode":"heat","target":25,"min":18,"max":25,"step":0.5,
             "temperature_whole":[7,35],"temperature_push":[false,true]}],"dim_off":false}"#);
        rig.turn(CARD_STEP);
        rig.press();
        for n in 1..=PUSH_CLICKS as i8 {
            assert!(rig.input_with_clicks(Input::Turn(VALUE_STEP)).contains(&Effect::Click), "a push clicks");
            assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 }, "and holds");
            assert_eq!(rig.machine.pushing(), (n * 3 + 4) / 5, "the arrows light as it goes");
        }
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 51 }, "one more: through");
        rig.turn(VALUE_STEP * 4);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 55 }, "and on, freely");
        assert_eq!(Rig::sends(&rig.wait(SEND_EVERY)), vec![Command::Volume("media_player.speaker".into(), 55)]);
        rig.turn(-VALUE_STEP * 9);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 }, "back: it lands on the limit");
        rig.turn(-VALUE_STEP * 90);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 10 });
        assert!(rig.input_with_clicks(Input::Turn(-VALUE_STEP)).is_empty(), "its lowest holds");
        assert_eq!(rig.machine.pushing(), 0);

        rig.machine.go(Mode::Chooser(2), &mut vec![]);
        rig.press();
        for _ in 0..PUSH_CLICKS {
            rig.turn(CLIMATE_CLICK);
            assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 25.0 });
        }
        rig.turn(CLIMATE_CLICK);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 25.5 }, "through its highest");
        rig.turn(CLIMATE_STEP);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 26.0 });
        rig.turn(-CLIMATE_STEP * 4);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 25.0 }, "and back to it");
    }

    #[test]
    fn a_turn_that_runs_into_a_limit_stops_there_until_the_ring_rests() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":45,
             "volume_limits":[10,50],"volume_push":[false,true]},
            {"kind":"climate","id":"climate.kitchen","name":"Kitchen","mode":"heat","target":24,"min":18,"max":25,"step":0.5,
             "temperature_whole":[7,35],"temperature_push":[false,true]}],"dim_off":false}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.turn(VALUE_STEP * 20);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 }, "a spin stops at the limit");
        for _ in 0..30 {
            rig.turn(VALUE_STEP);
        }
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 }, "however long it goes on");
        assert_eq!(rig.machine.pushing(), 0, "pushing nothing");
        assert_eq!(rig.machine.stopped(), 1, "stopped at its highest: it says turn again");
        rig.wait(PUSH_REST);
        for _ in 0..PUSH_CLICKS {
            rig.turn(VALUE_STEP);
            assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 50 });
        }
        assert_ne!(rig.machine.pushing(), 0, "a fresh turn pushes");
        assert_eq!(rig.machine.stopped(), 0);
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 51 }, "and goes through");

        rig.machine.go(Mode::Chooser(2), &mut vec![]);
        rig.press();
        for _ in 0..40 {
            rig.turn(CLIMATE_CLICK);
        }
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 25.0 }, "the thermostat's ring too");
        rig.wait(PUSH_REST);
        for _ in 0..PUSH_CLICKS {
            rig.turn(CLIMATE_CLICK);
        }
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 25.0 });
        rig.turn(CLIMATE_CLICK);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 25.5 }, "through after a rest");
    }

    #[test]
    fn the_thermostat_goes_where_home_assistant_puts_it() {
        let two = r#"{"kind":"action","id":"scene.a","name":"A"},{"kind":"action","id":"scene.b","name":"B"}"#;
        let cards = |extra: &str| Cards::parse(format!(r#"{{"cards":[{two}]{extra}}}"#).as_bytes()).unwrap();
        let mut rig = Rig::with(cards(""));
        assert_eq!(rig.machine.deck(), vec![Slot::Thermostat, Slot::Card(0), Slot::Card(1), Slot::Settings], "first, unless it says");
        rig.machine.set_cards(cards(r#","thermostat":1"#), &mut vec![]);
        assert_eq!(rig.machine.deck(), vec![Slot::Card(0), Slot::Thermostat, Slot::Card(1), Slot::Settings]);
        rig.machine.set_cards(cards(r#","thermostat":9"#), &mut vec![]);
        assert_eq!(rig.machine.deck(), vec![Slot::Card(0), Slot::Card(1), Slot::Thermostat, Slot::Settings], "past the end: last before settings");

        let mut rig = deck_of(format!(r#"{{"cards":[{two}],"thermostat":1}}"#).as_bytes());
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "waking to the chooser: on the thermostat, where it is");
        assert_eq!(rig.machine.position(), Some(1.0));
        rig.turn(-CARD_STEP);
        assert_eq!(rig.machine.mode, Mode::Chooser(0), "a card before it");
        rig.input(Input::LongPress);
        assert_eq!(rig.machine.mode, Mode::Home);
        assert_eq!(rig.machine.position(), Some(1.0), "the thermostat's dial is its card");
    }

    #[test]
    fn an_option_is_chosen_from_its_list() {
        let mut rig = deck_of(br#"{"cards":[{"kind":"options","id":"select.boost","name":"Hot water boost",
            "options":["Off","30 min","1 hour"],"current":"Off"}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::OptionList { slot: 0, selected: 0 }, "on the current one");
        rig.rows(2);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Select("select.boost".into(), "1 hour".into())]);
        assert_eq!(rig.machine.mode, Mode::Chooser(1));
        assert!(matches!(&rig.machine.cards.cards[0], Card::Options(c) if c.current.as_deref() == Some("1 hour")));
        rig.press();
        rig.rows(9);
        assert!(Rig::sends(&rig.press()).is_empty() && rig.machine.mode == Mode::Chooser(1), "Back: nothing chosen");
    }

    #[test]
    fn a_cover_opens_as_far_as_turned_and_its_menu_opens_or_closes_it() {
        let mut rig = deck_of(br#"{"cards":[{"kind":"cover","id":"cover.blind","name":"Blind","state":"open",
            "position":40,"positionable":true}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::CoverSet { slot: 0, value: 40 });
        for _ in 0..5 {
            rig.turn(VALUE_STEP);
        }
        assert_eq!(Rig::sends(&rig.wait(SEND_EVERY)), vec![Command::Position("cover.blind".into(), 45)]);
        rig.press();
        rig.rows(2);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Close("cover.blind".into())], "its menu: Close");
        assert_eq!(Rig::sends(&rig.long()), vec![Command::Open("cover.blind".into())],
                   "held on its own screen: open again, as it's closing");
        assert_eq!(rig.machine.mode, Mode::CoverSet { slot: 0, value: 45 }, "it stays open");
    }

    #[test]
    fn a_fans_stops_jump_and_the_lowest_turns_it_off() {
        let mut rig = deck_of(br#"{"cards":[{"kind":"fan","id":"fan.ac","name":"AC","on":true,"speedable":true,"percentage":33,
            "speeds":[{"value":33,"label":"low"},{"value":66,"label":"medium"},{"value":100,"label":"high"}]}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 33 });
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 66 });
        let Card::Fan(card) = &rig.machine.cards.cards[0] else { panic!() };
        assert_eq!(card.word(66), Some("medium"));
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 100 });
        let Card::Fan(card) = &rig.machine.cards.cards[0] else { panic!() };
        assert_eq!(card.word(100), Some("high"));
        assert!(rig.input_with_clicks(Input::Turn(VALUE_STEP)).is_empty(), "no higher stop");
        assert_eq!(Rig::sends(&rig.wait(SEND_EVERY)), vec![Command::Percentage("fan.ac".into(), 100)]);
        rig.turn(-VALUE_STEP);
        rig.turn(-VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 33 });
        let Card::Fan(card) = &rig.machine.cards.cards[0] else { panic!() };
        assert_eq!(card.word(33), Some("low"));
        assert!(Rig::sends(&rig.turn(-VALUE_STEP)).is_empty(), "the click that arrived at the lowest holds");
        rig.now += DETENT;
        assert_eq!(Rig::sends(&rig.turn(-VALUE_STEP)), vec![Command::Off("fan.ac".into())]);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: false, value: 0 });
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 33 }, "from off, the first stop");
    }

    #[test]
    fn a_fan_stays_on_at_its_lowest_where_dimming_never_turns_off() {
        let mut rig = deck_of(br#"{"dim_off":false,"cards":[
            {"kind":"fan","id":"fan.dc","name":"DC","on":true,"speedable":true,"percentage":1},
            {"kind":"fan","id":"fan.ac","name":"AC","on":true,"speedable":true,"percentage":33,
             "speeds":[{"value":33,"label":"low"},{"value":100,"label":"high"}]}]}"#);
        for (slot, lowest) in [(0, 1), (1, 33)] {
            rig.machine.go(Mode::Chooser(slot + 1), &mut vec![]);
            rig.press();
            rig.now += DETENT * 2;
            assert!(Rig::sends(&rig.turn(-VALUE_STEP)).is_empty());
            assert_eq!(rig.machine.mode, Mode::FanSet { slot, on: true, value: lowest });
        }
    }

    #[test]
    fn a_continuous_fan_moves_a_percent_and_an_on_off_fan_only_switches() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"fan","id":"fan.dc","name":"DC","on":true,"speedable":true,"percentage":40},
            {"kind":"fan","id":"fan.bath","name":"Bath","on":false,"speedable":false}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 41 });
        assert_eq!(Rig::sends(&rig.wait(SEND_EVERY)), vec![Command::Percentage("fan.dc".into(), 41)]);
        rig.turn(-VALUE_STEP * 80);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, value: 1 }, "a spin stops at the bottom");
        rig.now += DETENT;
        assert_eq!(Rig::sends(&rig.turn(-VALUE_STEP)), vec![Command::Off("fan.dc".into())]);

        rig.machine.go(Mode::Chooser(2), &mut vec![]);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 1, on: false, value: 0 });
        assert!(Rig::sends(&rig.turn(VALUE_STEP * 3)).is_empty(), "an on/off fan's ring doesn't set a speed");
        assert_eq!(Rig::sends(&rig.long()), vec![Command::On("fan.bath".into())]);
        assert_eq!(rig.machine.mode, Mode::FanSet { slot: 1, on: true, value: 0 });
    }

    #[test]
    fn a_fans_menu_flips_direction_and_oscillation_and_picks_a_preset() {
        let mut rig = deck_of(br#"{"cards":[{"kind":"fan","id":"fan.ac","name":"AC","on":true,"speedable":true,"percentage":66,
            "direction":"forward","oscillating":false,"presets":["sleep","breeze"],"preset":"sleep"}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        let Mode::Menu { actions, .. } = rig.machine.mode.clone() else { panic!("its menu") };
        assert_eq!(actions, vec![Action::Back, Action::Switch(false), Action::Direction, Action::Oscillate, Action::Presets]);
        rig.rows(2);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Direction("fan.ac".into(), "reverse".into())]);
        let Card::Fan(card) = &rig.machine.cards.cards[0] else { panic!() };
        assert_eq!(card.direction, Some(Some("reverse".into())));
        rig.press();
        rig.rows(3);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Oscillate("fan.ac".into(), true)]);
        rig.press();
        rig.rows(4);
        assert!(Rig::sends(&rig.press()).is_empty(), "presets: the list");
        assert!(matches!(rig.machine.mode, Mode::FanList { slot: 0, selected: 0 }));
        rig.rows(1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Preset("fan.ac".into(), "breeze".into())]);
        assert!(matches!(rig.machine.mode, Mode::FanSet { slot: 0, on: true, .. }));
        let Card::Fan(card) = &rig.machine.cards.cards[0] else { panic!() };
        assert_eq!(card.preset.as_deref(), Some("breeze"));
    }

    /// An alarm card (Alarmo's, wanting a code only to disarm, as the
    /// Nest's own) in `state`, with what else it says.
    fn alarm_json(state: &str, extra: &str) -> String {
        let code = if state == "disarmed" { "null" } else { r#""number""# };
        format!(r#"{{"cards":[{{"kind":"alarm","id":"alarm_control_panel.house","name":"House","state":"{state}",
            "modes":[{{"mode":"home","name":"Home"}},{{"mode":"away","name":"Going out"}}],"code":{code},
            "code_length":4,"can_force":true{extra}}}]}}"#)
    }

    fn alarm(state: &str, extra: &str) -> Cards {
        Cards::parse(alarm_json(state, extra).as_bytes()).unwrap()
    }

    /// The alarm opened from its card: a press on the cards only opens it.
    fn alarm_rig(state: &str, extra: &str) -> Rig {
        let mut rig = deck_of(alarm_json(state, extra).as_bytes());
        rig.turn(CARD_STEP);
        assert_eq!(rig.machine.mode, Mode::Chooser(1));
        assert!(Rig::sends(&rig.press()).is_empty(), "nothing done from the cards");
        assert_eq!(rig.machine.mode, Mode::AlarmView { slot: 0 });
        rig
    }

    impl Rig {
        /// Turns the code pad's marker to each digit of `code` and presses.
        fn enter(&mut self, code: &str) -> Vec<Effect> {
            let mut out = Vec::new();
            for digit in code.chars() {
                let at = match &self.machine.mode {
                    Mode::AlarmPad { at, .. } | Mode::SettingsPad { at, .. } => *at,
                    mode => panic!("not on the pad: {mode:?}"),
                };
                let to = DIGITS.iter().position(|d| *d == digit).unwrap() as i32;
                self.now += TURN_KEPT;
                self.rows(to - at as i32);
                out.extend(self.press());
            }
            out
        }

        /// Presses `times` times where the marker is.
        fn enter_unchecked(&mut self, times: usize) -> Vec<Effect> {
            (0..=times).flat_map(|_| self.press()).collect()
        }

        fn answer(&mut self, json: &str) -> Vec<Effect> {
            let mut out = vec![];
            self.machine.alarm_result(AlarmResult::parse(json.as_bytes()).unwrap(), self.now, &mut out);
            out
        }
    }

    /// A deck with a Settings PIN of 1234 (salt 00ff), and `extra`.
    fn locked_deck(extra: &str) -> Rig {
        deck_of(format!(r#"{{"cards":[{{"kind":"climate","id":"climate.k","name":"K"}}],"settings_lock":
            {{"salt":"00ff","hash":"60dfb59aeea14604cda73d3d6d1d95f4fbf93cb8dad2d5d4b4ae93ae28c4e330","length":4}}{extra}}}"#).as_bytes())
    }

    #[test]
    fn a_settings_pin_guards_settings_and_locks_after_five_wrong_tries() {
        let mut rig = locked_deck("");
        let settings = rig.machine.place(Slot::Settings);
        rig.machine.go(Mode::Chooser(settings), &mut vec![]);
        rig.press();
        assert!(matches!(rig.machine.mode, Mode::SettingsPad { .. }), "the PIN first: {:?}", rig.machine.mode);
        rig.enter("1235");
        assert!(matches!(&rig.machine.mode, Mode::SettingsPad { entered, .. } if entered.0.is_empty()), "wrong: cleared");
        assert_eq!(rig.machine.settings_note.as_deref(), Some("Not accepted · 4 tries left"));
        rig.enter("12");
        rig.long();
        rig.enter("34");
        assert!(matches!(rig.machine.mode, Mode::SettingsPad { .. }), "held: rubbed out one digit, so 134 isn't in");
        rig.enter("4");
        assert_eq!(rig.machine.mode, Mode::SettingsPad { at: 3, entered: Code::default(), then: Box::new(Mode::Settings { selected: 0 }) },
                   "1344: wrong again");
        rig.enter("1234");
        assert_eq!(rig.machine.mode, Mode::Settings { selected: 0 }, "right: Settings");
        rig.machine.go(Mode::Chooser(settings), &mut vec![]);
        rig.press();
        assert!(matches!(rig.machine.mode, Mode::SettingsPad { .. }), "back at the cards, it asks again");
        for _ in 0..SETTINGS_TRIES {
            rig.enter("9999");
        }
        assert!(rig.machine.settings_locked(rig.now), "five wrong: locked");
        rig.enter_unchecked(0);
        assert!(matches!(&rig.machine.mode, Mode::SettingsPad { entered, .. } if entered.0.is_empty()), "locked: presses do nothing");
        rig.now += SETTINGS_LOCKOUT;
        rig.enter("1234");
        assert_eq!(rig.machine.mode, Mode::Settings { selected: 0 }, "after the lockout");
    }

    #[test]
    fn without_a_pin_settings_opens_and_hidden_it_leaves_the_deck() {
        let mut rig = deck_of(br#"{"cards":[{"kind":"climate","id":"climate.k","name":"K"}]}"#);
        let settings = rig.machine.place(Slot::Settings);
        rig.machine.go(Mode::Chooser(settings), &mut vec![]);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Settings { selected: 0 }, "as before");
        let rig = locked_deck(r#","show_settings":false"#);
        assert!(!rig.machine.deck().contains(&Slot::Settings));
        let rig = deck_of(br#"{"cards":[{"kind":"climate","id":"climate.k","name":"K"}],"show_thermostat":false,"show_settings":false}"#);
        assert_eq!(rig.machine.deck(), vec![Slot::Card(0)]);
    }

    fn pad(arm: Option<u8>, at: u8, entered: &str) -> Mode {
        Mode::AlarmPad { slot: 0, arm, at, entered: Code(entered.into()) }
    }

    #[test]
    fn an_alarm_arms_from_its_modes_without_a_code_when_it_wants_none() {
        let mut rig = alarm_rig("disarmed", "");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::AlarmModes { slot: 0, selected: 0 }, "its modes, on Back");
        rig.rows(5);
        assert_eq!(rig.machine.mode, Mode::AlarmModes { slot: 0, selected: 2 }, "Back, then its two modes: it stops there");
        let sent = Rig::sends(&rig.press());
        assert_eq!(sent, vec![Command::AlarmArm { id: "alarm_control_panel.house".into(), mode: "away".into(), code: None,
                                                   force: false }]);
        assert_eq!(rig.machine.mode, Mode::AlarmView { slot: 0 });
        assert!(rig.machine.alarm_wait.is_some(), "waiting for Home Assistant");
        rig.answer(r#"{"alarm":"alarm_control_panel.house","ok":true}"#);
        assert!(rig.machine.alarm_wait.is_none());
    }

    #[test]
    fn an_armed_alarm_disarms_with_its_code_from_the_pad() {
        let mut rig = alarm_rig("armed_away", "");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::AlarmModes { slot: 0, selected: 0 }, "its options: Back, Disarm");
        rig.rows(5);
        assert_eq!(rig.machine.mode, Mode::AlarmModes { slot: 0, selected: 1 });
        rig.press();
        assert_eq!(rig.machine.mode, pad(None, PAD_START, ""), "Disarm: the pad, on 5");
        rig.turn(-ROW_STEP * 9);
        assert_eq!(rig.machine.mode, pad(None, 0, ""), "it stops at 1");
        rig.enter("12");
        assert_eq!(rig.machine.mode, pad(None, 1, "12"));
        rig.long();
        assert_eq!(rig.machine.mode, pad(None, 1, "1"), "a long press rubs out a digit");
        let sent = Rig::sends(&rig.enter("234"));
        assert_eq!(sent, vec![Command::AlarmDisarm { id: "alarm_control_panel.house".into(), code: Some(Code("1234".into())) }],
                   "the fourth digit sends it");
        rig.turn(ROW_STEP);
        assert_eq!(rig.machine.mode, pad(None, 3, "1234"), "waiting, the pad holds still");
        rig.answer(r#"{"alarm":"alarm_control_panel.house","ok":true}"#);
        assert_eq!(rig.machine.mode, Mode::AlarmView { slot: 0 });
    }

    #[test]
    fn a_code_not_accepted_clears_the_pad_and_too_many_lock_it() {
        let mut rig = alarm_rig("armed_home", "");
        rig.press();
        rig.rows(1);
        rig.press();
        rig.enter("9999");
        rig.answer(r#"{"alarm":"alarm_control_panel.house","ok":false,"error":"rejected","tries":2}"#);
        assert_eq!(rig.machine.mode, pad(None, 8, ""));
        assert_eq!(rig.machine.alarm_note.as_ref().map(|n| n.0.as_str()), Some("Not accepted · 2 tries left"));
        rig.enter("9999");
        rig.answer(r#"{"alarm":"alarm_control_panel.house","ok":false,"error":"locked","locked_for":30}"#);
        assert!(rig.machine.locked(rig.now));
        assert!(Rig::sends(&rig.press()).is_empty() && rig.machine.mode == pad(None, 8, ""), "locked: presses do nothing");
        rig.wait(Duration::from_secs(31));
        assert!(!rig.machine.locked(rig.now));
        assert_eq!(rig.machine.mode, Mode::Home, "left alone, the pad times out as any screen does");
    }

    #[test]
    fn without_its_length_a_tick_after_0_sends_the_code() {
        let json = alarm_json("armed_away", "").replace(r#""code_length":4,"#, "");
        let mut rig = deck_of(json.as_bytes());
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        rig.rows(1);
        rig.press();
        rig.enter("12345");
        assert_eq!(rig.machine.pad_positions(0), 11);
        rig.now += TURN_KEPT;
        let sent = Rig::sends(&{ rig.rows(10); rig.press() });
        assert_eq!(sent, vec![Command::AlarmDisarm { id: "alarm_control_panel.house".into(), code: Some(Code("12345".into())) }]);
    }

    #[test]
    fn the_entry_delay_takes_the_screen_into_the_pad_and_going_off_shows_it() {
        let mut rig = Rig::with(alarm("armed_away", ""));
        rig.lit = false;
        rig.machine.set_cards(alarm("pending", r#","delay":{"ends":2000000000,"seconds":30}"#), &mut vec![]);
        let out = rig.tick();
        assert!(out.contains(&Effect::WakeDisplay), "the dark display lit");
        assert_eq!(rig.machine.mode, pad(None, PAD_START, ""));
        rig.lit = true;
        rig.wait(Duration::from_secs(60));
        assert_eq!(rig.machine.mode, pad(None, PAD_START, ""), "it doesn't time out while the delay runs");
        rig.machine.set_cards(alarm("triggered", r#","sensors":["Front door"]"#), &mut vec![]);
        rig.tick();
        assert_eq!(rig.machine.mode, pad(None, PAD_START, ""), "already at the pad: it stays");
        rig.long();
        assert_eq!(rig.machine.mode, Mode::AlarmView { slot: 0 });
        rig.machine.set_cards(alarm("disarmed", ""), &mut vec![]);
        rig.wait(CARD_IDLE + SNAP);
        assert_eq!(rig.machine.mode, Mode::Home, "dealt with: it times out as any card does");
    }

    #[test]
    fn a_door_open_asks_to_arm_anyway_with_the_code_already_entered() {
        let json = alarm_json("disarmed", "").replace(r#""code":null"#, r#""code":"number""#);
        let mut rig = deck_of(json.as_bytes());
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        rig.rows(1);
        rig.press();
        assert_eq!(rig.machine.mode, pad(Some(0), PAD_START, ""), "a code to arm: the pad");
        rig.enter("1234");
        rig.answer(r#"{"alarm":"alarm_control_panel.house","ok":false,"error":"open_sensors","sensors":["Back door"]}"#);
        assert_eq!(rig.machine.mode, Mode::AlarmOpen { slot: 0, arm: 0 });
        assert_eq!(rig.machine.alarm_open, vec!["Back door".to_owned()]);
        let sent = Rig::sends(&rig.press());
        assert_eq!(sent, vec![Command::AlarmArm { id: "alarm_control_panel.house".into(), mode: "home".into(),
                                                   code: Some(Code("1234".into())), force: true }]);
    }

    #[test]
    fn an_open_card_without_a_switch_ignores_a_hold_and_leaves_by_its_back() {
        let mut rig = alarm_rig("armed_away", "");
        assert!(rig.long().is_empty() && rig.machine.mode == Mode::AlarmView { slot: 0 }, "held: nothing");
        rig.press();
        assert!(rig.long().iter().all(|e| *e == Effect::Click), "its options: a hold closes them");
        assert_eq!(rig.machine.mode, Mode::AlarmView { slot: 0 });
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "Back: to the cards");
        let mut rig = deck_of(br#"{"cards":[{"kind":"camera","id":"camera.front","name":"Front"}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        assert!(rig.long().is_empty() && rig.machine.mode == Mode::Camera { slot: 0 }, "a camera: nothing");
    }

    #[test]
    fn a_value_sent_shows_on_its_card_until_home_assistant_catches_up() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 3);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 30 });
        for _ in 0..10 {
            rig.turn(VALUE_STEP);
        }
        let sent = Rig::sends(&rig.wait(SEND_EVERY));
        assert_eq!(sent, vec![Command::Volume("media_player.speaker".into(), 40)]);
        rig.machine.sent(&sent[0], rig.now);
        let volume = |rig: &Rig| match &rig.machine.cards.cards[2] { Card::Media(m) => m.volume, _ => None };
        assert_eq!(volume(&rig), Some(40), "its card shows it at once");
        rig.machine.set_cards(cards(), &mut vec![]);
        assert_eq!(volume(&rig), Some(40), "an older report from Home Assistant doesn't put it back");
        rig.wait(EXPECT);
        rig.machine.set_cards(cards(), &mut vec![]);
        assert_eq!(volume(&rig), Some(30), "after a while, Home Assistant's word stands");
        rig.machine.sent(&Command::Brightness("light.lamp".into(), 20), rig.now);
        rig.machine.sent(&Command::Off("light.lamp".into()), rig.now);
        rig.machine.set_cards(cards(), &mut vec![]);
        let lamp = match &rig.machine.cards.cards[0] { Card::Lights(c) => c.lights[0].clone(), _ => unreachable!() };
        assert!(!lamp.on, "off after a brightness: off stands, not the brightness");
    }

    #[test]
    fn an_alarm_can_wait_on_its_card_rather_than_take_the_screen() {
        let mut rig = Rig::with(alarm("armed_away", r#","takeover":false"#));
        rig.machine.set_cards(alarm("triggered", r#","takeover":false"#), &mut vec![]);
        let out = rig.tick();
        assert!(!out.contains(&Effect::WakeDisplay) && rig.machine.mode == Mode::Home, "left as it was");
        let mut rig = Rig::with(alarm("armed_away", ""));
        rig.machine.set_cards(alarm("triggered", ""), &mut vec![]);
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::AlarmView { slot: 0 }, "by default, going off takes the screen");
    }

    #[test]
    fn an_alarm_code_is_never_printed() {
        assert_eq!(format!("{:?}", pad(None, 0, "1234")), "AlarmPad { slot: 0, arm: None, at: 0, entered: Code(4 digits) }");
        let command = Command::AlarmDisarm { id: "alarm_control_panel.house".into(), code: Some(Code("1234".into())) };
        assert_eq!(command.payload()["code"], "1234");
        assert!(!command.logged().to_string().contains("1234"));
    }

    #[test]
    fn a_thermostat_s_presets_are_a_list_and_a_speaker_s_tracks_are_in_its_menu() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"climate","id":"climate.kitchen","name":"Kitchen","target":19,"presets":["eco","away"]},
            {"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":30}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. } if actions[1..] == [Action::Choose(ClimateChoice::Preset)]));
        rig.rows(1);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::Preset, selected: 0 });
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Climate("climate.kitchen".into(), ClimateChoice::Preset, "eco".into())]);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 19.0 }, "still on its card");
        assert!(matches!(rig.machine.card(0), Some(Card::Climate(c)) if c.active_preset() == Some("eco")), "its dial says so");

        let mut rig = deck_of(br#"{"cards":[
            {"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":30}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        rig.rows(3);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Next("media_player.speaker".into())]);
        assert!(matches!(rig.machine.mode, Mode::Volume { .. }), "back to its volume");
    }

    #[test]
    fn an_air_conditioner_s_mode_fan_preset_and_swings_are_lists_off_its_menu() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"climate","id":"climate.ac","name":"AC","mode":"cool","target":22,"presets":["away","boost"],
             "preset_modes":["none","away","boost"],"preset":"none",
             "modes":["off","cool","dry","fan_only"],"fan_modes":["auto","low","high"],"fan_mode":"auto",
             "swing_modes":["off","swing"],"swing_mode":"off",
             "swing_horizontal_modes":["off","swing","left"],"swing_horizontal_mode":"swing"}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        let Mode::Menu { actions, .. } = rig.machine.mode.clone() else { panic!("its menu") };
        assert_eq!(actions[1..], ClimateChoice::ALL.map(Action::Choose));
        rig.rows(2);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::Fan, selected: 0 }, "on the speed it's at");
        rig.turn(2 * ROW_STEP);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Climate("climate.ac".into(), ClimateChoice::Fan, "high".into())]);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 22.0 }, "back to its dial");
        rig.press();
        rig.rows(1);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::Mode, selected: 1 }, "on cool");
        rig.turn(ROW_STEP);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Climate("climate.ac".into(), ClimateChoice::Mode, "dry".into())]);
        assert_eq!(Command::Climate("climate.ac".into(), ClimateChoice::Mode, "dry".into()).payload(),
                   serde_json::json!({"id": "climate.ac", "action": "hvac_mode", "option": "dry"}));
        // Its presets, none among them, on the one it's in.
        rig.press();
        rig.rows(3);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::Preset, selected: 0 }, "on none");
        rig.turn(ROW_STEP);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Climate("climate.ac".into(), ClimateChoice::Preset, "away".into())]);
        assert!(matches!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), .. }), "still on its card");
        assert!(matches!(rig.machine.card(0), Some(Card::Climate(c)) if c.active_preset() == Some("away")));
        // Swing and horizontal swing.
        rig.press();
        rig.rows(4);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::Swing, selected: 0 });
        rig.turn(ROW_STEP);
        let sent = rig.press();
        assert_eq!(Rig::sends(&sent), vec![Command::Climate("climate.ac".into(), ClimateChoice::Swing, "swing".into())]);
        assert_eq!(Command::Climate("climate.ac".into(), ClimateChoice::Swing, "swing".into()).payload()["action"], "swing_mode");
        rig.press();
        rig.rows(5);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::SwingHorizontal, selected: 1 });
        rig.turn(ROW_STEP);
        assert_eq!(Command::Climate("climate.ac".into(), ClimateChoice::SwingHorizontal, "left".into()).payload()["action"],
                   "swing_horizontal_mode");
        assert_eq!(Rig::sends(&rig.press()),
                   vec![Command::Climate("climate.ac".into(), ClimateChoice::SwingHorizontal, "left".into())]);
        // Back on the last row: no command.
        rig.press();
        rig.rows(1);
        rig.press();
        rig.turn(10 * ROW_STEP);
        assert!(Rig::sends(&rig.press()).is_empty());
    }

    #[test]
    fn an_air_conditioner_s_dial_turns_and_asks_for_a_mode_as_the_nest_s_does() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"climate","id":"climate.ac","name":"AC","mode":"cool","target":22,"current":24,
             "modes":["off","cool","heat","dry"]}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 22.0 });
        assert!(Rig::sends(&rig.turn(CLIMATE_STEP * 2)).is_empty(), "nothing sent while the ring turns");
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 23.0 }, "a step a turn, as the Nest's");
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Temperature("climate.ac".into(), 23.0)], "the press sends it first");
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. } if actions[1..] == [Action::Choose(ClimateChoice::Mode)]));
        // Off: a turn asks for a mode; its first row turns it on.
        rig.rows(1);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Card(0), list: ClimateChoice::Mode, selected: 1 }, "on cool");
        rig.rows(-1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Climate("climate.ac".into(), ClimateChoice::Mode, "off".into())]);
        assert!(Rig::sends(&rig.turn(PROMPT_TURN)).is_empty());
        assert_eq!(rig.machine.mode, Mode::Prompt { of: Dial::Card(0), target: 23.0, selected: PROMPT_ON });
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Climate("climate.ac".into(), ClimateChoice::Mode, "heat".into())],
                   "heat, as the Nest's: it can");
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 23.0 });
    }

    #[test]
    fn a_climate_in_a_mode_without_a_temperature_has_nothing_to_turn() {
        let mut rig = deck_of(br#"{"cards":[
            {"kind":"climate","id":"climate.ac","name":"AC","mode":"fan_only","modes":["off","cool","fan_only"]}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        let before = rig.machine.mode.clone();
        assert!(Rig::sends(&rig.turn(4 * CLIMATE_STEP)).is_empty());
        assert_eq!(rig.machine.mode, before);
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. } if actions[1..] == [Action::Choose(ClimateChoice::Mode)]),
                "only its modes");
    }

    #[test]
    fn a_light_group_s_menu_lists_its_lights_to_switch() {
        let mut rig = deck_of(br#"{"cards":[{"kind":"lights","name":"Bedroom","lights":[
            {"id":"light.bedroom","name":"Bedroom","on":true,"dimmable":true,"brightness":50}],
            "members":[{"id":"light.lamp","name":"Lamp","on":true},{"id":"light.ceiling","name":"Ceiling","on":false}]}]}"#);
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        let Mode::Menu { actions, .. } = rig.machine.mode.clone() else { panic!() };
        assert_eq!(actions.last(), Some(&Action::Members));
        rig.rows(actions.len() as i32 - 1);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Members { slot: 0, selected: 0 });
        rig.rows(1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::On("light.ceiling".into())], "each switched");
        rig.rows(1);
        rig.press();
        assert!(matches!(rig.machine.mode, Mode::LightDim { .. }), "Back: the group's dimmer");
    }

    #[test]
    fn coming_near_shows_the_glance_if_asked_for_and_a_touch_wakes() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[{"kind":"climate","id":"climate.k","name":"K"}],
            "glance":{"offset":0}}"#).unwrap());
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.lit = true;
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::Glance, "lit by itself: the glance");
        rig.turn(CARD_STEP);
        assert_eq!(rig.machine.mode, Mode::Chooser(0), "a touch: what waking shows, the turn taken by it");
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.lit = true;
        rig.tick();
        rig.wait(GLANCE_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home, "untouched, it goes");
    }

    #[test]
    fn the_turn_that_wakes_onto_a_dial_stops_there_until_the_hand_pauses() {
        // From dark and from the glance, waking to the kitchen's dial (#25).
        for glance in [false, true] {
            let mut rig = Rig::with(Cards::parse(format!(r#"{{"cards":[
                {{"kind":"climate","id":"climate.kitchen","name":"Kitchen","target":19,"min":7,"max":30,"step":0.5}}],
                {}"wake":0}}"#, if glance { r#""glance":{"offset":0},"# } else { "" }).as_bytes()).unwrap());
            rig.lit = false;
            rig.wait(Duration::from_secs(5));
            if glance {
                rig.lit = true;
                rig.tick();
                assert_eq!(rig.machine.mode, Mode::Glance);
            }
            let woke = rig.turn(CLIMATE_CLICK);
            assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 19.0 }, "glance {glance}: woken onto the dial");
            assert!(!woke.contains(&Effect::Hold(false)), "the ring stays held");
            rig.lit = true;
            for _ in 0..10 {
                rig.turn(CLIMATE_STEP);
            }
            assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 19.0 }, "glance {glance}: the same turn sets nothing");
            rig.wait(GESTURE);
            rig.turn(CLIMATE_STEP);
            assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(0), target: 19.5 }, "glance {glance}: after a pause, a turn sets it");
        }
    }

    #[test]
    fn the_turn_that_wakes_onto_the_cards_carries_on_through_them() {
        let mut rig = Rig::with(cards());
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.turn(CARD_STEP / 4);
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.wait(Duration::from_secs(1));
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "the same turn moves on to the next card");
    }

    /// A rig whose screen patch lets the UI hold the display at rest.
    fn holding(cards: Cards) -> (Rig, Vec<Effect>) {
        let mut rig = Rig::with(cards);
        let mut out = vec![];
        rig.machine.set_rests(true, &mut out);
        (rig, out)
    }

    #[test]
    fn held_at_rest_the_display_is_never_handed_back_to_nlclient_s_dial() {
        let (mut rig, out) = holding(cards());
        assert_eq!(out, vec![Effect::Own(true)], "at rest, held");
        assert!(rig.machine.resting() && rig.machine.position().is_none(), "black, nlclient's timing putting it out");
        rig.turn(CARD_STEP);
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)) && !rig.machine.resting(), "the cards keep it lit");
        let out = rig.wait(CARD_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home);
        assert!(!out.contains(&Effect::Own(false)), "left alone: dark, not the Nest's dial");
        assert!(rig.machine.owns() && rig.machine.resting());
        rig.turn(CARD_STEP / 4);
        assert!(rig.machine.position().is_some() && !rig.machine.resting(), "a turn on the lit display: the cards follow");
    }

    #[test]
    fn a_glance_tried_from_the_panel_shows_for_a_while_then_the_saved_one() {
        let (mut rig, _) = holding(Cards::parse(br#"{"cards":[{"kind":"climate","id":"climate.k","name":"K"}],
            "glance":{"offset":0}}"#).unwrap());
        rig.lit = false;
        let tried: Glance = serde_json::from_str(r#"{"layout":"analog"}"#).unwrap();
        let mut out = vec![];
        rig.machine.try_glance(Some(tried.clone()), rig.now, false, &mut out);
        assert!(out.contains(&Effect::WakeDisplay), "lit to show it");
        rig.lit = true;
        assert_eq!((rig.machine.mode.clone(), rig.machine.glance()), (Mode::Glance, Some(&tried)));
        assert!(!rig.machine.resting(), "kept lit while it's tried, whoever is or isn't near");
        rig.wait(TRY_SHOWN - Duration::from_secs(1));
        assert_eq!(rig.machine.glance(), Some(&tried), "still trying");
        rig.wait(Duration::from_secs(2));
        assert_eq!(rig.machine.mode, Mode::Glance);
        assert_eq!(rig.machine.glance().map(|g| g.layout), Some(super::super::model::Layout::Clock), "the saved one back");
        assert!(rig.machine.resting(), "and nlclient's own timing again");
        rig.machine.try_glance(Some(tried), rig.now, true, &mut out);
        rig.turn(CARD_STEP);
        rig.tick();
        assert!(rig.machine.glance().is_some_and(|g| g.layout == super::super::model::Layout::Clock), "a touch ends it");
    }

    #[test]
    fn held_at_rest_the_glance_lasts_as_long_as_the_display_is_lit() {
        let (mut rig, _) = holding(Cards::parse(br#"{"cards":[{"kind":"climate","id":"climate.k","name":"K"}],
            "glance":{"offset":0}}"#).unwrap());
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.lit = true;
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::Glance);
        assert!(rig.machine.resting(), "nlclient's own timing, as for Farsight");
        rig.wait(GLANCE_IDLE * 2);
        assert_eq!(rig.machine.mode, Mode::Glance, "still lit: still there");
        rig.lit = false;
        let out = rig.wait(Duration::from_secs(2));
        assert_eq!(rig.machine.mode, Mode::Home);
        assert!(!out.contains(&Effect::Own(false)));
    }

    #[test]
    fn with_nest_s_own_dial_the_display_is_handed_back_at_rest_as_before() {
        let mut rig = Rig::new();
        rig.machine.nest_dial = true;
        let mut out = vec![];
        rig.machine.set_rests(true, &mut out);
        assert!(out.is_empty() && !rig.machine.owns());
    }

    #[test]
    fn a_nest_alert_gets_the_nest_s_screen_and_the_cards_come_back_after() {
        let (mut rig, _) = holding(cards());
        rig.turn(CARD_STEP);
        let mut out = vec![];
        rig.machine.nest_alert(rig.now, &mut out);
        assert_eq!(rig.machine.mode, Mode::Native);
        assert!(out.contains(&Effect::Own(false)) && out.contains(&Effect::Hold(false)) && out.contains(&Effect::WakeDisplay));
        rig.dial = false;
        rig.wait(NATIVE_IDLE * 2);
        assert_eq!(rig.machine.mode, Mode::Native, "while the alert shows");
        rig.dial = true;
        let out = rig.wait(NATIVE_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home);
        assert!(out.contains(&Effect::Own(true)), "its dial again: held, dark");
        let mut out = vec![];
        rig.machine.nest_alert(rig.now, &mut out);
        rig.machine.nest_alert(rig.now, &mut out);
        assert_eq!(out.iter().filter(|e| **e == Effect::Own(false)).count(), 1, "once");
    }

    fn presence(far: &str, near: &str) -> Cards {
        Cards::parse(format!(r#"{{"cards":[{{"kind":"climate","id":"climate.k","name":"K"}}],
            "glance":{{"offset":0}},"presence":{{"far":"{far}","near":"{near}"}},"card_idle":10}}"#).as_bytes()).unwrap()
    }

    #[test]
    fn across_the_room_the_glance_and_close_up_what_waking_shows() {
        let (mut rig, _) = holding(presence("glance", "wake"));
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        let mut out = vec![];
        rig.machine.sensed(Sensor::Motion, rig.now, false, &mut out);
        assert!(out.is_empty() && rig.machine.mode == Mode::Home, "the PIR alone lights nothing: nlclient's Farsight does");
        rig.lit = true;
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::Glance, "lit across the room: the glance");
        rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)), "close: the cards, untouched");
        for _ in 0..30 {
            rig.wait(Duration::from_secs(1));
            rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
        }
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)), "they stay while someone's close");
        rig.wait(Duration::from_secs(11));
        assert_eq!(rig.machine.mode, Mode::Glance, "left alone, still lit: the glance (card_idle 10 s), not black");
        rig.lit = false;
        rig.wait(Duration::from_secs(1));
        assert_eq!(rig.machine.mode, Mode::Home);
    }

    #[test]
    fn motion_on_a_lit_black_display_brings_the_glance_back() {
        let (mut rig, _) = holding(presence("glance", "wake"));
        assert_eq!(rig.machine.mode, Mode::Home);
        let mut out = vec![];
        rig.machine.sensed(Sensor::Motion, rig.now, false, &mut out);
        assert_eq!(rig.machine.mode, Mode::Home, "dark: nlclient's Farsight lights it, and the glance shows then");
        rig.machine.sensed(Sensor::Motion, rig.now, true, &mut out);
        assert_eq!(rig.machine.mode, Mode::Glance, "lit and black: the glance");
        let (mut rig, _) = holding(presence("dark", "wake"));
        rig.machine.sensed(Sensor::Motion, rig.now, true, &mut out);
        assert_eq!(rig.machine.mode, Mode::Home, "across the room stays dark, as asked");
    }

    #[test]
    fn close_up_lights_a_dark_display_and_across_the_room_can_stay_dark() {
        let (mut rig, _) = holding(presence("dark", "wake"));
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        let mut out = vec![];
        rig.machine.sensed(Sensor::Near, rig.now, false, &mut out);
        assert!(out.contains(&Effect::WakeDisplay) && matches!(rig.machine.mode, Mode::Chooser(_)));
        let (mut rig, _) = holding(presence("dark", "none"));
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.lit = true;
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::Home, "lit across the room: black, as asked");
        rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
        assert_eq!(rig.machine.mode, Mode::Home, "close: nothing, as asked");
    }

    #[test]
    fn staying_dark_turns_the_backlight_off_until_something_shows() {
        let (mut rig, _) = holding(presence("dark", "wake"));
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        assert!(!rig.machine.backlight_off());
        rig.lit = true;
        rig.tick();
        assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "lit across the room: dark, backlight off");
        let mut out = vec![];
        rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)) && !rig.machine.backlight_off(), "close: the cards, lit");
        // Lit again across the room, then a hand on the ring.
        rig.lit = false;
        rig.wait(Duration::from_secs(30));
        rig.lit = true;
        rig.wait(Duration::from_secs(3));
        assert!(rig.machine.backlight_off());
        rig.input(Input::Turn(10));
        assert!(!rig.machine.backlight_off(), "a turn shows something");
        // Put out by nlclient: the backlight goes back on for its next light.
        let (mut rig, _) = holding(presence("dark", "none"));
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.lit = true;
        rig.tick();
        rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
        assert!(rig.machine.backlight_off(), "close up, nothing: still dark");
        rig.lit = false;
        rig.tick();
        assert!(!rig.machine.backlight_off());
        let (mut rig, _) = holding(presence("glance", "wake"));
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        rig.lit = true;
        rig.tick();
        assert!(!rig.machine.backlight_off(), "the glance: lit");
    }

    #[test]
    fn lighting_by_itself_wakes_to_the_cards_too() {
        let mut rig = Rig::new();
        rig.lit = false;
        rig.wait(Duration::from_secs(5));
        assert_eq!(rig.machine.mode, Mode::Home);
        // Someone comes near: the Nest lights its display itself.
        rig.lit = true;
        let out = rig.tick();
        assert_eq!(out, vec![Effect::Own(true)], "no wake asked for: it is lit");
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        assert!(rig.machine.woke && rig.machine.hint);
        rig.wait(CARD_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home, "left, back to the dial");
        rig.wait(Duration::from_secs(5));
        assert_eq!(rig.machine.mode, Mode::Home, "and it stays there while lit");
    }

    #[test]
    fn a_woken_display_has_time_to_light() {
        let mut rig = Rig::new();
        rig.lit = false;
        rig.press();
        assert!(!rig.wait(LIGHTING - Duration::from_millis(100)).contains(&Effect::Own(false)),
                "still lighting: the cards stay");
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        assert!(rig.wait(Duration::from_millis(200)).contains(&Effect::Own(false)), "dark after that: it went out");
        let mut rig = Rig::with(cards_waking(r#""thermostat""#));
        rig.lit = false;
        rig.press();
        rig.wait(LIGHTING - Duration::from_millis(100));
        assert_eq!(rig.machine.mode, Mode::Native, "nor does the thermostat, woken onto");
    }

    #[test]
    fn waking_to_what_home_assistant_chose() {
        let mut rig = Rig::with(cards_waking(r#""thermostat""#));
        rig.lit = false;
        assert_eq!(rig.press(), vec![Effect::WakeDisplay, Effect::Hold(false)], "the Nest as it was");
        assert_eq!(rig.machine.mode, Mode::Native);
        let mut rig = Rig::with(cards_waking("1"));
        rig.lit = false;
        assert_eq!(rig.press(), vec![Effect::WakeDisplay, Effect::Own(true)]);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 19.0 }, "the card opened");
    }

    #[test]
    fn turning_browses_and_nothing_opens_by_itself() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.wait(SNAP * 8);
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "stopped on a card, it stays a card");
        for index in [2, 3, 4] {
            rig.turn(CARD_STEP);
            assert_eq!(rig.machine.mode, Mode::Chooser(index));
        }
        assert!(Rig::sends(&rig.turn(CARD_STEP)).is_empty());
        assert_eq!(rig.machine.mode, Mode::Chooser(4), "settings is the last: they stop there");
        rig.turn(-CARD_STEP * 9);
        assert_eq!(rig.machine.mode, Mode::Chooser(0), "and at the thermostat, the first");
        assert!(rig.turn(-CARD_STEP).is_empty(), "nothing before it");
        assert!(rig.machine.position().unwrap() >= -(END_GIVE as f32) / CARD_STEP as f32, "past the end: only a little give");
        rig.wait(SNAP * 2);
        assert_eq!(rig.machine.position(), Some(0.0), "and back");
    }

    #[test]
    fn cards_follow_a_turn_and_settle_on_the_nearest() {
        let mut rig = Rig::new();
        assert_eq!(rig.turn(CARD_STEP / 5), vec![Effect::Own(true)], "a turn on the lit dial shows the cards");
        assert_eq!(rig.machine.position(), Some(0.2));
        assert_eq!(rig.wait(SNAP * 2), vec![Effect::Own(false)], "short of halfway: back to the thermostat");
        assert_eq!((rig.machine.mode.clone(), rig.machine.position()), (Mode::Home, Some(0.0)));
        rig.turn(CARD_STEP * 3 / 5);
        rig.wait(SNAP * 2);
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "past halfway: on to the next card");
        assert_eq!(rig.machine.position(), Some(1.0));
        rig.turn(-CARD_STEP * 2 / 5);
        assert!((rig.machine.position().unwrap() - 0.6).abs() < 1e-6, "backwards, towards the thermostat");
        rig.turn(CARD_STEP / 5);
        assert!((rig.machine.position().unwrap() - 0.8).abs() < 1e-6, "and back again, smoothly");
    }

    #[test]
    fn a_press_opens_the_card() {
        let mut rig = Rig::woken();
        assert_eq!(rig.press(), vec![Effect::Own(false), Effect::Hold(false)], "the thermostat: nlclient's ring");
        assert_eq!(rig.machine.mode, Mode::Native);
        assert!(rig.turn(CARD_STEP * 4).is_empty(), "nlclient's turn: the temperature");
        assert_eq!(rig.long(), vec![Effect::Own(true), Effect::Hold(true)], "a long press: the cards again");
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        rig.press();
        assert_eq!(rig.input(Input::NativeBack), vec![Effect::Own(true), Effect::Hold(true)],
                   "Back in nlclient's menu: the cards");
        assert_eq!(rig.machine.mode, Mode::Chooser(0));
        assert!(rig.input(Input::NativeBack).is_empty(), "only from nlclient's screens");
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightList { slot: 0, selected: 0 });
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 4);
        assert!(rig.press().is_empty(), "Settings: our own, the display kept");
        assert_eq!(rig.machine.mode, Mode::Settings { selected: 0 });
    }

    #[test]
    fn more_nest_settings_opens_nlclient_s_and_comes_back_to_ours() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 4);
        rig.press();
        let more = rig.machine.settings().iter().position(|s| *s == Setting::More).unwrap();
        rig.rows(more as i32);
        assert_eq!(rig.press(), vec![Effect::Own(false), Effect::Hold(false), Effect::OpenNestSettings],
                   "nlclient's menu, on to its Settings");
        assert!(rig.machine.settings_open);
        rig.wait(NATIVE_IDLE * 3);
        assert_eq!(rig.machine.mode, Mode::Native, "staying while in its Settings, though its dial shows");
        rig.input(Input::SettingsDone);
        assert_eq!(rig.machine.mode, Mode::Settings { selected: more }, "left: ours again, on More");
        assert!(!rig.machine.settings_open);
        rig.press();
        rig.long();
        assert_eq!(rig.machine.mode, Mode::Settings { selected: more }, "a long press there: ours too");
        rig.long();
        assert_eq!(rig.machine.mode, Mode::Chooser(4), "and back out to the cards");
    }

    fn nest(extra: serde_json::Value) -> Nest {
        let mut state = serde_json::json!({
            "mode": "heat", "action": "idle", "target": 20.0, "current_temperature": 19.5, "preset": "none",
            "temperature_scale": "C", "can_heat": true, "can_cool": false, "has_hot_water_control": true,
            "hot_water_boost": "off", "away_temperature_low": 12.0, "learning_mode": true, "version": "v0.4.9",
            "update": null});
        for (k, v) in extra.as_object().unwrap() {
            state[k] = v.clone();
        }
        Nest::from_state(state.as_object().unwrap())
    }

    fn nest_rig() -> Rig {
        let mut rig = Rig::woken();
        rig.machine.set_nest(nest(serde_json::json!({})));
        rig
    }

    fn sent(effects: &[Effect]) -> Vec<(String, String)> {
        effects.iter().filter_map(|e| match e {
            Effect::Send(Command::Nest(name, arg)) => Some((name.clone(), arg.clone())),
            _ => None,
        }).collect()
    }

    #[test]
    fn the_thermostat_card_sets_its_target_once_the_ring_rests() {
        let mut rig = nest_rig();
        assert!(rig.press().is_empty(), "our own dial: the display and ring kept");
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 });
        rig.turn(CLIMATE_STEP * 3);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 21.5 });
        assert!(sent(&rig.wait(SETTLE / 2)).is_empty(), "not while it turns");
        assert_eq!(sent(&rig.wait(SETTLE)), vec![("target".into(), "21.5".into())]);
        assert_eq!(rig.machine.nest.as_ref().unwrap().card.target, Some(21.5), "its card shows it at once");
        rig.turn(-CLIMATE_STEP * 40);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 9.0 }, "no lower than the Nest goes");
        assert!(rig.long().is_empty() && rig.machine.mode == Mode::Dial { of: Dial::Nest, target: 9.0 },
                "held: nothing, as it has no switch");
        assert_eq!(sent(&rig.press()), vec![("target".into(), "9".into())], "a press sends it, then its menu");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(0), "its menu's Back");
    }

    #[test]
    fn an_open_dial_follows_a_target_set_elsewhere_once_the_ring_rests() {
        let mut rig = nest_rig();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 });
        // Set from a phone while the dial shows.
        rig.machine.set_nest(nest(serde_json::json!({"target": 23.0})));
        rig.wait(FOLLOW_AFTER);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 23.0 });
        // The hand's own setting isn't taken back by the state before it.
        rig.turn(-CLIMATE_STEP * 2);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 22.0 });
        rig.wait(SETTLE);
        rig.machine.set_nest(nest(serde_json::json!({"target": 23.0})));
        rig.wait(FOLLOW_AFTER / 2);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 22.0 }, "too soon after the hand");
        rig.machine.set_nest(nest(serde_json::json!({"target": 22.0})));
        rig.wait(FOLLOW_AFTER * 2);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 22.0 });
    }

    #[test]
    fn an_open_dimmer_follows_home_assistant_after_a_turn_short_of_a_step() {
        let mut rig = Rig::woken();
        let lamp = |on: bool, brightness: u8| Cards::parse(format!(r#"{{"cards":[
            {{"kind":"lights","name":"Bedroom","icon":"","lights":[
                {{"id":"light.lamp","name":"Lamp","on":{on},"dimmable":true,"brightness":{brightness}}},
                {{"id":"switch.fan","name":"Fan","on":false,"dimmable":false}}]}}],
            "wake":"chooser"}}"#).as_bytes()).unwrap();
        rig.machine.set_cards(lamp(true, 100), &mut vec![]);
        rig.machine.mode = Mode::LightDim { slot: 0, light: 0, on: true, value: 100 };
        // The hand turns a little, not a whole step, and lets go.
        rig.turn(-3);
        rig.wait(FOLLOW_AFTER);
        rig.machine.set_cards(lamp(true, 40), &mut vec![]);
        rig.wait(FOLLOW_AFTER);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 40 }, "set elsewhere: 40%");
        rig.machine.set_cards(lamp(false, 40), &mut vec![]);
        rig.wait(FOLLOW_AFTER);
        assert!(matches!(rig.machine.mode, Mode::LightDim { on: false, .. }), "and off");
    }

    #[test]
    fn a_change_made_elsewhere_while_the_ring_turned_shows_at_once() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 3);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 30 });
        for _ in 0..10 {
            rig.turn(VALUE_STEP);
        }
        let sent = Rig::sends(&rig.wait(SEND_EVERY));
        assert_eq!(sent, vec![Command::Volume("media_player.speaker".into(), 40)]);
        rig.machine.sent(&sent[0], rig.now);
        // A phone sets 15 straight after; Home Assistant reports it.
        let phone = speaker;
        rig.machine.set_cards(phone(30), &mut vec![]);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 40 }, "Home Assistant not caught up yet: the hand's stands");
        rig.machine.set_cards(phone(15), &mut vec![]);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 15 }, "off the way it was going: the phone's, at once");
        rig.machine.set_cards(phone(15), &mut vec![]);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 15 });
    }

    #[test]
    fn home_assistant_catching_up_on_a_turn_is_not_taken_for_a_change_elsewhere() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 3);
        rig.press();
        for value in [35, 40, 45] {
            rig.machine.sent(&Command::Volume("media_player.speaker".into(), value), rig.now);
        }
        for report in [30, 35, 40, 36] {
            rig.machine.set_cards(speaker(report), &mut vec![]);
            let volume = match &rig.machine.cards.cards[2] { Card::Media(m) => m.volume, _ => None };
            assert_eq!(volume, Some(45), "{report} is on the way: the hand's 45 stands");
        }
        // A change elsewhere within the way can't be told: it shows once the sent value stops standing.
        rig.wait(EXPECT + FOLLOW_AFTER);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 36 });
        // A dimmer: turned down from 60, then switched off on a phone.
        let mut rig = Rig::woken();
        rig.machine.mode = Mode::LightDim { slot: 0, light: 0, on: true, value: 50 };
        rig.machine.sent(&Command::Brightness("light.lamp".into(), 50), rig.now);
        rig.machine.set_cards(lamp_at(true, 55), &mut vec![]);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 50 }, "55 is on the way");
        rig.machine.set_cards(lamp_at(false, 50), &mut vec![]);
        assert!(matches!(rig.machine.mode, Mode::LightDim { on: false, .. }), "off elsewhere shows at once");
    }

    #[test]
    fn an_open_climate_dial_and_volume_follow_home_assistant() {
        let mut rig = Rig::woken();
        let changed = |target: f64, volume: u8| Cards::parse(format!(r#"{{"cards":[
            {{"kind":"lights","name":"Bedroom","icon":"","lights":[
                {{"id":"light.lamp","name":"Lamp","on":true,"dimmable":true,"brightness":60}},
                {{"id":"switch.fan","name":"Fan","on":false,"dimmable":false}}]}},
            {{"kind":"climate","id":"climate.kitchen","name":"Kitchen","target":{target},"min":7,"max":30,"step":0.5}},
            {{"kind":"media","id":"media_player.speaker","name":"Speaker","state":"playing","volume":{volume}}}],
            "wake":"chooser"}}"#).as_bytes()).unwrap();
        rig.machine.mode = Mode::Dial { of: Dial::Card(1), target: 19.0 };
        rig.machine.set_cards(changed(21.0, 30), &mut vec![]);
        rig.wait(FOLLOW_AFTER);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 21.0 });
        rig.machine.mode = Mode::Volume { slot: 2, value: 30 };
        rig.machine.set_cards(changed(21.0, 55), &mut vec![]);
        rig.wait(FOLLOW_AFTER);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 55 });
    }

    #[test]
    fn the_thermostat_s_own_dial_stops_at_its_limits_from_home_assistant() {
        let mut rig = nest_rig();
        let limited = Cards::parse(br#"{"cards":[],"thermostat_limits":{"temperature":[16,22],"unit":"\u00b0C"}}"#).unwrap();
        rig.machine.set_cards(limited, &mut vec![]);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 });
        rig.turn(CLIMATE_STEP * 40);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 22.0 }, "no higher than its limit");
        rig.turn(-CLIMATE_STEP * 40);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 16.0 }, "no lower than its limit");
        // The Nest's state coming again keeps them; the cards without them take them off.
        rig.machine.set_nest(nest(serde_json::json!({"current_temperature": 18.0})));
        assert_eq!(rig.machine.nest.as_ref().map(|n| (n.card.min, n.card.max)), Some((16.0, 22.0)));
        rig.machine.set_cards(Cards::parse(br#"{"cards":[]}"#).unwrap(), &mut vec![]);
        assert_eq!(rig.machine.nest.as_ref().map(|n| (n.card.min, n.card.max)), Some((9.0, 32.0)));
    }

    #[test]
    fn the_thermostat_s_ring_clicks_once_a_step_and_its_mark_follows_the_hand() {
        let mut rig = nest_rig();
        rig.press();
        let effects = rig.input_with_clicks(Input::Turn(CLIMATE_CLICK));
        assert!(effects.is_empty(), "between steps: no click, nothing sent: {effects:?}");
        assert_eq!((&rig.machine.mode, rig.machine.dial_offset), (&Mode::Dial { of: Dial::Nest, target: 20.0 }, 0.5),
                   "still 20, the mark half way to the next step");
        assert!(sent(&rig.wait(SETTLE * 2)).is_empty(), "nothing sent");
        assert_eq!(rig.machine.dial_offset, 0.5, "at rest, the mark stays where the hand left it");
        assert_eq!(rig.input_with_clicks(Input::Turn(CLIMATE_CLICK)), vec![Effect::Click], "a whole step: a click");
        assert!(rig.input_with_clicks(Input::Turn(CLIMATE_CLICK)).is_empty(), "half way again: none");
        assert_eq!(sent(&rig.wait(SETTLE * 2)), vec![("target".into(), "20.5".into())], "a whole step: sent");
    }

    #[test]
    fn a_ring_of_actions_steps_an_icon_at_a_time_however_quick_the_hand() {
        let mut rig = nest_rig();
        rig.press();
        rig.press();
        assert!(matches!(rig.machine.mode, Mode::Menu { selected: 0, .. }));
        rig.turn(MENU_STEP * 3);
        assert!(matches!(rig.machine.mode, Mode::Menu { selected: 1, .. }), "one reading, one icon: {:?}", rig.machine.mode);
        for _ in 0..5 {
            // Readings 30 ms apart (each input moves the rig's clock 20 ms).
            rig.now += Duration::from_millis(10);
            rig.turn(MENU_STEP);
        }
        assert!(matches!(rig.machine.mode, Mode::Menu { selected: 1, .. }), "a spin quicker than an icon shows: still it: {:?}", rig.machine.mode);
        rig.now += MENU_EVERY;
        rig.turn(MENU_STEP - 1);
        assert!(matches!(rig.machine.mode, Mode::Menu { selected: 1, .. }), "the rest of a step didn't carry over");
        rig.turn(1);
        assert!(matches!(rig.machine.mode, Mode::Menu { selected: 2, .. }), "a whole step, in time: the next");
    }

    #[test]
    fn turning_the_thermostat_off_from_its_modes_keeps_it_open() {
        let mut rig = nest_rig();
        rig.press();
        rig.press();
        rig.rows(1);
        let Mode::Menu { actions, selected, .. } = rig.machine.mode.clone() else { panic!() };
        assert_eq!(actions[selected], Action::Choose(ClimateChoice::Mode));
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Nest, list: ClimateChoice::Mode, selected: 1 }, "on heat");
        rig.rows(-1);
        assert_eq!(sent(&rig.press()), vec![("mode".into(), "off".into())]);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "still on the thermostat");
        assert_eq!(rig.machine.nest.as_ref().unwrap().card.mode, "off", "its dial says so at once");
    }

    #[test]
    fn turning_the_off_thermostat_asks_for_a_mode_as_the_nest_does() {
        let mut rig = nest_rig();
        rig.machine.set_nest(nest(serde_json::json!({"mode": "off"})));
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 });
        rig.turn(PROMPT_TURN - 1);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "a hand coming off the ring: no question");
        rig.press();
        rig.input(Input::LongPress);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "its menu, and out of it");
        rig.turn(PROMPT_TURN - 1);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "nor what was turned before a press");
        assert!(sent(&rig.turn(1)).is_empty(), "nothing set");
        assert_eq!(rig.machine.mode, Mode::Prompt { of: Dial::Nest, target: 20.0, selected: PROMPT_ON }, "Heat, Off, Cancel; Heat chosen");
        rig.rows(5);
        assert_eq!(rig.machine.mode, Mode::Prompt { of: Dial::Nest, target: 20.0, selected: PROMPT_CANCEL }, "no further than Cancel");
        assert!(sent(&rig.press()).is_empty(), "Cancel: nothing sent");
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "back on its dial, still off");
        rig.turn(PROMPT_TURN);
        rig.rows(1);
        assert_eq!(rig.machine.mode, Mode::Prompt { of: Dial::Nest, target: 20.0, selected: PROMPT_OFF });
        assert!(sent(&rig.press()).is_empty(), "Off: left off");
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 });
        rig.turn(PROMPT_TURN);
        rig.input(Input::LongPress);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "held: as Cancel");
        rig.turn(PROMPT_TURN);
        rig.rows(-3);
        assert_eq!(rig.machine.mode, Mode::Prompt { of: Dial::Nest, target: 20.0, selected: PROMPT_ON }, "the question isn't a row");
        assert_eq!(sent(&rig.press()), vec![("mode".into(), "heat".into())], "Heat: on");
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.0 }, "on its dial to set");
        rig.turn(CLIMATE_STEP * 2);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 21.0 }, "on, the ring sets it");
    }

    #[test]
    fn while_home_assistant_decides_the_thermostat_only_boosts_hot_water_and_opens_nest_s_dial() {
        let mut rig = nest_rig();
        rig.machine.set_nest(nest(serde_json::json!({"heat_control_phase": "idle"})));
        rig.press();
        assert!(sent(&rig.turn(CLIMATE_STEP * 4)).is_empty(), "nothing to set");
        let Mode::Dial { target, .. } = rig.machine.mode else { panic!("{:?}", rig.machine.mode) };
        assert!(sent(&rig.press()).is_empty(), "no target to send");
        let Mode::Menu { actions, .. } = &rig.machine.mode else { panic!("{:?}", rig.machine.mode) };
        assert_eq!(actions, &vec![Action::Back, Action::Choose(ClimateChoice::HotWater), Action::NestDial]);
        rig.rows(1);
        rig.press();
        rig.rows(1);
        assert_eq!(sent(&rig.press()), vec![("hot_water_boost".into(), "30".into())]);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target });
    }

    #[test]
    fn turning_in_eco_leaves_it_and_its_presets_choose_it() {
        let mut rig = nest_rig();
        rig.machine.set_nest(nest(serde_json::json!({"preset": "eco"})));
        rig.press();
        assert_eq!(sent(&rig.turn(CLIMATE_STEP)), vec![("preset".into(), "none".into())]);
        assert!(!rig.machine.nest.as_ref().unwrap().eco);
        let effects = rig.press();
        assert_eq!(sent(&effects), vec![("target".into(), "20.5".into())], "the press sends the target first");
        let Mode::Menu { actions, .. } = &rig.machine.mode else { panic!("{:?}", rig.machine.mode) };
        assert_eq!(actions, &vec![Action::Back, Action::Choose(ClimateChoice::Mode), Action::Choose(ClimateChoice::Preset),
                                  Action::Choose(ClimateChoice::HotWater), Action::NestDial],
                   "the menu every thermostat has, and its own; no fan, as it has none");
        rig.rows(2);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Nest, list: ClimateChoice::Preset, selected: 0 }, "on none");
        rig.rows(1);
        assert_eq!(sent(&rig.press()), vec![("preset".into(), "eco".into())]);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.5 }, "Eco: still on its dial");
        assert!(rig.machine.nest.as_ref().unwrap().eco);
        // Its hot water boost: for how long, from a list.
        rig.press();
        rig.rows(3);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::DialList { of: Dial::Nest, list: ClimateChoice::HotWater, selected: 0 }, "on off");
        assert_eq!(rig.machine.choices(Dial::Nest, ClimateChoice::HotWater).0, ["off", "30", "60", "120"]);
        rig.rows(3);
        assert_eq!(sent(&rig.press()), vec![("hot_water_boost".into(), "120".into())]);
        assert_eq!(rig.machine.nest.as_ref().unwrap().hot_water_boost, Some(120));
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 20.5 }, "still on its dial");
        rig.press();
        rig.rows(4);
        assert_eq!(rig.press(), vec![Effect::Own(false), Effect::Hold(false)], "Nest's own dial");
        assert_eq!(rig.machine.mode, Mode::Native);
    }

    #[test]
    fn nest_s_own_dial_stands_in_for_the_card_when_chosen_or_unknown() {
        let mut rig = Rig::woken();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Native, "no state from nlclient yet: its dial");
        let mut rig = nest_rig();
        rig.machine.nest_dial = true;
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Native, "chosen in Settings");
    }

    #[test]
    fn settings_switch_and_set_and_say_so() {
        let mut rig = nest_rig();
        rig.turn(CARD_STEP * 4);
        rig.press();
        let rows = rig.machine.settings();
        assert_eq!(rows, vec![Setting::EcoLow, Setting::HomeAway, Setting::Learning, Setting::EarlyOn, Setting::Sunblock,
                              Setting::HotWaterSchedule, Setting::Theme, Setting::Scale, Setting::NestDial, Setting::Software,
                              Setting::More, Setting::Done], "heating only, with hot water");
        assert!(rig.press().is_empty() && rig.machine.mode == Mode::SettingSet { setting: Setting::EcoLow, value: 12.0 });
        rig.turn(CLIMATE_STEP * 3);
        assert_eq!(sent(&rig.press()), vec![("away_temperature_low".into(), "13.5".into())]);
        assert_eq!(rig.machine.mode, Mode::Settings { selected: 0 });
        assert_eq!(rig.machine.nest.as_ref().unwrap().eco_low, Some(13.5));
        rig.rows(2);
        assert_eq!(sent(&rig.press()), vec![("learning_mode".into(), "OFF".into())], "Auto-Schedule off");
        assert!(!rig.machine.nest.as_ref().unwrap().learning);
        rig.rows(4);
        assert!(rig.press().is_empty() && rig.machine.mode == Mode::ThemePick { fledge: false }, "the two themes");
        rig.rows(1);
        assert_eq!(rig.machine.mode, Mode::ThemePick { fledge: true });
        assert_eq!(rig.press(), vec![Effect::Theme(true)], "Fledge's kept");
        assert!(rig.machine.fledge);
        assert_eq!(rig.machine.mode, Mode::Settings { selected: 6 }, "back on its row");
        rig.rows(2);
        assert_eq!(rig.press(), vec![Effect::NestDial(true)]);
        assert!(rig.machine.nest_dial);
        rig.rows(1);
        assert_eq!(sent(&rig.press()), vec![("check_update".into(), String::new())], "no update: look for one");
        rig.machine.set_nest(nest(serde_json::json!({"update": "v0.5.0"})));
        assert_eq!(sent(&rig.press()), vec![("update".into(), "install".into())], "one found: install it");
        rig.rows(9);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(4), "Done: the cards, on Settings");
    }

    #[test]
    fn a_fahrenheit_thermostat_turns_by_degrees_and_sends_celsius() {
        let mut rig = nest_rig();
        rig.machine.set_nest(nest(serde_json::json!({"temperature_scale": "F", "target": 20.0})));
        rig.press();
        rig.turn(CLIMATE_STEP * 2);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Nest, target: 70.0 });
        assert_eq!(sent(&rig.wait(SETTLE)), vec![("target".into(), "21".into())]);
    }

    #[test]
    fn the_lit_dial_opens_on_a_press_and_comes_back_when_home() {
        let mut rig = Rig::new();
        assert_eq!(rig.press(), vec![Effect::Hold(false)]);
        assert_eq!(rig.machine.mode, Mode::Native);
        rig.dial = false;
        assert!(rig.wait(NATIVE_IDLE * 2).is_empty(), "not while nlclient shows something else");
        rig.dial = true;
        assert_eq!(rig.wait(Duration::from_millis(100)), vec![Effect::Hold(true)]);
        rig.press();
        rig.lit = false;
        assert_eq!(rig.tick(), vec![Effect::Hold(true)], "dark is home too");
    }

    #[test]
    fn the_cards_keep_the_unit_awake_and_go_back_when_left() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        let effects = rig.wait(CARD_IDLE - Duration::from_millis(100));
        let keeps = effects.iter().filter(|e| **e == Effect::KeepAwake).count();
        assert!(keeps >= 5, "every 4 s: {keeps}");
        assert!(!effects.iter().any(|e| matches!(e, Effect::WakeDisplay)), "nlclient keeps its display lit itself");
        assert_eq!(rig.wait(Duration::from_millis(200)), vec![Effect::Own(false)]);
        assert_eq!(rig.machine.mode, Mode::Home);
    }

    #[test]
    fn a_dark_display_under_the_cards_goes_back_to_nlclient() {
        let mut rig = Rig::woken();
        rig.wait(LIGHTING);
        rig.lit = false;
        assert_eq!(rig.tick(), vec![Effect::Own(false)]);
        assert_eq!(rig.machine.mode, Mode::Home);
    }

    #[test]
    fn the_light_list_switches_and_dims_and_a_menu_goes_back() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.press();
        rig.rows(1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::On("switch.fan".into())], "on/off: switched in place");
        assert!(matches!(&rig.machine.cards.cards[0], Card::Lights(c) if c.lights[1].on), "shown on at once");
        rig.rows(5);
        assert_eq!(rig.machine.mode, Mode::LightList { slot: 0, selected: 2 }, "the list stops at Back");
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "Back: the cards");
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 60 });
        for _ in 0..5 {
            rig.turn(VALUE_STEP);
        }
        let sent = Rig::sends(&rig.wait(SEND_EVERY));
        assert_eq!(sent, vec![Command::Brightness("light.lamp".into(), 65)], "a turn's commands are thinned");
        rig.press();
        let dim = Mode::LightDim { slot: 0, light: 0, on: true, value: 65 };
        assert_eq!(rig.machine.mode, Mode::Menu { view: Box::new(dim.clone()),
                                                  actions: vec![Action::Back, Action::Switch(false)], selected: 0 },
                   "a press: the ring of actions, Back first");
        rig.rows(1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Off("light.lamp".into())]);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: false, value: 65 });
        rig.press();
        rig.long();
        assert!(matches!(rig.machine.mode, Mode::LightDim { .. }), "a long press closes the menu");
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "Back: the cards");
    }

    #[test]
    fn an_opened_card_stays_until_the_screen_times_out_then_starts_again() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        rig.press();
        let menu = rig.machine.mode.clone();
        assert!(matches!(menu, Mode::Menu { .. }));
        rig.wait(CARD_IDLE - Duration::from_secs(1));
        assert_eq!(rig.machine.mode, menu, "left alone, it stays: going back is the hand's");
        rig.wait(Duration::from_secs(1));
        assert_eq!(rig.machine.mode, Mode::Home, "the screen times out");
        rig.lit = false;
        rig.tick();
        rig.press();
        rig.lit = true;
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::Chooser(0), "woken again: from the start");
    }

    fn waking_to(wake: &str, far: &str) -> Cards {
        Cards::parse(format!(r#"{{"cards":[{{"kind":"climate","id":"climate.a","name":"A"}},
            {{"kind":"climate","id":"climate.b","name":"B"}}],"glance":{{"offset":0}},
            "presence":{{"far":"{far}"}},"wake":{wake}}}"#).as_bytes()).unwrap()
    }

    #[test]
    fn an_untouched_screen_follows_what_waking_shows() {
        let (mut rig, _) = holding(waking_to("0", "wake"));
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        assert_eq!(rig.machine.mode.card_slot(), Some(Slot::Card(0)), "woken to A");
        rig.machine.set_cards(waking_to("1", "wake"), &mut out);
        rig.wait(FOLLOW_WAKE - Duration::from_secs(1));
        assert_eq!(rig.machine.mode.card_slot(), Some(Slot::Card(0)), "not at once");
        rig.wait(Duration::from_secs(1));
        let (a, b) = (rig.machine.place(Slot::Card(0)), rig.machine.place(Slot::Card(1)));
        assert_eq!(rig.machine.mode, Mode::Chooser(a), "untouched: out to the cards, on A");
        rig.machine.cards_settled = false;
        rig.wait(JOURNEY_STEP * 2);
        assert_eq!(rig.machine.mode, Mode::Chooser(a), "the cards still zooming: it waits");
        rig.machine.cards_settled = true;
        rig.wait(MS * 100);
        assert_eq!(rig.machine.mode, Mode::Chooser(b), "across to B");
        rig.wait(JOURNEY_STEP - MS * 100);
        assert_eq!(rig.machine.mode, Mode::Chooser(b), "B shows a moment");
        rig.wait(MS * 100);
        assert_eq!(rig.machine.mode.card_slot(), Some(Slot::Card(1)), "then into B");
        assert!(rig.machine.journey.is_none());
        // A hand on it: Home Assistant's next choice waits for the next wake.
        rig.machine.set_cards(waking_to("0", "wake"), &mut out);
        rig.turn(1);
        rig.wait(FOLLOW_WAKE * 3);
        assert_eq!(rig.machine.mode.card_slot(), Some(Slot::Card(1)), "touched: stays");
        rig.machine.set_cards(waking_to("\"chooser\"", "wake"), &mut out);
        rig.wait(FOLLOW_WAKE * 3);
        assert_eq!(rig.machine.mode, Mode::Chooser(rig.machine.place(Slot::Thermostat)), "the chooser, on the thermostat");
        // The same cards again: nothing moves.
        rig.machine.set_cards(waking_to("\"chooser\"", "wake"), &mut out);
        rig.turn(CARD_STEP);
        rig.wait(SNAP);
        let at = rig.machine.mode.clone();
        rig.wait(FOLLOW_WAKE * 3);
        assert_eq!(rig.machine.mode, at);
    }

    #[test]
    fn a_hand_on_the_ring_ends_the_journey_where_it_is() {
        let (mut rig, _) = holding(waking_to("0", "wake"));
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        rig.machine.set_cards(waking_to("1", "wake"), &mut out);
        rig.wait(FOLLOW_WAKE);
        assert!(rig.machine.journey.is_some() && matches!(rig.machine.mode, Mode::Chooser(_)));
        rig.turn(1);
        assert!(rig.machine.journey.is_none(), "the hand's now");
        rig.wait(Duration::from_secs(5));
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)), "left where the hand has it");
    }

    #[test]
    fn the_glance_and_black_stay_as_waking_changes() {
        let (mut rig, _) = holding(waking_to("0", "glance"));
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        assert_eq!(rig.machine.mode, Mode::Glance);
        rig.machine.set_cards(waking_to("1", "glance"), &mut out);
        rig.wait(FOLLOW_WAKE * 3);
        assert_eq!(rig.machine.mode, Mode::Glance, "the glance stays: a turn shows B");
        let (mut rig, _) = holding(waking_to("0", "wake"));
        rig.machine.set_cards(waking_to("1", "wake"), &mut out);
        rig.wait(FOLLOW_WAKE * 3);
        assert_eq!(rig.machine.mode, Mode::Home, "black stays");
    }

    #[test]
    fn kept_on_with_waking_across_the_room_the_cards_stay() {
        let (mut rig, _) = holding(presence("wake", "none"));
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)), "kept on over black: what waking shows");
        rig.wait(Duration::from_secs(120));
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)), "no time-out while kept on");
        rig.turn(CARD_STEP);
        rig.wait(SNAP);
        rig.press();
        let opened = rig.machine.mode.clone();
        assert!(!matches!(opened, Mode::Chooser(_) | Mode::Home));
        rig.wait(Duration::from_secs(120));
        assert_eq!(rig.machine.mode, opened, "what's opened stays too");
        rig.machine.keep_on(false, rig.now, true, &mut out);
        rig.wait(Duration::from_secs(9));
        assert_eq!(rig.machine.mode, opened, "as usual again: the time-out starts afresh");
        rig.wait(Duration::from_secs(2));
        assert_eq!(rig.machine.mode, Mode::Home);
    }

    #[test]
    fn kept_on_with_waking_a_camera_goes_back_to_its_card() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[{"kind":"camera","id":"camera.front","name":"Front"}],
            "presence":{"far":"wake"}}"#).unwrap());
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Camera { slot: 0 });
        rig.wait(CAMERA_IDLE);
        assert_eq!(rig.machine.mode, Mode::Chooser(rig.machine.place(Slot::Card(0))), "its pictures stop, the card stays");
        rig.wait(Duration::from_secs(120));
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)));
    }

    #[test]
    fn kept_on_with_the_glance_across_the_room_the_glance_stays() {
        // Without nlclient's screen patch too, whose glance otherwise goes after GLANCE_IDLE.
        let mut rig = Rig::with(presence("glance", "none"));
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        assert_eq!(rig.machine.mode, Mode::Glance);
        rig.wait(Duration::from_secs(120));
        assert_eq!(rig.machine.mode, Mode::Glance);
        rig.turn(CARD_STEP);
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)));
        rig.wait(Duration::from_secs(11));
        assert_eq!(rig.machine.mode, Mode::Glance, "the cards time out to the glance");
        rig.wait(Duration::from_secs(120));
        assert_eq!(rig.machine.mode, Mode::Glance);
    }

    #[test]
    fn kept_on_before_the_cards_are_ready_shows_them_once_they_are() {
        for (far, shows) in [("wake", "card"), ("glance", "glance"), ("dark", "dark")] {
            let (mut rig, _) = holding(presence(far, "none"));
            let mut out = vec![];
            // Home Assistant's retained Keep screen on, as nestlocal starts:
            // the cards not up yet (nlclient's screen).
            rig.machine.mode = Mode::Native;
            rig.machine.keep_on(true, rig.now, true, &mut out);
            assert_eq!(rig.machine.mode, Mode::Native, "{far}: nothing to show over yet");
            // The cards take the display, at rest.
            rig.machine.mode = Mode::Home;
            rig.wait(Duration::from_secs(1));
            match shows {
                "card" => assert!(matches!(rig.machine.mode, Mode::Chooser(_) | Mode::Dial { .. }),
                                  "{far}: what it wakes to, not a blank screen: {:?}", rig.machine.mode),
                "glance" => assert_eq!(rig.machine.mode, Mode::Glance),
                _ => assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "dark, backlight off"),
            }
        }
    }

    #[test]
    fn kept_on_with_nothing_across_the_room_it_goes_black() {
        let (mut rig, _) = holding(presence("dark", "none"));
        let mut out = vec![];
        rig.machine.keep_on(true, rig.now, true, &mut out);
        assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "nothing shows, and black is dark");
        rig.turn(CARD_STEP);
        assert!(matches!(rig.machine.mode, Mode::Chooser(_)) && !rig.machine.backlight_off());
        rig.wait(Duration::from_secs(11));
        assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "timed out as usual, the backlight off");
    }

    #[test]
    fn on_a_low_battery_a_long_time_out_is_a_short_one() {
        let long = r#"{"cards":[{"kind":"camera","id":"camera.front","name":"Front"},
            {"kind":"climate","id":"climate.kitchen","name":"Kitchen","target":19,"min":7,"max":30,"step":0.5}],"wake":"chooser","card_idle":600}"#;
        for (low, stays) in [(false, true), (true, false)] {
            for camera in [false, true] {
                let mut rig = Rig::with(Cards::parse(long.as_bytes()).unwrap());
                rig.machine.battery_low = low;
                rig.lit = false;
                rig.press();
                rig.lit = true;
                if camera {
                    rig.turn(CARD_STEP);
                    rig.press();
                    assert_eq!(rig.machine.mode, Mode::Camera { slot: 0 });
                }
                rig.wait(CARD_IDLE - Duration::from_secs(1));
                assert_ne!(rig.machine.mode, Mode::Home, "low {low}, camera {camera}");
                // Someone sitting by it: as a touch, but on a low battery.
                let mut out = vec![];
                rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
                rig.wait(Duration::from_secs(1));
                assert_eq!(rig.machine.mode != Mode::Home, stays, "low {low}, camera {camera}");
            }
        }
    }

    #[test]
    fn a_low_battery_lets_the_focus_card_go_dark_and_charging_brings_its_hold_back() {
        let mut rig = focus_rig("");
        let mut out = vec![];
        rig.machine.focus_order(&Order::parse(b"start").unwrap(), rig.now, &mut out);
        let kept = rig.machine.focus_keeps();
        assert!(kept.is_some());
        rig.wait(Duration::from_secs(60));
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 });
        rig.machine.battery_low = true;
        assert_eq!(rig.machine.focus_keeps(), None);
        rig.wait(CARD_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home);
        assert!(rig.machine.focus.leads(), "the block runs on");
        rig.machine.battery_low = false;
        assert_eq!(rig.machine.focus_keeps(), kept);
        rig.wait(Duration::from_secs(1));
        assert_eq!(rig.machine.mode, Mode::FocusView { slot: 0 });
    }

    #[test]
    fn on_a_low_battery_someone_coming_close_lights_it_and_staying_does_not() {
        let (mut rig, _) = holding(presence("dark", "wake"));
        rig.machine.battery_low = true;
        rig.lit = false;
        rig.tick();
        let mut out = vec![];
        rig.machine.sensed(Sensor::Near, rig.now, false, &mut out);
        assert!(out.contains(&Effect::WakeDisplay), "coming close");
        rig.lit = true;
        for _ in 0..30 {
            rig.wait(Duration::from_secs(1));
            rig.machine.sensed(Sensor::Near, rig.now, true, &mut out);
        }
        assert_eq!(rig.machine.mode, Mode::Home, "still there, untouched");
        rig.lit = false;
        rig.wait(CARD_IDLE);
        let mut out = vec![];
        rig.machine.sensed(Sensor::Near, rig.now, false, &mut out);
        assert!(out.contains(&Effect::WakeDisplay), "gone, and back");
    }

    #[test]
    fn a_camera_stays_at_least_its_minute() {
        let mut rig = Rig::with(Cards::parse(br#"{"cards":[{"kind":"camera","id":"camera.front","name":"Front"}]}"#).unwrap());
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Camera { slot: 0 });
        rig.wait(CARD_IDLE);
        assert_eq!(rig.machine.mode, Mode::Camera { slot: 0 });
        rig.wait(CAMERA_IDLE - CARD_IDLE);
        assert_eq!(rig.machine.mode, Mode::Home);
    }

    #[test]
    fn a_turned_off_light_comes_on_from_low() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        rig.press();
        rig.rows(1);
        rig.press();
        rig.turn(VALUE_STEP);
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: true, value: 1 });
    }

    #[test]
    fn other_thermostats_and_media_are_set_with_the_ring() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 2);
        rig.press();
        rig.turn(CLIMATE_STEP * 3);
        assert_eq!(rig.machine.mode, Mode::Dial { of: Dial::Card(1), target: 20.5 });
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Temperature("climate.kitchen".into(), 20.5)],
                   "done sends what is still waiting");
        assert_eq!(rig.machine.mode, Mode::Chooser(2));
        rig.turn(CARD_STEP);
        rig.press();
        rig.turn(-VALUE_STEP * 5);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 25 });
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. } if actions[1] == Action::Play(false)),
                "playing: the menu offers pause");
        rig.rows(1);
        let effects = rig.press();
        assert!(Rig::sends(&effects).contains(&Command::PlayPause("media_player.speaker".into())));
        assert!(matches!(&rig.machine.cards.cards[2], Card::Media(m) if m.state == "paused"));
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 2, value: 25 });
    }

    fn monitor(sources: &str, source: &str) -> Cards {
        Cards::parse(format!(r#"{{"cards":[{{"kind":"media","id":"media_player.monitor","name":"Monitor",
            "state":"playing","volume":20,"sources":{sources},"source":{source}}}]}}"#).as_bytes()).unwrap()
    }

    #[test]
    fn a_media_player_s_menu_lists_its_sources_on_the_one_it_s_on() {
        let mut rig = Rig::with(monitor(r#"["HDMI 1","Apollo (HDMI3)","Macbook (HDMI4)"]"#, r#""Macbook (HDMI4)""#));
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 20 });
        rig.press();
        let Mode::Menu { actions, .. } = &rig.machine.mode else { panic!("its menu") };
        assert_eq!(actions.last(), Some(&Action::Source), "after the tracks");
        rig.rows(4);
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Sources { slot: 0, selected: 2 }, "on the source it's on");
        rig.rows(-1);
        assert_eq!(Rig::sends(&rig.press()), vec![Command::Source("media_player.monitor".into(), "Apollo (HDMI3)".into())]);
        assert_eq!(rig.machine.mode, Mode::Volume { slot: 0, value: 20 }, "back to its screen");
        assert!(matches!(&rig.machine.cards.cards[0], Card::Media(m) if m.source.as_deref() == Some("Apollo (HDMI3)")));
        // Its Back row, past the sources: nothing sent.
        rig.press();
        rig.rows(4);
        rig.press();
        rig.rows(5);
        assert!(Rig::sends(&rig.press()).is_empty());
        assert!(matches!(rig.machine.mode, Mode::Volume { .. }));
    }

    #[test]
    fn a_media_player_without_sources_has_no_source_item() {
        let mut rig = Rig::with(monitor("[]", "null"));
        rig.lit = false;
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        assert!(matches!(&rig.machine.mode, Mode::Menu { actions, .. } if !actions.contains(&Action::Source)));
        assert_eq!(Command::Source("media_player.m".into(), "HDMI 1".into()).payload(),
                   serde_json::json!({"id": "media_player.m", "action": "source", "option": "HDMI 1"}));
    }

    #[test]
    fn a_long_press_switches_a_device_or_goes_back_a_level() {
        let mut rig = Rig::new();
        assert!(rig.long().is_empty(), "nothing above the thermostat");
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        assert!(Rig::sends(&rig.long()).is_empty(), "nothing is switched from the cards");
        assert_eq!(rig.machine.mode, Mode::Home, "held on the cards: back");
        rig.turn(CARD_STEP);
        assert_eq!(rig.machine.mode, Mode::Chooser(1));
        rig.press();
        rig.press();
        rig.turn(VALUE_STEP * 3);
        assert_eq!(Rig::sends(&rig.long()), vec![Command::Off("light.lamp".into())],
                   "on its dimmer: off, what was turned dropped");
        assert_eq!(rig.machine.mode, Mode::LightDim { slot: 0, light: 0, on: false, value: 63 });
        rig.press();
        rig.press();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "the menu's Back");
        rig.press();
        rig.rows(5);
        rig.long();
        assert_eq!(rig.machine.mode, Mode::Chooser(1), "the list's Back row, long: back");
        rig.turn(CARD_STEP);
        rig.long();
        assert_eq!(rig.machine.mode, Mode::Home, "a thermostat's card has no switch: back to the dial");
        rig.lit = false;
        rig.wait(Duration::from_secs(1));
        rig.press();
        rig.lit = true;
        rig.turn(CARD_STEP * 3);
        rig.press();
        assert_eq!(Rig::sends(&rig.long()), vec![Command::PlayPause("media_player.speaker".into())],
                   "on its own screen");
        assert!(matches!(&rig.machine.cards.cards[2], Card::Media(m) if m.state == "paused"));
    }

    #[test]
    fn clicks_on_each_step_and_press() {
        let mut rig = Rig::woken();
        let clicks = |effects: Vec<Effect>| effects.iter().filter(|e| **e == Effect::Click).count();
        assert_eq!(clicks(rig.input_with_clicks(Input::Turn(CARD_STEP / 2))), 0, "not between steps");
        assert_eq!(clicks(rig.input_with_clicks(Input::Turn(CARD_STEP / 2))), 1);
        assert_eq!(clicks(rig.input_with_clicks(Input::Turn(-CARD_STEP))), 1, "back to the first");
        assert_eq!(clicks(rig.input_with_clicks(Input::Turn(-CARD_STEP))), 0, "none past the end");
        rig.wait(SNAP * 2);
        rig.turn(CARD_STEP);
        assert_eq!(clicks(rig.input_with_clicks(Input::Press)), 1);
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 4);
        assert_eq!(clicks(rig.input_with_clicks(Input::Press)), 1, "Settings are ours");
        let mut rig = Rig::new();
        rig.lit = false;
        assert_eq!(clicks(rig.input_with_clicks(Input::Turn(CARD_STEP))), 0, "waking is silent, as nlclient's");
    }

    #[test]
    fn cards_changing_underneath_go_back_to_the_thermostat_if_gone() {
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP);
        rig.press();
        rig.press();
        let mut out = vec![];
        let mut fewer = cards();
        fewer.cards.remove(0);
        rig.machine.set_cards(fewer, &mut out);
        assert_eq!((rig.machine.mode.clone(), out), (Mode::Home, vec![Effect::Own(false)]));
        let mut rig = Rig::woken();
        rig.turn(CARD_STEP * 2);
        let mut out = vec![];
        rig.machine.set_cards(cards(), &mut out);
        assert_eq!(rig.machine.mode, Mode::Chooser(2), "a card still there stays");
    }

    #[test]
    fn home_assistant_can_hide_the_thermostat_s_card() {
        let two = r#"{"kind":"action","id":"scene.a","name":"A"},{"kind":"action","id":"scene.b","name":"B"}"#;
        let mut rig = deck_of(format!(r#"{{"cards":[{two}],"show_thermostat":false,"wake":"thermostat"}}"#).as_bytes());
        rig.machine.set_nest(nest(serde_json::json!({})));
        assert_eq!(rig.machine.deck(), vec![Slot::Card(0), Slot::Card(1), Slot::Settings]);
        assert_eq!(rig.machine.mode, Mode::Chooser(0), "waking to the thermostat: the first card instead");
        assert!(!rig.machine.settings().contains(&Setting::NestDial), "no card for Nest's dial to stand in for");
        assert!(rig.machine.settings().contains(&Setting::Learning), "still a thermostat: its settings stay");
    }

    #[test]
    fn not_a_thermostat_has_no_card_and_no_heating_settings() {
        let mut rig = nest_rig();
        rig.press();
        assert!(matches!(rig.machine.mode, Mode::Dial { of: Dial::Nest, .. }));
        rig.machine.set_nest(nest(serde_json::json!({"acting": false, "mode": "off"})));
        assert_eq!(rig.machine.mode, Mode::Home, "its screen goes with its role");
        assert!(!rig.machine.deck().contains(&Slot::Thermostat));
        assert_eq!(rig.machine.settings(), vec![Setting::Theme, Setting::Scale, Setting::Software, Setting::More, Setting::Done]);
        rig.machine.nest_dial = true;
        assert!(rig.machine.holds_screen() == rig.machine.rests, "Nest's dial chosen once doesn't come back without a card");
        rig.machine.set_nest(nest(serde_json::json!({})));
        assert!(rig.machine.deck().contains(&Slot::Thermostat), "a thermostat again: its card back");
    }

    #[test]
    fn far_dark_and_near_none_stays_dark_and_cuts_backlight_on_idle() {
        let (mut rig, _) = holding(Cards::parse(
            r#"{"v":19,"wake":0,"cards":[{"kind":"media","id":"media_player.tv","name":"TV","state":"playing","volume":40,"title":"Movie","artist":"","sources":[]}],
                "glance":{"offset":0},"presence":{"far":"dark","near":"none"},"card_idle":10}"#.as_bytes()
        ).unwrap());
        rig.lit = false;
        rig.tick();
        rig.lit = true;
        rig.tick();
        assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "far motion stays dark");
        rig.machine.sensed(Sensor::Near, rig.now, rig.lit, &mut Vec::new());
        assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "near proximity stays dark");
        rig.turn(50);
        assert!(matches!(rig.machine.mode, Mode::Volume { slot: 0, .. }) && !rig.machine.backlight_off(), "ring wakes onto media card");
        rig.now += Duration::from_secs(5);
        rig.machine.sensed(Sensor::Near, rig.now, rig.lit, &mut Vec::new());
        rig.now += Duration::from_secs(6);
        rig.tick();
        assert!(rig.machine.mode == Mode::Home && rig.machine.backlight_off(), "times out straight back to dark with backlight off");
    }

    #[test]
    fn far_dark_with_near_glance_keeps_glance_on_tick() {
        let (mut rig, _) = holding(Cards::parse(
            r#"{"v":19,"wake":0,"cards":[{"kind":"media","id":"media_player.tv","name":"TV","state":"idle","volume":40,"title":"","artist":"","sources":[]}],
                "glance":{"offset":0},"presence":{"far":"dark","near":"glance"},"card_idle":10}"#.as_bytes()
        ).unwrap());
        rig.lit = true;
        rig.machine.sensed(Sensor::Near, rig.now, rig.lit, &mut Vec::new());
        assert_eq!(rig.machine.mode, Mode::Glance, "near=glance opens glance");
        rig.now += Duration::from_secs(2);
        rig.tick();
        assert_eq!(rig.machine.mode, Mode::Glance, "far=dark does not evict near=glance");
    }
}
