//! The `[session]` table of the shared `config.toml` — idle timeouts, the
//! locker command, and the before-sleep-lock toggle.
//!
//! # Who does what (teaching note)
//!
//! All Midgard apps share one settings file, `~/.config/midgard/config.toml`,
//! and each app owns one table in it. The `midgard-config` crate finds the
//! file, parses it and picks our table out; it is the only place with rules
//! about where the file is. This module says what the table *means*. The two
//! meet in [`SessionTable`], which the crate fills in through serde's
//! `Deserialize` trait.
//!
//! The file is entirely optional, every knob has a built-in default, and it
//! is read **once at startup** — no live reload (a daemon restart via
//! `systemctl --user restart` is cheap enough that live-reload isn't worth
//! the complexity).
//!
//! # Schema
//!
//! ```toml
//! # ~/.config/midgard/config.toml — every key optional.
//! [session]
//! locker = "midgard-lockscreen" # default; any command to spawn
//! lock-before-sleep = true      # default
//!
//! [session.idle]
//! lock-after-secs = 300         # whole seconds; omit to disable the idle lock
//! power-off-after-secs = 600    # whole seconds; omit to disable output power-off
//! ```
//!
//! A key belongs to the table header above it. A `lock-before-sleep` written
//! under `[session.idle]` is an unknown key there: it is ignored, and
//! before-sleep locking keeps its default (on).
//!
//! # Why `-secs` in the timeout key names
//!
//! The unit is in the name because the first config format of this daemon
//! counted whole **minutes** under the bare name `lock-after`. Reusing that
//! name with a silently changed unit would turn a copied-over `lock-after = 5`
//! into a five-*second* lock loop. Seconds also let the nested-niri testing
//! procedure (CLAUDE.md) use timeouts below a minute.
//!
//! # Why the table is walked by hand
//!
//! `#[derive(Deserialize)]` stops at the first value that doesn't fit, and
//! `midgard-config` then has nothing but the defaults to give: one typo in a
//! timeout would also throw away `locker`. So [`SessionTable`] visits the
//! table key by key, and [`Field`] keeps a value that doesn't fit as an error
//! message beside its key instead of failing the whole table.
//!
//! # Resilience rules (binding)
//!
//! A daemon whose whole job is keeping the session locked must never let a
//! config typo turn that job off — the failure severity order in CLAUDE.md
//! ranks "machine suspends or idles with the session unlocked/exposed" as
//! the single worst outcome:
//!
//! - **No file, or no `[session]` in it** → [`SessionConfig::default`],
//!   silently. The one exception to the silence is a leftover settings file
//!   from before the shared one: see [`leftover_file_warning`].
//! - **A file that cannot be read or is not valid TOML, or a `session` that is
//!   not a table** → one warning that names the file, then the defaults for
//!   everything. A broken file can silence the idle lock (which is off by
//!   default anyway) but never before-sleep locking.
//! - **One bad value** → a warning that names the key, and only that setting
//!   gets its default.
//! - **Unknown keys** → silently ignored, so a future knob can be added
//!   without an older daemon complaining about it.
//!
//! No path resolves `lock-before-sleep` to `false` other than an explicit,
//! well-formed `lock-before-sleep = false` in `[session]`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use midgard_config::{Config, ConfigError};
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};

/// The table in `config.toml` that belongs to this daemon.
const TABLE: &str = "session";

/// The files this daemon read before the shared `config.toml`, newest first.
/// Nothing ever parses them; see [`leftover_file_warning`].
const OLD_FILE_NAMES: [&str; 2] = ["session.toml", "session.kdl"];

/// `locker`'s default value — see the module doc comment's schema section.
const DEFAULT_LOCKER: &str = "midgard-lockscreen";

/// The whole of `[session]`, resolved to typed values — loaded once at boot
/// (`SessionConfig::load`, called from `main.rs`) and never re-read
/// (module doc comment: no live reload).
///
/// Derives `Debug`/`PartialEq` for the same two reasons the siblings'
/// config structs do: `assert_eq!` in the tests below needs both, and the
/// `Debug` impl is what `main.rs`'s `--check-config` prints, which is also
/// what keeps every field here "used" as far as `cargo clippy -D
/// warnings`'s dead-code lint is concerned.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionConfig {
    /// The `[session.idle]` table — see [`IdleConfig`].
    pub idle: IdleConfig,
    /// `locker = "command"` — see the module doc comment's schema section.
    /// Never empty: an empty or absent value resolves to
    /// [`DEFAULT_LOCKER`].
    pub locker: String,
    /// `lock-before-sleep = <bool>` — see the module doc comment's schema
    /// and resilience-rules sections. Defaults `true` on every fallback
    /// path, not just the happy path.
    pub lock_before_sleep: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            idle: IdleConfig::default(),
            locker: DEFAULT_LOCKER.to_string(),
            lock_before_sleep: true,
        }
    }
}

/// The `[session.idle]` table's two independently-optional timeouts, resolved to
/// [`Duration`]s. The on-disk keys carry a `-secs` suffix (module doc
/// comment: the unit is in the name on purpose); the Rust fields do not,
/// because a [`Duration`] already carries its own unit. `None` means "this
/// action is disabled", not "use some other timeout" — there is no built-in
/// non-`None` default for either field (module doc comment: idle policy is
/// opt-in, unlike before-sleep locking, which is opt-out).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IdleConfig {
    /// `idle.lock-after-secs` — spawn the locker after this long with no
    /// `ext-idle-notify-v1` activity. Stage 5 consumes this.
    pub lock_after: Option<Duration>,
    /// `idle.power-off-after-secs` — run `niri msg action
    /// power-off-monitors` after this long idle. Stage 5 consumes this,
    /// independent of `lock_after`.
    pub power_off_after: Option<Duration>,
}

impl SessionConfig {
    /// Load the config at boot. Never fails — see the module doc comment's
    /// resilience rules; every problem is logged with `tracing::warn!` and
    /// falls back to a default. Called exactly once, from `main.rs`.
    pub fn load() -> Self {
        let leftover = || {
            leftover_file_warning(
                &old_config_dir(
                    std::env::var_os("SAOLA_CONFIG_DIR"),
                    std::env::var_os("XDG_CONFIG_HOME"),
                    std::env::var_os("HOME"),
                )?,
                &midgard_theme::paths::config_dir()?,
            )
        };
        let (config, warnings) = Self::load_from(&Config::new(), leftover);
        for warning in warnings {
            tracing::warn!("{warning}");
        }
        config
    }

    /// The testable core of [`Self::load`]: which file to read is an argument,
    /// and the warnings are returned as values, because a test cannot easily
    /// look at log lines. `leftover` runs only when there is no `[session]`.
    fn load_from(file: &Config, leftover: impl FnOnce() -> Option<String>) -> (Self, Vec<String>) {
        // Teaching note: asking for an `Option` keeps "there is no [session]"
        // (`None`) apart from "[session] is there but empty" (`Some`).
        let loaded = file.load::<Option<SessionTable>>(TABLE);
        if let Some(error) = loaded.error {
            // The error names the file and, for a mistake in it, the line.
            let warning = format!("{error} — using the default session settings");
            return (Self::default(), vec![warning]);
        }
        match loaded.settings {
            Some(table) => {
                let (config, mut warnings) = table.resolve();
                if !warnings.is_empty() {
                    let path = path_of(file);
                    for warning in &mut warnings {
                        *warning = format!("{path}: {warning}");
                    }
                }
                (config, warnings)
            }
            None => (Self::default(), leftover().into_iter().collect()),
        }
    }
}

/// The full path of the file that `[session]` was read from.
///
/// Teaching note: `midgard-config` names the file only in its errors, and keeps
/// the rules for where it is to itself. So this loads the table once more as a
/// type that no value fits, and takes the path from the error. It runs only
/// when there is something to warn about. The plain name is for the case that
/// the file is gone by then.
fn path_of(file: &Config) -> String {
    match file.load::<NoFit>(TABLE).error {
        Some(ConfigError::Value { path, .. }) => path.display().to_string(),
        _ => "config.toml".to_string(),
    }
}

/// A settings type that refuses every table: see [`path_of`].
#[derive(Default)]
struct NoFit;

impl<'de> Deserialize<'de> for NoFit {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom("never fits"))
    }
}

/// One value from the file: the value, or why it does not fit.
///
/// Its `Deserialize` never fails. That is what keeps a bad value from taking
/// its neighbours down with it: serde sees a success and goes on to the next
/// key.
struct Field<T>(Result<T, String>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Field(
            T::deserialize(deserializer).map_err(|error| error.to_string().trim().to_string()),
        ))
    }
}

/// `[session.idle]` as it is in the file. Every key it knows is a number of
/// seconds, so a map does; `u64` refuses a negative number, a float and a
/// string. A bad value under a key nobody asks for is never looked at.
type IdleTable = BTreeMap<String, Field<u64>>;

/// `[session]` as it is in the file. `None` means the key is absent.
#[derive(Default)]
struct SessionTable {
    locker: Option<Field<String>>,
    lock_before_sleep: Option<Field<bool>>,
    idle: Option<Field<IdleTable>>,
}

impl<'de> Deserialize<'de> for SessionTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(SessionTableVisitor)
    }
}

/// Teaching note: serde hands a visitor whatever is in the file by calling the
/// `visit_*` method for its shape. This one has only `visit_map`, so anything
/// but a table is an error. A derived type would also accept an array and fill
/// the fields by position, which could turn locking off by accident.
struct SessionTableVisitor;

impl<'de> Visitor<'de> for SessionTableVisitor {
    type Value = SessionTable;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a table")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<SessionTable, A::Error> {
        let mut table = SessionTable::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "locker" => table.locker = Some(map.next_value()?),
                "lock-before-sleep" => table.lock_before_sleep = Some(map.next_value()?),
                "idle" => table.idle = Some(map.next_value()?),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(table)
    }
}

impl SessionTable {
    /// Turns the raw values into settings, plus one warning for each value
    /// that fell back to its default.
    fn resolve(self) -> (SessionConfig, Vec<String>) {
        let mut warnings = Vec::new();

        // An empty command is as unusable as none at all, and spawning it
        // literally would fail at every lock trigger instead of once here.
        let locker = match self.locker {
            None => None,
            Some(Field(Ok(command))) if !command.trim().is_empty() => {
                Some(command.trim().to_string())
            }
            Some(Field(bad)) => {
                let reason = bad.err().unwrap_or_else(|| "the command is empty".into());
                warnings.push(format!(
                    "[{TABLE}] locker: {reason} — using the default \
                     \"{DEFAULT_LOCKER}\""
                ));
                None
            }
        };

        // The severity-critical fallback: absent and malformed both give a
        // literal `true`, never a default read from somewhere that could
        // change.
        let lock_before_sleep = match self.lock_before_sleep {
            None => true,
            Some(Field(Ok(on))) => on,
            Some(Field(Err(reason))) => {
                warnings.push(format!(
                    "[{TABLE}] lock-before-sleep: {reason} — using the default true"
                ));
                true
            }
        };

        let mut idle = match self.idle {
            None => IdleTable::new(),
            Some(Field(Ok(idle))) => idle,
            Some(Field(Err(reason))) => {
                warnings.push(format!(
                    "[{TABLE}] idle: {reason} — both idle actions stay off"
                ));
                IdleTable::new()
            }
        };

        let config = SessionConfig {
            idle: IdleConfig {
                lock_after: take_secs(&mut idle, "lock-after-secs", &mut warnings),
                power_off_after: take_secs(&mut idle, "power-off-after-secs", &mut warnings),
            },
            locker: locker.unwrap_or_else(|| DEFAULT_LOCKER.to_string()),
            lock_before_sleep,
        };
        (config, warnings)
    }
}

/// One idle timeout as a [`Duration`], or `None` (that action stays off) when
/// the key is absent or its value is not a whole number above zero. Zero is
/// refused because a zero-second idle timeout would fire continuously.
fn take_secs(idle: &mut IdleTable, name: &str, warnings: &mut Vec<String>) -> Option<Duration> {
    let reason = match idle.remove(name)?.0 {
        Ok(0) => "it is zero".to_string(),
        Ok(secs) => return Some(Duration::from_secs(secs)),
        Err(reason) => reason,
    };
    warnings.push(format!(
        "[{TABLE}.idle] {name} is not a whole number of seconds above zero \
         ({reason}) — this idle action stays off"
    ));
    None
}

/// The hint for someone whose settings are still in a file from before the
/// shared `config.toml`, or `None` when there is no such file. The old file is
/// never read, converted or deleted.
fn leftover_file_warning(old_dir: &Path, new_dir: &Path) -> Option<String> {
    let old = OLD_FILE_NAMES
        .iter()
        .map(|name| old_dir.join(name))
        .find(|path| path.is_file())?;
    Some(format!(
        "{} is no longer read — move its settings to the [{TABLE}] table of {}, then delete it; \
         using the default session settings for now",
        old.display(),
        new_dir.join("config.toml").display()
    ))
}

/// Where the versions before the shared file looked for their settings:
/// `$SAOLA_CONFIG_DIR`, `$XDG_CONFIG_HOME/saola`, then `~/.config/saola`, with
/// an empty variable counted as unset. Only [`leftover_file_warning`] uses it;
/// no settings are read from there.
///
/// The variables are arguments so that a test can give its own.
fn old_config_dir(
    saola: Option<OsString>,
    xdg: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    let set = |var: Option<OsString>| var.filter(|value| !value.is_empty()).map(PathBuf::from);
    set(saola)
        .or_else(|| set(xdg).map(|dir| dir.join("saola")))
        .or_else(|| set(home).map(|dir| dir.join(".config/saola")))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A folder of its own for one test, removed when the test ends. The
    /// tests hand it to the code under test, so none of them reads the user's
    /// files or changes an environment variable. Which folder the environment
    /// picks is tested in `tests/check_config.rs`.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "vordr-config-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::remove_dir_all(&path).ok();
            std::fs::create_dir_all(&path).expect("temp dir is writable");
            Folder(path)
        }

        fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
            std::fs::write(self.0.join(name), contents).expect("temp dir is writable");
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// The settings and warnings from a `config.toml` that holds `contents`.
    fn load(contents: impl AsRef<[u8]>) -> (SessionConfig, Vec<String>) {
        let folder = Folder::new();
        folder.write("config.toml", contents);
        SessionConfig::load_from(&Config::in_dir(&folder.0), || None)
    }

    /// Settings that differ from the default in every field, so that a value
    /// lost on the way shows.
    fn custom() -> SessionConfig {
        SessionConfig {
            idle: IdleConfig {
                lock_after: Some(Duration::from_secs(300)),
                power_off_after: Some(Duration::from_secs(600)),
            },
            locker: "swaylock".to_string(),
            lock_before_sleep: false,
        }
    }

    /// A file with the [`custom`] settings, except that the line of `key` is
    /// `key = value`.
    fn custom_file_with(key: &str, value: &str) -> String {
        let line = |name: &str, good: &str| {
            let value = if name == key { value } else { good };
            format!("{name} = {value}\n")
        };
        [
            "[session]\n".to_string(),
            line("locker", "\"swaylock\""),
            line("lock-before-sleep", "false"),
            "[session.idle]\n".to_string(),
            line("lock-after-secs", "300"),
            line("power-off-after-secs", "600"),
        ]
        .concat()
    }

    /// Checks that `key = value` gives one warning with the key in it, and
    /// `expected` for the settings.
    fn assert_falls_back_alone(key: &str, value: &str, expected: &SessionConfig) {
        let (config, warnings) = load(custom_file_with(key, value));
        assert_eq!(&config, expected, "{key} = {value}");
        assert_eq!(warnings.len(), 1, "{key} = {value}: {warnings:?}");
        assert!(warnings[0].contains(key), "{warnings:?}");
        assert!(warnings[0].contains("[session"), "{warnings:?}");
    }

    /// The lock screen is started by its alias, so that a new name for that
    /// app cannot break locking.
    #[test]
    fn the_defaults_are_the_documented_ones() {
        assert_eq!(
            SessionConfig::default(),
            SessionConfig {
                idle: IdleConfig {
                    lock_after: None,
                    power_off_after: None,
                },
                locker: "midgard-lockscreen".to_string(),
                lock_before_sleep: true,
            }
        );
    }

    #[test]
    fn every_key_is_read_from_the_session_table() {
        let (config, warnings) = load(custom_file_with("", ""));
        assert_eq!(config, custom());
        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn an_empty_file_and_an_empty_table_give_the_defaults() {
        for contents in ["", "[session]\n", "[session.idle]\n", "[panel]\nx = 1\n"] {
            let (config, warnings) = load(contents);
            assert_eq!(config, SessionConfig::default(), "{contents:?}");
            assert_eq!(warnings, Vec::<String>::new(), "{contents:?}");
        }
    }

    /// The keys mean something only inside `[session]`. A file copied over
    /// from the old place without the new header must not turn locking off.
    #[test]
    fn keys_outside_the_session_table_are_not_read() {
        let (config, _) = load(
            "locker = \"swaylock\"\nlock-before-sleep = false\n\
             [idle]\nlock-after-secs = 300\n[panel]\nlock-before-sleep = false\n",
        );
        assert_eq!(config, SessionConfig::default());
    }

    #[test]
    fn a_partial_table_leaves_the_other_settings_at_their_defaults() {
        let (config, warnings) = load("[session.idle]\nlock-after-secs = 900\n");
        assert_eq!(
            config,
            SessionConfig {
                idle: IdleConfig {
                    lock_after: Some(Duration::from_secs(900)),
                    power_off_after: None,
                },
                ..SessionConfig::default()
            }
        );
        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn the_idle_actions_are_independent() {
        let (config, _) = load("[session.idle]\npower-off-after-secs = 1200\n");
        assert_eq!(config.idle.lock_after, None);
        assert_eq!(config.idle.power_off_after, Some(Duration::from_secs(1200)));
    }

    /// The severity-critical case: nothing but a bare `false` turns the
    /// before-sleep lock off, and the other settings still count.
    #[test]
    fn a_bad_lock_before_sleep_stays_on_and_falls_back_alone() {
        let expected = SessionConfig {
            lock_before_sleep: true,
            ..custom()
        };
        for bad in [
            "\"false\"",
            "\"no\"",
            "\"\"",
            "0",
            "0.0",
            "99999999999999999999",
            "[false]",
            "{ value = false }",
            "2026-12-26",
        ] {
            assert_falls_back_alone("lock-before-sleep", bad, &expected);
        }
    }

    /// Words that are not TOML values make the whole file invalid.
    #[test]
    fn a_misspelled_false_keeps_the_lock_on() {
        for bad in ["False", "FALSE", "no", "off", "", "false false"] {
            let (config, warnings) = load(custom_file_with("lock-before-sleep", bad));
            assert_eq!(config, SessionConfig::default(), "{bad:?}");
            assert_eq!(warnings.len(), 1, "{bad:?}: {warnings:?}");
        }
    }

    /// The key is known only directly under `[session]`.
    #[test]
    fn a_misplaced_or_misspelled_lock_before_sleep_keeps_the_lock_on() {
        for contents in [
            "[session.idle]\nlock-before-sleep = false\n",
            "[session]\nlock_before_sleep = false\n",
            "[session]\nLock-Before-Sleep = false\n",
        ] {
            let (config, _) = load(contents);
            assert!(config.lock_before_sleep, "{contents:?}");
        }
    }

    #[test]
    fn a_bad_locker_falls_back_alone() {
        let expected = SessionConfig {
            locker: DEFAULT_LOCKER.to_string(),
            ..custom()
        };
        for bad in ["\"\"", "\"   \"", "42", "[\"swaylock\"]", "2026-12-26"] {
            assert_falls_back_alone("locker", bad, &expected);
        }
    }

    /// The last value does not fit in 64 bits. TOML allows it, so it must not
    /// count against the rest of the table.
    #[test]
    fn a_bad_timeout_falls_back_alone() {
        for bad in ["\"soon\"", "5.5", "0", "-5", "true", "99999999999999999999"] {
            let mut expected = custom();
            expected.idle.lock_after = None;
            assert_falls_back_alone("lock-after-secs", bad, &expected);

            let mut expected = custom();
            expected.idle.power_off_after = None;
            assert_falls_back_alone("power-off-after-secs", bad, &expected);
        }
    }

    #[test]
    fn an_idle_that_is_not_a_table_falls_back_alone() {
        for bad in ["5", "[300, 600]", "\"off\""] {
            let (config, warnings) = load(format!(
                "[session]\nidle = {bad}\nlocker = \"swaylock\"\nlock-before-sleep = false\n"
            ));
            let expected = SessionConfig {
                idle: IdleConfig::default(),
                ..custom()
            };
            assert_eq!(config, expected, "{bad}");
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("idle"), "{warnings:?}");
        }
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let (config, warnings) = load(
            "[session]\nlocker = \"swaylock\"\nteleport = 99999999999999999999\n\
             [session.idle]\nlock-after-secs = 300\ndim-after-secs = \"x\"\n\
             [session.later]\nx = 1\n",
        );
        assert_eq!(config.locker, "swaylock");
        assert_eq!(config.idle.lock_after, Some(Duration::from_secs(300)));
        assert_eq!(warnings, Vec::<String>::new());
    }

    /// In particular an array, whose items must not be taken for settings by
    /// their position.
    #[test]
    fn a_session_that_is_not_a_table_gives_the_defaults_and_one_warning() {
        for contents in [
            "session = false\n",
            "session = [\"swaylock\", false]\n",
            "[[session]]\nlock-before-sleep = false\n",
        ] {
            let (config, warnings) = load(contents);
            assert_eq!(config, SessionConfig::default(), "{contents:?}");
            assert_eq!(warnings.len(), 1, "{contents:?}: {warnings:?}");
            assert!(warnings[0].contains("config.toml"), "{warnings:?}");
        }
    }

    /// Every kind of broken file, each with a well-formed `false` in it.
    #[test]
    fn a_broken_file_gives_the_defaults_and_one_warning() {
        let off = "[session]\nlock-before-sleep = false\n";
        for contents in [
            format!("{off}this is not = valid [[[ toml").into_bytes(),
            format!("{off}[panel").into_bytes(),
            format!("{off}lock-before-sleep = false\n").into_bytes(),
            [off.as_bytes(), b"# \xff\n"].concat(),
        ] {
            let (config, warnings) = load(&contents);
            assert_eq!(config, SessionConfig::default(), "{contents:?}");
            assert_eq!(warnings.len(), 1, "{contents:?}: {warnings:?}");
            assert!(warnings[0].contains("config.toml"), "{warnings:?}");
        }
    }

    /// A folder in the file's place opens but cannot be read.
    #[test]
    fn an_unreadable_file_gives_the_defaults_and_one_warning() {
        let folder = Folder::new();
        std::fs::create_dir(folder.0.join("config.toml")).expect("temp dir is writable");

        let (config, warnings) = SessionConfig::load_from(&Config::in_dir(&folder.0), || None);

        assert_eq!(config, SessionConfig::default());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("config.toml"), "{warnings:?}");
    }

    /// The hint is for someone who has not moved their settings yet. An empty
    /// `[session]` counts as moved, and a broken file has its own warning.
    #[test]
    fn the_leftover_hint_shows_only_without_a_session_table() {
        for (contents, shown) in [
            ("[panel]\nx = 1\n", true),
            ("[session]\n", false),
            ("[session]\nlocker = 5\n", false),
            ("[panel\n", false),
        ] {
            let folder = Folder::new();
            folder.write("config.toml", contents);
            let hint = "the hint".to_string();

            let (_, warnings) =
                SessionConfig::load_from(&Config::in_dir(&folder.0), || Some(hint.clone()));

            assert_eq!(warnings.contains(&hint), shown, "{contents:?}");
        }
    }

    #[test]
    fn a_leftover_file_of_either_format_is_named_with_the_new_file() {
        for name in OLD_FILE_NAMES {
            let folder = Folder::new();
            folder.write(name, "");
            let warning = leftover_file_warning(&folder.0, Path::new("/new")).unwrap_or_default();
            let old = folder.0.join(name).display().to_string();
            assert!(warning.contains(&old), "{warning:?}");
            assert!(warning.contains("/new/config.toml"), "{warning:?}");
            assert!(warning.contains("[session]"), "{warning:?}");
        }
    }

    #[test]
    fn no_leftover_file_gives_no_hint() {
        let folder = Folder::new();
        assert_eq!(leftover_file_warning(&folder.0, Path::new("/new")), None);
    }

    #[test]
    fn the_old_folder_follows_the_old_order() {
        let dir = |saola: Option<&str>, xdg: Option<&str>, home: Option<&str>| {
            old_config_dir(
                saola.map(Into::into),
                xdg.map(Into::into),
                home.map(Into::into),
            )
        };
        let home = Some("/home/ada");
        assert_eq!(dir(Some("/s"), Some("/x"), home), Some("/s".into()));
        assert_eq!(dir(None, Some("/x"), home), Some("/x/saola".into()));
        let from_home = Some(PathBuf::from("/home/ada/.config/saola"));
        assert_eq!(dir(None, None, home), from_home);
        assert_eq!(dir(Some(""), Some(""), home), from_home);
        assert_eq!(dir(None, None, None), None);
    }

    /// The page that `ivaldi`, the Midgard settings app, draws from. The
    /// package installs it; these tests keep it true to this module.
    const PAGE: &str = include_str!("../contrib/pages/session.toml");

    /// One `[[section.control]]` of [`PAGE`].
    type Control = toml::Table;

    fn page() -> toml::Table {
        PAGE.parse().expect("the page file is TOML")
    }

    fn controls() -> Vec<Control> {
        let page = page();
        let sections = page.get("section").and_then(toml::Value::as_array);
        sections
            .into_iter()
            .flatten()
            .filter_map(|section| section.get("control")?.as_array())
            .flatten()
            .filter_map(|control| control.as_table().cloned())
            .collect()
    }

    fn text<'a>(table: &'a toml::Table, name: &str) -> &'a str {
        table
            .get(name)
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
    }

    fn control(key: &str) -> Control {
        controls()
            .into_iter()
            .find(|control| text(control, "key") == key)
            .unwrap_or_else(|| panic!("the page has no control for {key}"))
    }

    /// The settings from a file that holds `values`, each under the key that the
    /// page gives its control, as `ivaldi` saves them.
    fn load_saved(values: &[(&str, toml::Value)]) -> (SessionConfig, Vec<String>) {
        let table = text(&page(), "table").to_string();
        let mut file = format!("[{table}]\n");
        // TOML reads a dotted key as a nested table.
        for (key, value) in values {
            file.push_str(&format!("{key} = {value}\n"));
        }
        load(file)
    }

    #[test]
    fn the_page_offers_each_setting_once() {
        let mut keys: Vec<String> = controls()
            .iter()
            .map(|control| text(control, "key").to_string())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "idle.lock-after-secs",
                "idle.power-off-after-secs",
                "lock-before-sleep",
                "locker",
            ]
        );
    }

    /// A value saved by each control must reach the setting. The destructuring
    /// stops compiling when a setting is added, so that the page gets it too.
    #[test]
    fn what_the_page_saves_is_what_the_daemon_reads() {
        let (config, warnings) = load_saved(&[
            ("locker", "swaylock".into()),
            ("lock-before-sleep", false.into()),
            ("idle.lock-after-secs", 300.into()),
            ("idle.power-off-after-secs", 600.into()),
        ]);
        assert_eq!(warnings, Vec::<String>::new());
        let SessionConfig {
            idle:
                IdleConfig {
                    lock_after,
                    power_off_after,
                },
            locker,
            lock_before_sleep,
        } = config;
        assert_eq!(lock_after, Some(Duration::from_secs(300)));
        assert_eq!(power_off_after, Some(Duration::from_secs(600)));
        assert_eq!(locker, "swaylock");
        assert!(!lock_before_sleep);
    }

    #[test]
    fn the_defaults_of_the_page_are_the_daemons_own() {
        let defaults = SessionConfig::default();
        assert_eq!(
            control("locker").get("default"),
            Some(&defaults.locker.into())
        );
        assert_eq!(
            control("lock-before-sleep").get("default"),
            Some(&defaults.lock_before_sleep.into())
        );
    }

    /// Unset is how an idle action is off, so the page must not give these a
    /// default, and the lowest number it takes is the lowest the daemon takes.
    #[test]
    fn an_idle_timeout_can_be_left_off() {
        for key in ["idle.lock-after-secs", "idle.power-off-after-secs"] {
            let control = control(key);
            assert_eq!(control.get("default"), None, "{key}");
            assert_eq!(text(&control, "unset-label"), "Never", "{key}");
            assert_eq!(control.get("min"), Some(&1.into()), "{key}");
            assert_eq!(control.get("max"), None, "{key}");

            assert_eq!(load_saved(&[(key, 1.into())]).1.len(), 0, "{key}");
            assert_eq!(load_saved(&[(key, 0.into())]).1.len(), 1, "{key}");
        }
    }

    /// The daemon reads the file once, at start.
    #[test]
    fn the_page_says_when_a_change_takes_effect() {
        let page = page();
        let help = text(&page, "help");
        assert!(help.contains("midgard-session.service"), "{help:?}");
    }
}
