//! The wallpaper, with the built daemon and a fake `swaybg`
//! (`tests/fakes/swaybg`).
//!
//! The daemon gets an empty environment and bus addresses that lead nowhere.
//! So it cannot take a real sleep inhibitor, answer a real lock signal, or read
//! the user's files. With no idle timeouts it opens no Wayland connection
//! either. The timing of restarts is tested in `src/modules/wallpaper.rs`,
//! where the clock is a fake too.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, test_kill_process};

const PATIENCE: Duration = Duration::from_secs(20);

/// Long enough for the daemon to do something that it should not do.
const QUIET: Duration = Duration::from_millis(1500);

/// A daemon and its scratch folder. Both go when the test ends.
struct Daemon {
    folder: PathBuf,
    child: Child,
}

impl Daemon {
    /// Starts the daemon with `config` as its `config.toml`. `{dir}` in it
    /// stands for the scratch folder, which holds `one.png` and `two.png`.
    fn start(test: &str, config: &str) -> Self {
        let fakes = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes");
        Self::start_with_path(test, config, &fakes)
    }

    fn start_with_path(test: &str, config: &str, path: &Path) -> Self {
        let folder =
            std::env::temp_dir().join(format!("vordr-wallpaper-{}-{test}", std::process::id()));
        std::fs::remove_dir_all(&folder).ok();
        std::fs::create_dir_all(&folder).expect("temp dir is writable");
        for image in ["one.png", "two.png"] {
            std::fs::write(folder.join(image), "").expect("temp dir is writable");
        }
        save(&folder, config);
        let nowhere = format!("unix:path={}", folder.join("no-bus").display());
        let log = std::fs::File::create(folder.join("daemon.log")).expect("temp dir is writable");
        let child = Command::new(env!("CARGO_BIN_EXE_vordr"))
            .env_clear()
            .env("NO_COLOR", "1")
            .env("PATH", path)
            .env("HOME", &folder)
            .env("MIDGARD_CONFIG_DIR", &folder)
            // The daemon also writes files next to the user's niri config.
            .env("XDG_CONFIG_HOME", folder.join("config"))
            .env("NIRI_CONFIG", folder.join("niri/config.kdl"))
            .env("XDG_CONFIG_DIRS", folder.join("etc"))
            .env("DBUS_SYSTEM_BUS_ADDRESS", &nowhere)
            .env("DBUS_SESSION_BUS_ADDRESS", &nowhere)
            .env("VORDR_LOGIN_WALLPAPERS_DIR", folder.join("shared"))
            .env("SWAYBG_LOG", folder.join("swaybg.log"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("a second handle"))
            .stderr(log)
            .spawn()
            .expect("the built binary starts");
        Daemon { folder, child }
    }

    /// The pid and arguments of every `swaybg` started so far.
    fn started(&self) -> Vec<(Pid, String)> {
        let log = std::fs::read_to_string(self.folder.join("swaybg.log")).unwrap_or_default();
        log.split_inclusive('\n')
            .filter_map(|line| {
                let (pid, args) = line.strip_suffix('\n')?.split_once(' ')?;
                Some((Pid::from_raw(pid.parse().ok()?)?, args.to_string()))
            })
            .collect()
    }

    /// Waits for `count` starts, and returns the last one.
    fn wait_for_start(&self, count: usize) -> (Pid, String) {
        wait_until("swaybg to start", || self.started().len() >= count);
        let started = self.started();
        assert_eq!(started.len(), count, "{started:?}");
        started[count - 1].clone()
    }

    fn args(&self, image: &str) -> String {
        format!("-i {} -m fill", self.folder.join(image).display())
    }

    fn warnings(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.folder.join("daemon.log")).unwrap_or_default();
        // `niri_files.rs` reads `config.toml` too, and has its own warnings
        // (`tests/niri_files.rs`).
        let about = |line: &&str| {
            (line.contains("wallpaper") || line.contains("config.toml"))
                && !line.contains("modules::niri_files")
        };
        log.lines()
            .filter(|line| line.contains("WARN") || line.contains("ERROR"))
            .filter(about)
            .map(str::to_string)
            .collect()
    }

    /// Waits for one warning, and checks that it stays the only one and that
    /// the daemon runs on.
    fn assert_one_warning(&mut self, about: &str) {
        wait_until("a warning", || !self.warnings().is_empty());
        std::thread::sleep(QUIET);
        let warnings = self.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains(about), "{warnings:#?}");
        self.assert_running();
    }

    fn assert_running(&mut self) {
        let status = self.child.try_wait().expect("our own child");
        assert_eq!(status, None, "the daemon must go on");
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).expect("the daemon runs");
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
fn save(folder: &Path, config: &str) {
    let config = config.replace("{dir}", &folder.display().to_string());
    std::fs::write(folder.join("part"), config).expect("temp dir is writable");
    std::fs::rename(folder.join("part"), folder.join("config.toml")).expect("same folder");
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn runs(pid: Pid) -> bool {
    test_kill_process(pid).is_ok()
}

const ONE: &str = "[wallpaper]\npath = \"{dir}/one.png\"\n";
const TWO: &str = "[wallpaper]\npath = \"{dir}/two.png\"\n";

#[test]
fn swaybg_fills_the_screen_with_the_image_and_ends_with_the_daemon() {
    let mut daemon = Daemon::start("shown", ONE);

    let (swaybg, args) = daemon.wait_for_start(1);
    assert_eq!(args, daemon.args("one.png"));
    assert_eq!(daemon.warnings(), [""; 0]);

    daemon.signal(Signal::TERM);
    assert!(daemon.child.wait().expect("our own child").success());
    wait_until("swaybg to end", || !runs(swaybg));
}

#[test]
fn a_killed_daemon_leaves_no_swaybg_behind() {
    let mut daemon = Daemon::start("killed", ONE);
    let (swaybg, _) = daemon.wait_for_start(1);

    daemon.signal(Signal::KILL);
    daemon.child.wait().expect("our own child");

    wait_until("swaybg to end", || !runs(swaybg));
}

#[test]
fn a_changed_path_starts_the_new_image_while_the_old_one_is_still_up() {
    let mut daemon = Daemon::start("changed", ONE);
    let (old, _) = daemon.wait_for_start(1);

    save(&daemon.folder, TWO);

    let (new, args) = daemon.wait_for_start(2);
    assert_eq!(args, daemon.args("two.png"));
    assert!(runs(old), "the old image must stay until the new one is up");
    wait_until("the old swaybg to end", || !runs(old));
    assert!(runs(new));
    daemon.assert_running();
}

#[test]
fn without_a_path_no_swaybg_is_started() {
    let mut daemon = Daemon::start("no-path", "[session]\n");

    std::thread::sleep(QUIET);

    assert_eq!(daemon.started(), []);
    assert_eq!(daemon.warnings(), [""; 0]);
    daemon.assert_running();
}

#[test]
fn a_removed_path_stops_only_our_own_swaybg() {
    let mut daemon = Daemon::start("removed", ONE);
    let (ours, _) = daemon.wait_for_start(1);
    let mut theirs = Command::new("tests/fakes/swaybg")
        .env("SWAYBG_LOG", "/dev/null")
        .spawn()
        .expect("the fake starts");

    save(&daemon.folder, "[session]\n");

    wait_until("our swaybg to end", || !runs(ours));
    let untouched = theirs.try_wait().expect("our own child").is_none();
    theirs.kill().ok();
    theirs.wait().ok();
    assert!(untouched, "the user's own swaybg must run on");
    daemon.assert_running();
}

#[test]
fn a_missing_swaybg_gives_one_warning() {
    let mut daemon = Daemon::start_with_path("no-swaybg", ONE, Path::new("/nonexistent"));
    daemon.assert_one_warning("swaybg");
}

#[test]
fn a_missing_image_gives_one_warning_and_keeps_the_old_one() {
    let mut daemon = Daemon::start("no-image", ONE);
    let (old, _) = daemon.wait_for_start(1);

    save(&daemon.folder, &ONE.replace("one.png", "missing.png"));

    daemon.assert_one_warning("missing.png");
    assert!(runs(old));
    assert_eq!(daemon.started().len(), 1);
}

#[test]
fn a_file_that_is_broken_at_startup_gives_one_warning() {
    let mut daemon = Daemon::start("broken-start", "[wallpaper\n");
    daemon.assert_one_warning("config.toml:1");
    assert_eq!(daemon.started(), []);

    save(&daemon.folder, ONE);
    daemon.wait_for_start(1);
}

#[test]
fn a_file_that_breaks_later_gives_one_warning_and_keeps_the_wallpaper() {
    let mut daemon = Daemon::start("broken-later", ONE);
    let (old, _) = daemon.wait_for_start(1);

    save(&daemon.folder, "[wallpaper\n");

    daemon.assert_one_warning("config.toml:1");
    assert!(runs(old));
}

#[test]
fn a_wrong_value_gives_one_warning() {
    let mut daemon = Daemon::start("wrong-value", "[wallpaper]\npath = \"one.png\"\n");
    daemon.assert_one_warning("must be absolute");
    assert_eq!(daemon.started(), []);
}
