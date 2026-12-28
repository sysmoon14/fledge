//! The panel's light, when nlclient doesn't see to it (#53).
//!
//! While the UI holds the ring nlclient sees no input, so it lights the
//! display only because its patch asks it to (custom_screen.c's keeper).
//! Where that doesn't take, everything of Fledge's works, clicks and all,
//! on a black screen. So the UI looks: something of its own should show,
//! and the panel is dark, or its power is off. Then it lights the panel
//! itself, through the backlight's own files, and puts it out again as the
//! screen goes to rest. nlclient setting a brightness of its own takes the
//! panel back at once. On a unit whose nlclient lights it, none of this
//! does anything.

use std::time::{Duration, Instant};

/// How long nlclient has to light the display before the UI does: it takes
/// a fraction of this, and dark for machine::LIGHTING counts as put out.
const GIVE: Duration = Duration::from_millis(1000);
/// How often the panel's power is looked at while something shows.
const POWER_EVERY: Duration = Duration::from_secs(1);
/// How many times over, in one showing, it's lit again after something else
/// put it out: whatever that is means it.
const AGAIN: u32 = 5;

/// What the UI wants of the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wants {
    /// Something of the UI's shows: lit.
    Shown,
    /// Nothing does: as nlclient has it.
    Rest,
    /// nlclient's own screens show: its business, but not ours to put out.
    Nest,
}

/// The backlight's files (device::Backlight), or a test's.
pub trait Panel {
    /// 0, dark; None, no backlight to be read.
    fn brightness(&self) -> Option<u32>;
    fn brightest(&self) -> u32;
    fn set_brightness(&mut self, to: u32);
    /// Whether its power (bl_power) is on.
    fn powered(&self) -> bool;
    fn power_on(&mut self);
}

#[derive(Debug, Default)]
pub struct Light {
    /// Dark though something should show, since.
    dark: Option<Instant>,
    /// The brightness the UI lit it at, while it's the UI's.
    ours: Option<u32>,
    /// Lit again this showing.
    again: u32,
    power_checked: Option<Instant>,
    /// How many times the UI has lit it, and turned its power on, for the
    /// report: nlclient's failing at it, not the UI's usual way.
    pub lit: u32,
    pub powered: u32,
}

impl Light {
    /// A look at the panel, acting if it must. Whether it's lit, as
    /// device::lit() has it.
    pub fn look(&mut self, wants: Wants, now: Instant, panel: &mut dyn Panel) -> bool {
        let Some(brightness) = panel.brightness() else { return true };
        if let Some(ours) = self.ours {
            if brightness == ours {
                if wants == Wants::Rest {
                    panel.set_brightness(0);
                    self.ours = None;
                    return false;
                }
            } else if brightness == 0 && wants == Wants::Shown && self.again < AGAIN {
                self.again += 1;
                panel.set_brightness(ours);
                return true;
            } else {
                // nlclient's again.
                self.ours = None;
            }
        }
        if wants != Wants::Shown {
            (self.dark, self.again, self.power_checked) = (None, 0, None);
            return brightness > 0;
        }
        if brightness == 0 {
            let since = *self.dark.get_or_insert(now);
            if now.duration_since(since) < GIVE || self.again >= AGAIN {
                return false;
            }
            crate::logf!("ui: nlclient hasn't lit the display: lighting it");
            self.light(panel);
            return true;
        }
        self.dark = None;
        if self.power_checked.is_none_or(|at| now.duration_since(at) >= POWER_EVERY) {
            self.power_checked = Some(now);
            if !panel.powered() {
                crate::logf!("ui: the display's power was off under what shows: on");
                self.powered += 1;
                panel.power_on();
            }
        }
        true
    }

    /// Lights a dark panel now: two fifths of its brightest, odd, which
    /// nlclient is unlikely to choose itself.
    pub fn light(&mut self, panel: &mut dyn Panel) {
        let level = (panel.brightest() * 2 / 5) | 1;
        self.lit += 1;
        (self.dark, self.ours) = (None, Some(level));
        panel.power_on();
        panel.set_brightness(level);
    }

    /// Whether the panel's light is the UI's now.
    pub fn ours(&self) -> bool {
        self.ours.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        brightness: u32,
        powered: bool,
        set: Vec<u32>,
    }

    impl Panel for Fake {
        fn brightness(&self) -> Option<u32> {
            Some(self.brightness)
        }
        fn brightest(&self) -> u32 {
            255
        }
        fn set_brightness(&mut self, to: u32) {
            self.brightness = to;
            self.set.push(to);
        }
        fn powered(&self) -> bool {
            self.powered
        }
        fn power_on(&mut self) {
            self.powered = true;
        }
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_panel_nlclient_lights_is_left_alone() {
        let (mut light, start) = (Light::default(), Instant::now());
        let mut panel = Fake { brightness: 0, powered: true, set: vec![] };
        assert!(!light.look(Wants::Rest, start, &mut panel), "dark at rest");
        assert!(!light.look(Wants::Shown, start + 60_000 * MS, &mut panel), "just woken: not yet");
        assert!(!light.look(Wants::Shown, start + 60_400 * MS, &mut panel));
        panel.brightness = 80;
        assert!(light.look(Wants::Shown, start + 60_500 * MS, &mut panel), "nlclient lit it");
        assert!(light.look(Wants::Shown, start + 70_000 * MS, &mut panel));
        assert!(light.look(Wants::Rest, start + 71_000 * MS, &mut panel), "at rest, nlclient's to put out");
        panel.brightness = 0;
        assert!(!light.look(Wants::Rest, start + 72_000 * MS, &mut panel));
        assert!(panel.set.is_empty() && light.lit == 0 && light.powered == 0);
    }

    #[test]
    fn one_it_doesnt_is_lit_and_put_out_at_rest() {
        let (mut light, start) = (Light::default(), Instant::now());
        let mut panel = Fake { brightness: 0, powered: false, set: vec![] };
        assert!(!light.look(Wants::Shown, start, &mut panel));
        assert!(light.look(Wants::Shown, start + GIVE, &mut panel));
        assert!(panel.brightness == 103 && panel.powered && light.ours());
        // Something puts it out while the cards show: lit again, but not for ever.
        for _ in 0..AGAIN {
            panel.brightness = 0;
            assert!(light.look(Wants::Shown, start + 2 * GIVE, &mut panel));
        }
        panel.brightness = 0;
        assert!(!light.look(Wants::Shown, start + 3 * GIVE, &mut panel), "put out on purpose");
        assert!(!light.look(Wants::Shown, start + 9 * GIVE, &mut panel) && !light.ours());
        assert!(!light.look(Wants::Rest, start + 10 * GIVE, &mut panel));
        // The next showing, afresh; through nlclient's own screens; and out.
        light.look(Wants::Shown, start + 11 * GIVE, &mut panel);
        assert!(light.look(Wants::Shown, start + 12 * GIVE, &mut panel));
        assert!(light.look(Wants::Nest, start + 13 * GIVE, &mut panel) && light.ours(), "not put out under nlclient's");
        assert!(!light.look(Wants::Rest, start + 14 * GIVE, &mut panel));
        assert!(panel.brightness == 0 && !light.ours() && light.lit == 2);
    }

    #[test]
    fn nlclient_takes_the_light_back() {
        let (mut light, start) = (Light::default(), Instant::now());
        let mut panel = Fake { brightness: 0, powered: true, set: vec![] };
        light.look(Wants::Shown, start, &mut panel);
        light.look(Wants::Shown, start + GIVE, &mut panel);
        panel.brightness = 80; // late, but its own
        assert!(light.look(Wants::Shown, start + 2 * GIVE, &mut panel) && !light.ours());
        assert!(light.look(Wants::Rest, start + 3 * GIVE, &mut panel));
        assert_eq!((panel.brightness, panel.set.len()), (80, 1), "nlclient's to put out");
    }

    #[test]
    fn power_off_under_what_shows_is_turned_on() {
        let (mut light, start) = (Light::default(), Instant::now());
        let mut panel = Fake { brightness: 80, powered: false, set: vec![] };
        light.look(Wants::Rest, start, &mut panel);
        assert!(!panel.powered, "at rest it may be kept dark");
        light.look(Wants::Shown, start + MS, &mut panel);
        assert!(panel.powered && light.powered == 1 && panel.set.is_empty());
    }
}
