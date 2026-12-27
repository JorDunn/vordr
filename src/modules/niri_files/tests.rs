use std::cell::Cell;
use std::path::{Path, PathBuf};

use super::*;
use crate::modules::logged::Log;

const NO_PREFERENCE: u32 = 0;
const PREFER_DARK: u32 = 1;
const PREFER_LIGHT: u32 = 2;

struct AcceptsAll;

impl Niri for AcceptsAll {
    async fn accepts(&self, _file: &Path) -> Result<bool, String> {
        Ok(true)
    }
}

#[derive(Default)]
struct FakeSystem {
    scheme: Cell<Option<u32>>,
    asked: Cell<usize>,
}

impl ColorScheme for FakeSystem {
    async fn read(&self) -> Option<u32> {
        self.asked.set(self.asked.get() + 1);
        self.scheme.get()
    }
}

/// `drive`, running in a scratch folder while a test sends it news.
struct Rig {
    settings: mpsc::Sender<Settings>,
    looks: mpsc::Sender<Look>,
    system: FakeSystem,
    folder: PathBuf,
}

impl Rig {
    async fn settings(&self, settings: impl Into<Settings>) {
        self.settings.send(settings.into()).await.unwrap();
        settle().await;
    }

    async fn look(&self, look: Look) {
        self.looks.send(look).await.unwrap();
        settle().await;
    }

    /// All settings at their defaults.
    async fn no_settings(&self) {
        self.settings(Displays::default()).await;
        self.settings(Input::default()).await;
        self.settings(Layout::default()).await;
        self.settings(KeyBindings::default()).await;
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.folder.join(name)).ok()
    }

    /// Which of the looks of [`themed`] is in the main file.
    fn mode(&self) -> &'static str {
        match self.read(MAIN_FILE) {
            None => "no file",
            Some(text) if text.contains("the dark look") => "dark",
            Some(text) if text.contains("the light look") => "light",
            Some(_) => "no look",
        }
    }
}

/// The clock is a fake one, so this costs no real time.
async fn settle() {
    tokio::time::sleep(SETTLE * 2).await;
}

async fn play(test: &str, scheme: Option<u32>, script: impl AsyncFnOnce(&Rig)) {
    let folder = std::env::temp_dir().join(format!("vordr-drive-{}-{test}", std::process::id()));
    std::fs::remove_dir_all(&folder).ok();
    let (settings, settings_in) = mpsc::channel(16);
    let (looks, looks_in) = mpsc::channel(16);
    let system = FakeSystem::default();
    system.scheme.set(scheme);
    let rig = Rig {
        settings,
        looks,
        system,
        folder,
    };
    let targets = Targets {
        outputs: Target::new(&rig.folder, OUTPUTS_FILE),
        main: Target::new(&rig.folder, MAIN_FILE),
    };
    tokio::select! {
        () = drive(settings_in, looks_in, &rig.system, targets, &AcceptsAll) => {
            panic!("it ended by itself");
        }
        () = script(&rig) => {}
    }
    std::fs::remove_dir_all(&rig.folder).ok();
}

fn themed(mode: Preference<Mode>) -> Themed<String> {
    Themed {
        mode,
        default_mode: Mode::Light,
        light: "x \"the light look\"\n".into(),
        dark: "x \"the dark look\"\n".into(),
        fallback: false,
    }
}

fn fixed(mode: Mode) -> Look {
    Look::Theme(themed(Preference::Fixed(mode)))
}

fn auto() -> Look {
    Look::Theme(themed(Preference::Auto))
}

fn system_changed() -> Look {
    Look::Heard(Setting::ColorScheme(NO_PREFERENCE))
}

#[tokio::test(start_paused = true)]
async fn a_file_waits_until_all_that_goes_into_it_is_read() {
    play("waits", None, async |rig| {
        rig.settings(Displays::default()).await;
        assert!(rig.read(OUTPUTS_FILE).is_some());
        rig.settings(Input::default()).await;
        rig.settings(Layout::default()).await;
        rig.look(fixed(Mode::Dark)).await;
        assert_eq!(rig.mode(), "no file");
        rig.settings(KeyBindings::default()).await;
        assert_eq!(rig.mode(), "dark");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fixed_mode_decides_and_the_system_is_not_asked() {
    play("fixed", Some(PREFER_LIGHT), async |rig| {
        rig.no_settings().await;
        rig.look(fixed(Mode::Dark)).await;
        rig.look(system_changed()).await;
        assert_eq!(rig.mode(), "dark");
        rig.look(fixed(Mode::Light)).await;
        assert_eq!(rig.mode(), "light");
        assert_eq!(rig.system.asked.get(), 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn with_auto_the_system_decides_and_its_changes_are_followed() {
    play("auto", Some(PREFER_DARK), async |rig| {
        rig.no_settings().await;
        rig.look(auto()).await;
        assert_eq!(rig.mode(), "dark");

        rig.system.scheme.set(Some(PREFER_LIGHT));
        rig.look(system_changed()).await;
        assert_eq!(rig.mode(), "light");

        // The portal was started again, and may say something else now.
        rig.system.scheme.set(Some(PREFER_DARK));
        rig.look(Look::PortalStarted).await;
        assert_eq!(rig.mode(), "dark");

        // Without an answer, the last one counts.
        rig.system.scheme.set(None);
        rig.look(system_changed()).await;
        assert_eq!(rig.mode(), "dark");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn with_auto_and_no_preference_or_no_portal_the_theme_decides() {
    for scheme in [None, Some(NO_PREFERENCE)] {
        play("default-mode", scheme, async |rig| {
            rig.no_settings().await;
            rig.look(auto()).await;
            assert_eq!(rig.mode(), "light");
        })
        .await;
    }
}

/// The first answer after a fixed mode can still be that mode, because the
/// portal asks our own appearance module first.
#[tokio::test(start_paused = true)]
async fn after_a_fixed_mode_the_system_is_asked_again() {
    play("fixed-to-auto", Some(PREFER_LIGHT), async |rig| {
        rig.no_settings().await;
        rig.look(auto()).await;
        rig.look(fixed(Mode::Dark)).await;
        rig.system.scheme.set(Some(PREFER_DARK));
        rig.look(auto()).await;
        assert_eq!(rig.mode(), "dark");

        rig.system.scheme.set(Some(PREFER_LIGHT));
        rig.look(system_changed()).await;
        assert_eq!(rig.mode(), "light");
    })
    .await;
}

/// It may have changed meanwhile. `appearance` forgets it too.
#[tokio::test(start_paused = true)]
async fn what_the_system_said_before_a_fixed_mode_does_not_count_afterwards() {
    play("forgotten", Some(PREFER_DARK), async |rig| {
        rig.no_settings().await;
        rig.look(auto()).await;
        assert_eq!(rig.mode(), "dark");
        rig.look(fixed(Mode::Dark)).await;
        rig.system.scheme.set(None);
        rig.look(auto()).await;
        assert_eq!(rig.mode(), "light");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_look_of_the_default_theme_is_not_written_for_a_broken_one() {
    play("fallback", None, async |rig| {
        rig.no_settings().await;
        let broken = Themed {
            fallback: true,
            ..themed(Preference::Fixed(Mode::Dark))
        };
        rig.look(Look::Theme(broken)).await;
        assert_eq!(rig.mode(), "no file");
        rig.look(fixed(Mode::Dark)).await;
        assert_eq!(rig.mode(), "dark");
    })
    .await;
}

#[test]
fn a_panic_in_the_module_gives_one_warning_and_goes_no_further() {
    let (log, _guard) = Log::capture();
    contain(|| panic!("a bad setting"));
    contain(|| Err("no home".into()));
    contain(|| Ok(()));
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    for warning in warnings {
        assert!(warning.contains("locking are not affected"), "{warning}");
    }
}
