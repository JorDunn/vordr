//! `vordr --check-config`, run as a real program against a scratch folder.
//!
//! Teaching note: the unit tests in `src/config.rs` hand a folder straight to
//! the loader. These tests start the built binary instead, because which file
//! is read depends on environment variables, and a test must not change those
//! for its own process (all tests in one binary share them). A child process
//! gets its own environment, so nothing here can read the user's real files.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A folder of its own for one test, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(test: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vordr-cli-{}-{test}", std::process::id()));
        std::fs::remove_dir_all(&path).ok();
        std::fs::create_dir_all(&path).expect("temp dir is writable");
        Scratch(path)
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.0.join(name);
        let folder = path.parent().expect("the file is in the scratch folder");
        std::fs::create_dir_all(folder).expect("temp dir is writable");
        std::fs::write(&path, contents).expect("temp dir is writable");
        path
    }

    /// Runs `--check-config` with `HOME` and the system folder inside the
    /// scratch folder, plus `extra` variables. Returns everything it printed,
    /// warnings and settings together, for the tests that do not care which of
    /// the two output streams a line is on.
    fn check_config(&self, extra: &[(&str, &Path)]) -> String {
        let output = self.run(extra);
        [output.stdout, output.stderr]
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .concat()
    }

    /// The same run, with the two output streams kept apart.
    fn run(&self, extra: &[(&str, &Path)]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_vordr"))
            .arg("--check-config")
            .env_clear()
            .env("NO_COLOR", "1")
            .env("HOME", &self.0)
            .env("XDG_CONFIG_DIRS", self.0.join("etc"))
            .envs(extra.iter().copied())
            .output()
            .expect("the built binary starts");
        assert!(output.status.success(), "{output:?}");
        output
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn assert_warnings(output: &str, count: usize) {
    assert_eq!(output.matches("WARN").count(), count, "{output}");
}

fn assert_defaults(output: &str) {
    assert!(
        output.contains(r#"locker: "midgard-lockscreen""#),
        "{output}"
    );
    assert!(output.contains("lock_before_sleep: true"), "{output}");
    assert!(output.contains("lock_after: None"), "{output}");
    assert!(output.contains("power_off_after: None"), "{output}");
}

const FULL_TABLE: &str = r#"
[session]
locker = "swaylock"
lock-before-sleep = false

[session.idle]
lock-after-secs = 77
power-off-after-secs = 154
"#;

fn assert_full_table(output: &str) {
    assert!(output.contains(r#"locker: "swaylock""#), "{output}");
    assert!(output.contains("lock_before_sleep: false"), "{output}");
    assert!(output.contains("77s"), "{output}");
    assert!(output.contains("154s"), "{output}");
}

#[test]
fn the_session_table_is_read_from_the_midgard_config_folder() {
    let scratch = Scratch::new("midgard-dir");
    scratch.write("custom/config.toml", FULL_TABLE);

    let output = scratch.check_config(&[("MIDGARD_CONFIG_DIR", &scratch.0.join("custom"))]);

    assert_full_table(&output);
    assert_warnings(&output, 0);
}

#[test]
fn the_session_table_is_read_from_the_home_folder() {
    let scratch = Scratch::new("home");
    scratch.write(".config/midgard/config.toml", FULL_TABLE);

    let output = scratch.check_config(&[]);

    assert_full_table(&output);
    assert_warnings(&output, 0);
}

#[test]
fn no_file_gives_the_defaults_without_a_warning() {
    let scratch = Scratch::new("no-file");

    let output = scratch.check_config(&[]);

    assert_defaults(&output);
    assert_warnings(&output, 0);
}

#[test]
fn a_broken_file_gives_the_defaults_and_one_warning_with_the_file() {
    let scratch = Scratch::new("broken");
    let file = scratch.write(
        ".config/midgard/config.toml",
        "[session]\nlock-before-sleep = false\n[panel\n",
    );

    let output = scratch.check_config(&[]);

    assert_defaults(&output);
    assert_warnings(&output, 1);
    assert!(output.contains(&file.display().to_string()), "{output}");
}

#[test]
fn an_old_file_is_not_read_and_one_warning_names_both_files() {
    let scratch = Scratch::new("old-file");
    let old = scratch.write(
        ".config/saola/session.toml",
        "locker = \"swaylock\"\nlock-before-sleep = false\n[idle]\nlock-after-secs = 77\n",
    );
    // The shared file exists, but only another app has a table in it.
    let new = scratch.write(".config/midgard/config.toml", "[panel]\nclock = true\n");

    let output = scratch.check_config(&[]);

    assert_defaults(&output);
    assert_warnings(&output, 1);
    assert!(output.contains(&old.display().to_string()), "{output}");
    assert!(output.contains(&new.display().to_string()), "{output}");
}

#[test]
fn an_old_file_beside_a_session_table_is_not_mentioned() {
    let scratch = Scratch::new("old-and-new");
    scratch.write(".config/saola/session.toml", "locker = \"old\"\n");
    scratch.write(".config/midgard/config.toml", FULL_TABLE);

    let output = scratch.check_config(&[]);

    assert_full_table(&output);
    assert_warnings(&output, 0);
}

#[test]
fn a_bad_setting_gives_a_warning_with_the_full_path_of_the_file() {
    let scratch = Scratch::new("bad-value");
    let file = scratch.write(
        ".config/midgard/config.toml",
        "[session]\nlocker = 7\nlock-before-sleep = 7\n[session.idle]\nlock-after-secs = 0\n",
    );

    let output = scratch.check_config(&[]);

    assert_warnings(&output, 3);
    let named = format!("{}: [session", file.display());
    assert_eq!(output.matches(&named).count(), 3, "{output}");
}

#[test]
fn warnings_go_to_standard_error_and_only_the_settings_to_standard_output() {
    let scratch = Scratch::new("streams");
    scratch.write(".config/midgard/config.toml", "[session]\nlocker = 7\n");

    let output = scratch.run(&[]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.starts_with("SessionConfig {"), "{stdout}");
    assert!(!stdout.contains("WARN"), "{stdout}");
    assert!(stderr.contains("WARN"), "{stderr}");
    assert!(!stderr.contains("SessionConfig"), "{stderr}");
}
