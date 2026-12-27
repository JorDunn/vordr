//! Writes the two niri files that Midgard owns, from the shared `config.toml`
//! and the current theme, and follows changes to both.
//!
//! | File | What is in it | Where the user's `config.kdl` includes it |
//! |---|---|---|
//! | `midgard-outputs.kdl` | `[displays]` | at the top: niri takes the first `output` block for a monitor |
//! | `midgard.kdl` | `[input]`, `[layout]`, `[key-bindings]`, the theme's niri look | at the end: for all else the later setting wins |
//!
//! No other file in the niri folder is ever made or changed, except that a file
//! with one of these names that Midgard did not write is kept as a backup.
//! niri sees a new file by itself and loads it.
//!
//! - [`render`] makes the text. It also keeps a text from `config.toml` from
//!   becoming a niri setting of its own, such as a binding that runs a program.
//! - [`write`](mod@write) asks niri about it and puts it in place.
//! - This file decides when, and in which mode.
//!
//! # When something is wrong
//!
//! The last good files stay. That is also why nothing is written before all of
//! what goes into a file has been read once: a broken `config.toml` gives empty
//! settings, and writing those would undo the user's.
//!
//! # Kept apart from locking (binding)
//!
//! As `appearance.rs` and `wallpaper.rs`: [`start`] only starts a thread, which
//! has a runtime of its own. `main.rs` neither waits for it nor watches it, and
//! it shares nothing with the other modules at run time. It uses the *code* in
//! `appearance` that follows the theme and knows which mode is in force, but
//! with file watches and a bus connection of its own, so either module works
//! without the other.

use std::cell::RefCell;
use std::time::Duration;

use midgard_config::niri::{
    Displays, Input, KeyBindings, Layout, MAIN_FILE, OUTPUTS_FILE, Warning,
};
use midgard_config::{Config, ConfigError};
use midgard_theme::paths::Env;
use midgard_theme::{Mode, Preference};
use serde::de::{DeserializeOwned, Deserializer};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::appearance::policy::{Setting, Themed, mode_of};
use super::appearance::{self, Portal, theme};
use render::Document;
use write::{Niri, Target};

mod render;
mod write;

/// One save reaches this module in up to five parts, one for each table and one
/// for the theme. After the first, this long is waited for the others.
const SETTLE: Duration = Duration::from_millis(200);

/// How long to wait for the session bus, which answers at once when it is well.
const BUS_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts the module on its own thread. Never fails: without the thread there
/// is a warning, and the files stay as they are.
pub fn start() {
    let started = std::thread::Builder::new()
        .name("niri-files".into())
        .spawn(|| contain(write_until_over));
    if let Err(error) = started {
        warn!(%error, "vordr: no thread for the niri files — {CONSEQUENCE}");
    }
}

const CONSEQUENCE: &str = "niri does not follow the Midgard settings and theme until the daemon \
     is restarted; idle, sleep and locking are not affected";

/// Runs `work` and reports how it ended. A panic stops here. It would end only
/// this thread anyway, but without a line in the journal that says what is
/// missing now.
///
/// This needs Cargo's default `panic = "unwind"`. With `"abort"` there is
/// nothing to catch, and a panic here would end the daemon, locking included.
fn contain(work: impl FnOnce() -> Result<(), String> + std::panic::UnwindSafe) {
    let error = match std::panic::catch_unwind(work) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_panic) => "it panicked".to_string(),
    };
    warn!(%error, "vordr: the part that writes the niri files has ended — {CONSEQUENCE}");
}

fn write_until_over() -> Result<(), String> {
    let folder = write::folder(|name| std::env::var_os(name))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    let targets = Targets {
        outputs: Target::new(&folder, OUTPUTS_FILE),
        main: Target::new(&folder, MAIN_FILE),
    };
    runtime.block_on(run(targets));
    // Do not wait for a look at the theme files that hangs.
    runtime.shutdown_background();
    Ok(())
}

async fn run(targets: Targets) {
    let config = Config::new();
    let portal = match tokio::time::timeout(BUS_TIMEOUT, listen_to_portal()).await {
        Ok(Ok(portal)) => Some(portal),
        failed => {
            let reason = match failed {
                Ok(Err(reason)) => reason,
                _ => "no answer in time".into(),
            };
            // No warning: `appearance.rs` gives one for the same reason, and it
            // matters here only with `mode = "auto"`.
            info!(
                reason,
                "vordr: cannot ask for the system's color scheme — with mode = \"auto\", niri \
                 gets the theme's default mode"
            );
            None
        }
    };
    let system = System(portal.as_ref().map(|portal| portal.proxy.clone()));

    let (settings_out, settings) = mpsc::channel(16);
    let (look_out, looks) = mpsc::channel(16);
    let error = LastError::default();
    let follow_portal = {
        let out = look_out.clone();
        async move {
            if let Some(portal) = portal {
                tokio::join!(
                    appearance::listen(portal.changes, out.clone()),
                    appearance::watch_portal(portal.owners, out),
                );
            }
        }
    };
    // Teaching note: `join!` runs all of these on this one thread. When one
    // ends, the others go on.
    tokio::join!(
        follow::<Displays>(&config, settings_out.clone(), &error),
        follow::<Input>(&config, settings_out.clone(), &error),
        follow::<Layout>(&config, settings_out.clone(), &error),
        follow::<KeyBindings>(&config, settings_out, &error),
        theme::follow(Env::from_process(), LOOK, look_out),
        follow_portal,
        drive(settings, looks, &system, targets, &write::Program),
    );
}

async fn listen_to_portal() -> Result<Portal, String> {
    let connection = zbus::Connection::session()
        .await
        .map_err(|e| format!("no session bus: {e}"))?;
    Portal::listen(&connection).await
}

/// The niri look of the theme.
const LOOK: theme::Reader<String> = theme::Reader {
    draw: midgard_theme::export::niri::render,
    unfollowed: "niri keeps the current look until the next login",
    unloaded: "niri keeps the last good look",
};

/// The system's color scheme. A trait, so that tests can use a fake one.
trait ColorScheme {
    /// `None` when there is no answer.
    async fn read(&self) -> Option<u32>;
}

/// As the settings portal gives it, if there is a bus.
struct System(Option<zbus::Proxy<'static>>);

impl ColorScheme for System {
    async fn read(&self) -> Option<u32> {
        match appearance::read_scheme(self.0.as_ref()?).await {
            Ok(scheme) => Some(scheme),
            Err(error) => {
                debug!(%error, "vordr: no color scheme of the system for niri");
                None
            }
        }
    }
}

// ============================================================================
// The settings
// ============================================================================

/// The settings of one table, or the news that they could not be read yet.
///
/// `Config::load` gives the default settings for a broken file. Followed from
/// there, a file that is mended and then sets nothing would be no change, and
/// nobody would hear that it can be read now. `Unread` is equal to nothing that
/// can be in the file, so every first good read is a change.
#[derive(Debug, Clone, PartialEq)]
enum Read<T> {
    Unread,
    Good(T),
}

/// What a file without the table gives.
impl<T: Default> Default for Read<T> {
    fn default() -> Self {
        Read::Good(T::default())
    }
}

impl<'de, T: DeserializeOwned> serde::Deserialize<'de> for Read<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Read::Good)
    }
}

/// One of the four tables.
#[derive(Debug)]
enum Settings {
    Displays(Displays),
    Input(Input),
    Layout(Layout),
    KeyBindings(KeyBindings),
}

trait Table: DeserializeOwned + Default + PartialEq + Clone + Send + Into<Settings> {
    const NAME: &str;
    fn warnings(&self) -> &[Warning];
}

/// Teaching note: the four types have the same shape but no common trait, so a
/// macro writes the same few lines for each.
macro_rules! tables {
    ($($name:ident)+) => {$(
        impl From<$name> for Settings {
            fn from(settings: $name) -> Settings {
                Settings::$name(settings)
            }
        }

        impl Table for $name {
            const NAME: &str = $name::TABLE;
            fn warnings(&self) -> &[Warning] {
                &self.warnings
            }
        }
    )+};
}
tables!(Displays Input Layout KeyBindings);

/// The last error that was in the journal, and the tables that reported it. A
/// mistake in the file as a whole is reported by all four followers, and needs
/// one warning.
#[derive(Default)]
struct LastError(RefCell<(String, Vec<&'static str>)>);

impl LastError {
    /// Whether this needs a warning.
    ///
    /// The watcher of a table reports a mistake once and says nothing when it
    /// is corrected. So the same error from a table that has already reported
    /// it means that the mistake was corrected and then made again.
    fn is_new(&self, table: &'static str, error: &ConfigError) -> bool {
        let text = error.to_string();
        let mut last = self.0.borrow_mut();
        let (last_text, tables) = &mut *last;
        if *last_text == text && !tables.contains(&table) {
            tables.push(table);
            return false;
        }
        *last = (text, vec![table]);
        true
    }
}

/// Sends the settings of one table, and again after each change. Settings that
/// cannot be read are not sent.
async fn follow<T: Table + 'static>(
    config: &Config,
    out: mpsc::Sender<Settings>,
    last_error: &LastError,
) {
    let mut loaded = config.load::<Read<T>>(T::NAME);
    if let Some(error) = &loaded.error {
        loaded.settings = Read::Unread;
        match error {
            // The session settings come from the same file, and `config.rs` has
            // already given the warning.
            ConfigError::Syntax { .. } | ConfigError::Read { .. } => {
                if last_error.is_new(T::NAME, error) {
                    info!("vordr: the niri files stay as they are until config.toml can be read");
                }
            }
            error => warn!("{error} — the niri file stays as it is until this is corrected"),
        }
    }
    let mut watcher = config.watch(T::NAME, &loaded);
    let mut news = Some(loaded.settings);
    let mut known = Vec::new();
    loop {
        if let Some(Read::Good(settings)) = news.take() {
            for warning in settings.warnings() {
                if !known.contains(warning) {
                    warn!("vordr: {warning} — this setting is left out of the niri config");
                }
            }
            known = settings.warnings().to_vec();
            if out.send(settings.into()).await.is_err() {
                return;
            }
        }
        match watcher.next().await {
            Some(midgard_config::Event::Changed(settings)) => news = Some(settings),
            Some(midgard_config::Event::Error(error)) => {
                if last_error.is_new(T::NAME, &error) {
                    warn!("{error} — the niri files keep the last good settings");
                }
            }
            // The enum may get more variants; none of them can matter yet.
            Some(_) => {}
            None => return,
        }
    }
}

// ============================================================================
// What the files must say, and when
// ============================================================================

type Look = appearance::Event<String>;

enum News {
    Settings(Settings),
    Look(Look),
}

/// All that is known now. `None`: not read yet.
#[derive(Default)]
struct State {
    displays: Option<Displays>,
    input: Option<Input>,
    layout: Option<Layout>,
    bindings: Option<KeyBindings>,
    themed: Option<Themed<String>>,
    /// What the system prefers, asked while the mode is `auto`.
    system: Option<Mode>,
    /// That has to be asked again.
    ask_system: bool,
}

impl State {
    fn take(&mut self, news: News) {
        match news {
            News::Settings(Settings::Displays(new)) => self.displays = Some(new),
            News::Settings(Settings::Input(new)) => self.input = Some(new),
            News::Settings(Settings::Layout(new)) => self.layout = Some(new),
            News::Settings(Settings::KeyBindings(new)) => self.bindings = Some(new),
            News::Look(Look::Theme(new)) => {
                let was_auto = self.is_auto();
                self.themed = Some(new);
                if !self.is_auto() {
                    self.ask_system = false;
                } else if !was_auto {
                    self.system = None;
                    self.ask_system = true;
                }
            }
            // The value in the signal is not used, for the reason given in
            // `appearance/policy.rs`. That signal also comes when the answer
            // to our question was still the fixed mode of a moment ago, which
            // the appearance module had not taken back yet.
            News::Look(Look::Heard(Setting::ColorScheme(_)) | Look::PortalStarted) => {
                self.ask_system |= self.is_auto();
            }
            News::Look(Look::Heard(Setting::AccentColor(_)) | Look::BusLost) => {}
        }
    }

    fn is_auto(&self) -> bool {
        let mode = self.themed.as_ref().map(|themed| themed.mode);
        mode == Some(Preference::Auto)
    }

    /// Without an answer, what was known stays in force.
    fn answered(&mut self, scheme: Option<u32>) {
        self.ask_system = false;
        if let Some(scheme) = scheme {
            self.system = mode_of(scheme);
        }
    }

    fn outputs(&self) -> Option<Document> {
        self.displays.as_ref().map(Document::outputs)
    }

    fn main(&self) -> Option<Document> {
        // The look of the default theme is not the user's.
        let themed = self.themed.as_ref().filter(|themed| !themed.fallback)?;
        Some(Document::main(
            self.input.as_ref()?,
            self.layout.as_ref()?,
            self.bindings.as_ref()?,
            themed.look(themed.mode_in_force(self.system)),
        ))
    }
}

struct Targets {
    outputs: Target,
    main: Target,
}

/// Keeps the files up to date until nothing is followed any more.
async fn drive(
    mut settings: mpsc::Receiver<Settings>,
    mut looks: mpsc::Receiver<Look>,
    system: &impl ColorScheme,
    mut targets: Targets,
    niri: &impl Niri,
) {
    let mut state = State::default();
    while let Some(news) = next(&mut settings, &mut looks).await {
        state.take(news);
        // From the first piece of news, not the last, so that changes without
        // a pause cannot put this off for ever.
        let settled = tokio::time::Instant::now() + SETTLE;
        while let Ok(Some(news)) =
            tokio::time::timeout_at(settled, next(&mut settings, &mut looks)).await
        {
            state.take(news);
        }
        // The monitors first: they do not depend on the mode, and the answer
        // about that can take seconds at login, when the portal starts.
        if let Some(document) = state.outputs() {
            targets.outputs.update(document, niri).await;
        }
        if state.ask_system {
            state.answered(system.read().await);
        }
        if let Some(document) = state.main() {
            targets.main.update(document, niri).await;
        }
    }
}

/// `None` when both have ended. Can be cancelled without losing anything.
async fn next(
    settings: &mut mpsc::Receiver<Settings>,
    looks: &mut mpsc::Receiver<Look>,
) -> Option<News> {
    tokio::select! {
        Some(new) = settings.recv() => Some(News::Settings(new)),
        Some(new) = looks.recv() => Some(News::Look(new)),
        else => None,
    }
}

#[cfg(test)]
mod tests;
