//! The niri files, with the built daemon and a fake `niri`
//! (`tests/fakes/with-niri/niri`).
//!
//! The daemon gets an empty environment in which every folder is a scratch one,
//! and bus addresses that lead nowhere. So it cannot write to the user's real
//! niri folder, take a real sleep inhibitor or answer a real lock signal. What
//! the real niri accepts is tested in `src/modules/niri_files/`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(20);

/// Long enough for the daemon to do something that it should not do.
const QUIET: Duration = Duration::from_millis(1500);

const MAIN: &str = "midgard.kdl";
const OUTPUTS: &str = "midgard-outputs.kdl";

/// A daemon and its scratch folder. Both go when the test ends.
struct Daemon {
    folder: PathBuf,
    child: Child,
}

impl Daemon {
    /// Starts the daemon with these files in its Midgard config folder, and
    /// with `config.kdl` as the user's niri config.
    fn start(test: &str, config: &str, theme: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/with-niri");
        Self::start_with(test, config, theme, &path, |_| {})
    }

    fn start_with(
        test: &str,
        config: &str,
        theme: &str,
        path: &Path,
        prepare: impl FnOnce(&Path),
    ) -> Self {
        let folder =
            std::env::temp_dir().join(format!("vordr-niri-files-{}-{test}", std::process::id()));
        std::fs::remove_dir_all(&folder).ok();
        for name in ["midgard", "config/niri"] {
            std::fs::create_dir_all(folder.join(name)).expect("temp dir is writable");
        }
        save(&folder.join("midgard/config.toml"), config);
        save(&folder.join("midgard/theme.toml"), theme);
        save(&folder.join("config/niri/config.kdl"), "// mine\n");
        prepare(&folder.join("config/niri"));
        let nowhere = format!("unix:path={}", folder.join("no-bus").display());
        let log = std::fs::File::create(folder.join("daemon.log")).expect("temp dir is writable");
        let child = Command::new(env!("CARGO_BIN_EXE_vordr"))
            .env_clear()
            .env("NO_COLOR", "1")
            .env("PATH", path)
            .env("HOME", &folder)
            .env("XDG_CONFIG_HOME", folder.join("config"))
            .env("MIDGARD_CONFIG_DIR", folder.join("midgard"))
            .env("XDG_CONFIG_DIRS", folder.join("etc"))
            .env("XDG_DATA_DIRS", folder.join("share"))
            .env("VORDR_LOGIN_WALLPAPERS_DIR", folder.join("shared"))
            .env("DBUS_SYSTEM_BUS_ADDRESS", &nowhere)
            .env("DBUS_SESSION_BUS_ADDRESS", &nowhere)
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("a second handle"))
            .stderr(log)
            .spawn()
            .expect("the built binary starts");
        Daemon { folder, child }
    }

    fn config(&self, config: &str) {
        save(&self.folder.join("midgard/config.toml"), config);
    }

    fn theme(&self, theme: &str) {
        save(&self.folder.join("midgard/theme.toml"), theme);
    }

    /// What one of the files says, or nothing if it is not there.
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.folder.join("config/niri").join(name)).unwrap_or_default()
    }

    fn wait_for(&self, name: &str, text: &str) {
        wait_until(&format!("{text:?} in {name}"), || {
            self.read(name).contains(text)
        });
    }

    fn names(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.folder.join("config/niri")).expect("it is there");
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    /// The warnings about the niri files.
    fn warnings(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.folder.join("daemon.log")).unwrap_or_default();
        log.lines()
            .filter(|line| line.contains("WARN") || line.contains("ERROR"))
            // By module, because the scratch folder has "niri" in its name. The
            // second is about the theme, from the code shared with `appearance`.
            .filter(|line| line.contains("modules::niri_files") || line.contains("niri keeps"))
            .map(str::to_string)
            .collect()
    }

    fn assert_running(&mut self) {
        let status = self.child.try_wait().expect("our own child");
        assert_eq!(status, None, "the daemon must go on");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        std::fs::remove_dir_all(&self.folder).ok();
    }
}

/// Saves as most editors do: a new file, renamed into place.
fn save(file: &Path, text: &str) {
    let part = file.with_extension("part");
    std::fs::write(&part, text).expect("temp dir is writable");
    std::fs::rename(&part, file).expect("same folder");
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const DARK: &str = "mode = \"dark\"\n";
const ALL: &str = r#"
[input.keyboard]
repeat-rate = 41
[displays.eDP-1]
scale = 1.5
[layout]
gaps = 12
[key-bindings]
"Mod+Q" = { action = "close-window" }
"#;

#[test]
fn the_settings_and_the_look_are_in_the_two_files_and_no_other_is_touched() {
    let mut daemon = Daemon::start("written", ALL, DARK);

    daemon.wait_for(OUTPUTS, "output \"eDP-1\" {\n    scale 1.5\n}");
    for text in [
        "repeat-rate 41",
        "gaps 12.0",
        "\"Mod+Q\" { close-window; }",
        "active-color",
        "window-rule",
    ] {
        daemon.wait_for(MAIN, text);
    }
    for name in [MAIN, OUTPUTS] {
        let first = daemon.read(name).lines().next().map(str::to_string);
        assert!(
            first.is_some_and(|line| line.starts_with("//") && line.contains("will be lost")),
            "{name}"
        );
    }
    assert!(!daemon.read(MAIN).contains("output"));
    std::thread::sleep(QUIET);
    assert_eq!(daemon.names(), ["config.kdl", OUTPUTS, MAIN]);
    assert_eq!(daemon.read("config.kdl"), "// mine\n");
    assert_eq!(daemon.warnings(), [""; 0]);
    daemon.assert_running();
}

#[test]
fn changes_to_the_settings_the_theme_and_the_mode_are_followed() {
    let daemon = Daemon::start("followed", ALL, DARK);
    daemon.wait_for(MAIN, "gaps 12.0");
    let dark = daemon.read(MAIN);

    daemon.config("[layout]\ngaps = 5\n[displays.DP-1]\noff = true\n");
    daemon.wait_for(MAIN, "gaps 5.0");
    daemon.wait_for(OUTPUTS, "output \"DP-1\"");
    let main = daemon.read(MAIN);
    assert!(!main.contains("repeat-rate"), "{main}");
    assert!(!daemon.read(OUTPUTS).contains("eDP-1"));

    daemon.theme("mode = \"light\"\n");
    wait_until("the light look", || daemon.read(MAIN) != main);
    let light = daemon.read(MAIN);
    assert!(light.contains("gaps 5.0"));

    daemon.theme("theme = \"classic\"\nmode = \"light\"\n");
    wait_until("the other theme", || daemon.read(MAIN) != light);

    daemon.theme(DARK);
    daemon.config(ALL);
    wait_until("the first file", || daemon.read(MAIN) == dark);
}

#[test]
fn a_mistake_in_the_settings_or_the_theme_leaves_the_files_as_they_are() {
    let mut daemon = Daemon::start("broken-later", ALL, DARK);
    daemon.wait_for(MAIN, "gaps 12.0");
    daemon.wait_for(OUTPUTS, "scale 1.5");
    let before = [daemon.read(MAIN), daemon.read(OUTPUTS)];

    daemon.config("[layout\n");
    daemon.theme("theme = \"gone\"\nmode = \"dark\"\n");
    wait_until("both warnings", || daemon.warnings().len() >= 2);
    std::thread::sleep(QUIET);

    assert_eq!([daemon.read(MAIN), daemon.read(OUTPUTS)], before);
    let warnings = daemon.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    let about = |text: &str| warnings.iter().any(|line| line.contains(text));
    assert!(about("config.toml:1") && about("gone"), "{warnings:#?}");
    daemon.assert_running();

    daemon.config("[layout]\ngaps = 6\n");
    daemon.wait_for(MAIN, "gaps 6.0");
}

/// The first mistake is in the file as a whole, so it concerns all four tables.
#[test]
fn a_mistake_that_is_corrected_and_made_again_gives_a_second_warning() {
    let daemon = Daemon::start("mistake-again", ALL, DARK);
    daemon.wait_for(MAIN, "gaps 12.0");
    daemon.wait_for(OUTPUTS, "scale 1.5");

    let mut expected = 0;
    for mistake in ["[layout\n", "layout = 3\n"] {
        for _ in 0..2 {
            daemon.config(mistake);
            expected += 1;
            wait_until("the warning", || daemon.warnings().len() >= expected);
            std::thread::sleep(QUIET);
            // The settings are those from before the mistake, so there is
            // nothing in the files to wait for.
            daemon.config(ALL);
            std::thread::sleep(QUIET);
            let warnings = daemon.warnings();
            assert_eq!(warnings.len(), expected, "{warnings:#?}");
        }
    }
}

const LAST: &str = "// Written by Midgard. Do not edit this file: your changes will be lost.\n\
                    // the last good one\n";

fn with_last_files(niri: &Path) {
    for name in [MAIN, OUTPUTS] {
        save(&niri.join(name), LAST);
    }
}

#[test]
fn a_file_that_is_broken_at_startup_leaves_the_last_good_files() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/with-niri");
    let mut daemon = Daemon::start_with("broken-start", "[layout\n", DARK, &path, with_last_files);
    std::thread::sleep(QUIET);
    assert_eq!([daemon.read(MAIN), daemon.read(OUTPUTS)], [LAST, LAST]);
    daemon.assert_running();

    // Now nothing is set, which is also what a broken file gives.
    daemon.config("");
    wait_until("new files", || {
        daemon.read(MAIN) != LAST && daemon.read(OUTPUTS) != LAST
    });
}

#[test]
fn a_theme_that_is_broken_at_startup_leaves_the_last_good_look() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/with-niri");
    let theme = "theme = \"gone\"\n";
    let daemon = Daemon::start_with("broken-theme", ALL, theme, &path, with_last_files);
    daemon.wait_for(OUTPUTS, "scale 1.5");
    std::thread::sleep(QUIET);
    assert_eq!(daemon.read(MAIN), LAST);

    daemon.theme(DARK);
    daemon.wait_for(MAIN, "active-color");
}

/// The first is found by the shared settings crate, the second only by niri.
#[test]
fn a_wrong_value_is_left_out_with_one_warning_that_names_the_key() {
    let config = r#"
[layout]
gaps = -1
center-focused-column = "always"
[key-bindings]
"Mod+Foo" = { action = "quit" }
"Mod+Q" = { action = "close-window" }
"#;
    let mut daemon = Daemon::start("wrong-value", config, DARK);
    daemon.wait_for(MAIN, "Mod+Q");
    std::thread::sleep(QUIET);
    let main = daemon.read(MAIN);
    assert!(main.contains("center-focused-column \"always\""), "{main}");
    assert!(!main.contains("gaps") && !main.contains("Foo"), "{main}");
    let warnings = daemon.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    assert!(warnings[0].contains("layout.gaps"), "{warnings:#?}");
    assert!(
        warnings[1].contains("key-bindings.\"Mod+Foo\""),
        "{warnings:#?}"
    );
    daemon.assert_running();
}

#[test]
fn a_file_from_the_export_command_becomes_a_backup() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes/with-niri");
    let exported = "// The niri look of the Midgard theme \"index\" in dark mode.\n";
    let daemon = Daemon::start_with("export", ALL, DARK, &path, |niri| {
        save(&niri.join(MAIN), exported);
    });
    daemon.wait_for(MAIN, "gaps 12.0");
    assert_eq!(daemon.read("midgard.kdl.bak"), exported);
    let warnings = daemon.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
}

#[test]
fn without_niri_nothing_is_written_and_the_daemon_goes_on() {
    let nothing = Path::new("/nonexistent");
    let mut daemon = Daemon::start_with("no-niri", ALL, DARK, nothing, |_| {});
    wait_until("the warnings", || daemon.warnings().len() >= 2);
    std::thread::sleep(QUIET);
    assert_eq!(daemon.names(), ["config.kdl"]);
    let warnings = daemon.warnings();
    assert_eq!(warnings.len(), 2, "one for each file: {warnings:#?}");
    daemon.assert_running();
}
