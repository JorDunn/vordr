//! What other toolkits should be told, as a pure state machine: no D-Bus, no
//! files and no clock. The driver in the parent module feeds it events and
//! carries out what it answers.
//!
//! The rule that everything here serves: with `mode = "auto"`, Midgard
//! follows the system color scheme, and it learns that scheme from the same
//! portal this module answers. So with `auto` this module has **no** color
//! scheme of its own. The portal then asks the next backend, which has the
//! user's GSettings value, and nothing of ours can come back to us.

use midgard_theme::{Mode, Preference};

/// Red, green and blue in sRGB, each from 0 to 1, as the portal wants them.
pub type Rgb = [f64; 3];

/// One value in the portal's `org.freedesktop.appearance` namespace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Setting {
    /// 0 is no preference, 1 dark and 2 light.
    ColorScheme(u32),
    AccentColor(Rgb),
}

/// The user's mode, and what one reader needs of the theme in each mode: the
/// accent color for other toolkits, or a text for `modules/niri_files`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Themed<L = Rgb> {
    pub mode: Preference<Mode>,
    /// The mode for `auto` when the system has no preference.
    pub default_mode: Mode,
    pub light: L,
    pub dark: L,
    /// The user's theme could not be loaded, now or before, so `light` and
    /// `dark` are those of the default theme.
    pub fallback: bool,
}

impl<L> Themed<L> {
    /// The one rule for which mode is in force. `system` is what the system
    /// prefers, if that is known.
    pub fn mode_in_force(&self, system: Option<Mode>) -> Mode {
        match self.mode {
            Preference::Fixed(mode) => mode,
            Preference::Auto => system.unwrap_or(self.default_mode),
        }
    }

    pub fn look(&self, mode: Mode) -> &L {
        match mode {
            Mode::Light => &self.light,
            Mode::Dark => &self.dark,
        }
    }
}

/// What the backend answers to a read. `None`: not ours, ask the next one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Served {
    pub color_scheme: Option<u32>,
    pub accent: Option<Rgb>,
}

/// What the driver does after a theme change, in this order.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// Read the system color scheme through the portal, and pass it to
    /// [`Policy::system`]. Only after [`Policy::served`] is in force: the
    /// portal asks this backend first.
    pub read_system: bool,
    pub signals: Vec<Setting>,
}

/// What the driver does about a change signal it heard from the portal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    Nothing,
    ReadSystem,
    /// Apps were told something else than what we serve. Call
    /// [`Policy::correct`] when things have been quiet for a moment.
    CheckLater,
}

#[derive(Debug, Default)]
pub struct Policy {
    themed: Option<Themed>,
    served: Served,
    /// The system's own scheme, read while the mode is `auto`. `None`: no
    /// preference, or not known.
    system: Option<Mode>,
    /// The mode went from fixed to `auto`, and apps still have this value of
    /// ours. They are owed the system's value.
    owed: Option<u32>,
    /// The accent in our last signal.
    told_accent: Option<Rgb>,
    heard_scheme: Option<u32>,
    heard_accent: Option<Rgb>,
}

impl Policy {
    /// What a read must be answered with now.
    pub fn served(&self) -> Served {
        self.served
    }

    /// The user's theme or mode is now this one.
    pub fn theme(&mut self, themed: Themed) -> Step {
        let before = self.served;
        let first = self.themed.is_none();
        self.themed = Some(themed);
        match themed.mode {
            Preference::Fixed(mode) => {
                self.owed = None;
                let scheme = scheme_of(mode);
                self.served = Served {
                    color_scheme: Some(scheme),
                    accent: Some(*themed.look(mode)),
                };
                let mut signals = Vec::new();
                if before.color_scheme != Some(scheme) {
                    signals.push(Setting::ColorScheme(scheme));
                }
                signals.extend(self.new_accent());
                Step {
                    read_system: false,
                    signals,
                }
            }
            Preference::Auto => {
                self.served.color_scheme = None;
                self.heard_scheme = None;
                if let Some(ours) = before.color_scheme {
                    // Our own value says nothing about the system.
                    self.owed = Some(ours);
                    self.system = None;
                }
                if first || before.color_scheme.is_some() {
                    // The accent waits for the system's mode, so that apps
                    // do not get the wrong one for a moment.
                    return Step {
                        read_system: true,
                        signals: Vec::new(),
                    };
                }
                Step {
                    read_system: false,
                    signals: self.follow_system().into_iter().collect(),
                }
            }
        }
    }

    /// The portal answered with the system's color scheme. An answer that
    /// comes after the mode was fixed again is of no use, and is ignored.
    pub fn system(&mut self, scheme: u32) -> Vec<Setting> {
        if !self.follows_system() {
            return Vec::new();
        }
        self.system = mode_of(scheme);
        let mut signals = Vec::new();
        if self.owed.take().is_some_and(|ours| ours != scheme) {
            signals.push(Setting::ColorScheme(scheme));
        }
        signals.extend(self.follow_system());
        signals
    }

    /// The portal gave no answer. What was known stays in force. What apps
    /// are owed stays owed, until an answer comes.
    pub fn system_unknown(&mut self) -> Vec<Setting> {
        if !self.follows_system() {
            return Vec::new();
        }
        self.follow_system().into_iter().collect()
    }

    /// The portal told all apps that a setting has a new value. It passes on
    /// the signals of every backend, also of those that it asks after us, so
    /// the value may be one that a read does not give.
    pub fn heard(&mut self, setting: Setting) -> Heard {
        let differs = match setting {
            Setting::ColorScheme(_) if self.follows_system() => return Heard::ReadSystem,
            Setting::ColorScheme(scheme) => {
                self.heard_scheme = Some(scheme);
                self.served.color_scheme.is_some_and(|ours| ours != scheme)
            }
            Setting::AccentColor(accent) => {
                self.heard_accent = Some(accent);
                self.served.accent.is_some_and(|ours| ours != accent)
            }
        };
        if differs {
            Heard::CheckLater
        } else {
            Heard::Nothing
        }
    }

    /// Our values, where the last signal that apps got said something else.
    pub fn correct(&mut self) -> Vec<Setting> {
        let mut signals = Vec::new();
        if let (Some(ours), Some(heard)) = (self.served.color_scheme, self.heard_scheme.take())
            && ours != heard
        {
            signals.push(Setting::ColorScheme(ours));
        }
        if let (Some(ours), Some(heard)) = (self.served.accent, self.heard_accent.take())
            && ours != heard
        {
            signals.push(Setting::AccentColor(ours));
        }
        signals
    }

    /// Every value we serve now.
    pub fn all(&self) -> Vec<Setting> {
        let scheme = self.served.color_scheme.map(Setting::ColorScheme);
        let accent = self.served.accent.map(Setting::AccentColor);
        scheme.into_iter().chain(accent).collect()
    }

    /// Whether the mode is `auto`.
    pub fn follows_system(&self) -> bool {
        self.themed.is_some_and(|t| t.mode == Preference::Auto)
    }

    /// With `auto`: take the accent of the mode that Midgard apps are in.
    fn follow_system(&mut self) -> Option<Setting> {
        let themed = self.themed?;
        self.served.accent = Some(*themed.look(themed.mode_in_force(self.system)));
        self.new_accent()
    }

    fn new_accent(&mut self) -> Option<Setting> {
        if self.told_accent == self.served.accent {
            return None;
        }
        self.told_accent = self.served.accent;
        self.served.accent.map(Setting::AccentColor)
    }
}

fn scheme_of(mode: Mode) -> u32 {
    match mode {
        Mode::Dark => 1,
        Mode::Light => 2,
    }
}

/// Unknown values count as no preference, as the portal's documentation says.
pub fn mode_of(scheme: u32) -> Option<Mode> {
    match scheme {
        1 => Some(Mode::Dark),
        2 => Some(Mode::Light),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHT: Rgb = [0.0, 0.0, 0.0];
    const DARK: Rgb = [1.0, 0.5, 0.0];
    const NO_PREFERENCE: u32 = 0;
    const PREFER_DARK: u32 = 1;
    const PREFER_LIGHT: u32 = 2;

    fn themed(mode: Preference<Mode>) -> Themed {
        Themed {
            mode,
            default_mode: Mode::Light,
            light: LIGHT,
            dark: DARK,
            fallback: false,
        }
    }

    fn fixed(mode: Mode) -> Themed {
        themed(Preference::Fixed(mode))
    }

    fn auto() -> Themed {
        themed(Preference::Auto)
    }

    #[test]
    fn a_fixed_mode_serves_its_scheme_and_accent() {
        for (mode, scheme, accent) in [
            (Mode::Dark, PREFER_DARK, DARK),
            (Mode::Light, PREFER_LIGHT, LIGHT),
        ] {
            let mut policy = Policy::default();
            let step = policy.theme(fixed(mode));
            assert!(!step.read_system);
            assert_eq!(
                step.signals,
                [Setting::ColorScheme(scheme), Setting::AccentColor(accent)]
            );
            assert_eq!(
                policy.served(),
                Served {
                    color_scheme: Some(scheme),
                    accent: Some(accent)
                }
            );
        }
    }

    #[test]
    fn auto_never_serves_a_scheme_and_takes_the_accent_of_the_system_mode() {
        for (scheme, accent) in [
            (PREFER_DARK, DARK),
            (PREFER_LIGHT, LIGHT),
            (NO_PREFERENCE, LIGHT),
            (7, LIGHT),
        ] {
            let mut policy = Policy::default();
            assert_eq!(
                policy.theme(auto()),
                Step {
                    read_system: true,
                    signals: vec![]
                }
            );
            assert_eq!(policy.system(scheme), [Setting::AccentColor(accent)]);
            assert_eq!(
                policy.served(),
                Served {
                    color_scheme: None,
                    accent: Some(accent)
                }
            );
        }
    }

    #[test]
    fn auto_uses_the_themes_default_mode_when_the_system_has_no_preference() {
        let mut policy = Policy::default();
        policy.theme(Themed {
            default_mode: Mode::Dark,
            ..auto()
        });
        assert_eq!(policy.system(NO_PREFERENCE), [Setting::AccentColor(DARK)]);
    }

    #[test]
    fn a_change_between_fixed_modes_signals_both_values() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        let step = policy.theme(fixed(Mode::Light));
        assert_eq!(
            step.signals,
            [
                Setting::ColorScheme(PREFER_LIGHT),
                Setting::AccentColor(LIGHT)
            ]
        );
    }

    #[test]
    fn a_change_of_theme_alone_signals_only_the_accent() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        let step = policy.theme(Themed {
            dark: [0.1, 0.2, 0.3],
            ..fixed(Mode::Dark)
        });
        assert_eq!(step.signals, [Setting::AccentColor([0.1, 0.2, 0.3])]);
    }

    #[test]
    fn a_theme_change_in_auto_keeps_the_known_system_mode() {
        let mut policy = Policy::default();
        policy.theme(auto());
        policy.system(PREFER_DARK);
        let step = policy.theme(Themed {
            dark: [0.1, 0.2, 0.3],
            ..auto()
        });
        assert_eq!(
            step,
            Step {
                read_system: false,
                signals: vec![Setting::AccentColor([0.1, 0.2, 0.3])]
            }
        );
    }

    /// The feedback loop: a dark mode that we served must not make `auto`
    /// dark on a light system.
    #[test]
    fn leaving_a_fixed_mode_drops_our_scheme_before_the_system_is_read() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        let step = policy.theme(auto());
        assert!(step.read_system);
        assert!(step.signals.is_empty());
        assert_eq!(policy.served().color_scheme, None);
        assert_eq!(
            policy.system(PREFER_LIGHT),
            [
                Setting::ColorScheme(PREFER_LIGHT),
                Setting::AccentColor(LIGHT)
            ]
        );
    }

    #[test]
    fn leaving_a_fixed_mode_that_the_system_shares_signals_nothing() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        policy.theme(auto());
        assert!(policy.system(PREFER_DARK).is_empty());
    }

    #[test]
    fn apps_get_the_systems_scheme_later_when_the_portal_did_not_answer() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        policy.theme(auto());
        // Our dark value is not taken for the system's: this is the default.
        assert_eq!(policy.system_unknown(), [Setting::AccentColor(LIGHT)]);
        assert_eq!(
            policy.system(NO_PREFERENCE),
            [Setting::ColorScheme(NO_PREFERENCE)]
        );
        // Only once.
        assert!(policy.system(PREFER_LIGHT).is_empty());
    }

    #[test]
    fn an_unanswered_read_keeps_the_system_mode_that_was_known() {
        let mut policy = Policy::default();
        policy.theme(auto());
        policy.system(PREFER_DARK);
        assert!(policy.system_unknown().is_empty());
        assert_eq!(policy.served().accent, Some(DARK));
    }

    #[test]
    fn two_quick_changes_end_in_the_last_one() {
        // To auto and back before the portal answered: the late answer must
        // change nothing.
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        policy.theme(auto());
        policy.theme(fixed(Mode::Light));
        assert!(policy.system(PREFER_DARK).is_empty());
        assert!(policy.system_unknown().is_empty());
        assert_eq!(policy.served().color_scheme, Some(PREFER_LIGHT));
        assert_eq!(policy.served().accent, Some(LIGHT));

        // Through a fixed mode and back to auto: the system counts, not the
        // mode in between.
        let mut policy = Policy::default();
        policy.theme(auto());
        policy.system(PREFER_LIGHT);
        policy.theme(fixed(Mode::Dark));
        assert!(policy.theme(auto()).read_system);
        assert_eq!(
            policy.system(PREFER_LIGHT),
            [
                Setting::ColorScheme(PREFER_LIGHT),
                Setting::AccentColor(LIGHT)
            ]
        );
    }

    #[test]
    fn in_auto_a_changed_scheme_is_read_and_not_taken_from_the_signal() {
        let mut policy = Policy::default();
        policy.theme(auto());
        policy.system(PREFER_LIGHT);
        assert_eq!(
            policy.heard(Setting::ColorScheme(PREFER_DARK)),
            Heard::ReadSystem
        );
        assert_eq!(policy.served().accent, Some(LIGHT));
        assert_eq!(policy.system(PREFER_DARK), [Setting::AccentColor(DARK)]);
    }

    #[test]
    fn our_own_signals_coming_back_cause_nothing() {
        let mut policy = Policy::default();
        for signal in policy.theme(fixed(Mode::Dark)).signals {
            assert_eq!(policy.heard(signal), Heard::Nothing);
        }
        assert!(policy.correct().is_empty());
    }

    #[test]
    fn another_backends_signal_is_corrected_once_with_a_fixed_mode() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        assert_eq!(
            policy.heard(Setting::ColorScheme(PREFER_LIGHT)),
            Heard::CheckLater
        );
        assert_eq!(
            policy.heard(Setting::AccentColor([0.2, 0.2, 0.9])),
            Heard::CheckLater
        );
        assert_eq!(
            policy.correct(),
            [
                Setting::ColorScheme(PREFER_DARK),
                Setting::AccentColor(DARK)
            ]
        );
        assert!(policy.correct().is_empty());
    }

    /// `libmidgard` writes GSettings as it saves the new mode, so the other
    /// backend's signal comes before we have read the file. That is no
    /// mistake to correct, or apps would flash the old mode.
    #[test]
    fn a_signal_that_runs_ahead_of_the_file_is_not_corrected() {
        let mut policy = Policy::default();
        policy.theme(fixed(Mode::Dark));
        assert_eq!(
            policy.heard(Setting::ColorScheme(PREFER_LIGHT)),
            Heard::CheckLater
        );
        policy.theme(fixed(Mode::Light));
        assert!(policy.correct().is_empty());
    }

    #[test]
    fn all_gives_only_what_is_served() {
        let mut policy = Policy::default();
        assert!(policy.all().is_empty());
        policy.theme(fixed(Mode::Dark));
        assert_eq!(
            policy.all(),
            [
                Setting::ColorScheme(PREFER_DARK),
                Setting::AccentColor(DARK)
            ]
        );
        policy.theme(auto());
        policy.system(PREFER_DARK);
        assert_eq!(policy.all(), [Setting::AccentColor(DARK)]);
    }
}
