//! Follows the shared `[wallpaper]` table for the two modules that act on it:
//! `wallpaper.rs` draws the desktop, `login_wallpaper.rs` copies an image for the
//! login screen.
//!
//! It has a thread of its own, so that neither of the two can take the other
//! down: if one panics, the other still hears of changes. As with them, its end
//! never reaches idle, sleep or locking.

use midgard_config::{Config, ConfigError, Event, Wallpaper};
use tokio::sync::watch;
use tracing::{info, warn};

use super::read::Read;

/// The shared table in `config.toml`.
const TABLE: &str = "wallpaper";

/// The settings now in force, to `subscribe()` to.
///
/// Whoever acts on them keeps a clone. The channel then stays open after this
/// module has ended, and the last settings stay in force.
pub type Settings = watch::Sender<Read<Wallpaper>>;

/// Starts the module on its own thread. Never fails: without the thread there
/// is a warning, and the settings stay `Unread`.
pub fn start() -> Settings {
    let settings = Settings::new(Read::Unread);
    let out = settings.clone();
    let started = std::thread::Builder::new()
        .name("wallpaper-table".into())
        .spawn(move || {
            contain(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .map_err(|error| format!("no runtime: {error}"))?;
                runtime.block_on(follow(&Config::new(), &out));
                Ok(())
            });
        });
    if let Err(error) = started {
        warn!(%error, "vordr: no thread for the wallpaper settings — {CONSEQUENCE}");
    }
    settings
}

const CONSEQUENCE: &str = "changes to the wallpaper settings are not followed until the daemon \
     is restarted; idle, sleep and locking are not affected";

/// Runs `work` and reports how it ended. As in `wallpaper.rs`, a panic stops
/// here, which needs Cargo's default `panic = "unwind"`.
fn contain(work: impl FnOnce() -> Result<(), String>) {
    // What a panic can leave half done is the channel, and that replaces its
    // value in one step.
    let error = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_panic) => "it panicked".to_string(),
    };
    warn!(%error, "vordr: the wallpaper settings are no longer read — {CONSEQUENCE}");
}

/// Reads the table and passes it on, and then each change. A mistake in the file
/// gives a warning and changes nothing.
async fn follow(config: &Config, settings: &Settings) {
    let mut loaded = config.load::<Read<Wallpaper>>(TABLE);
    if let Some(error) = &loaded.error {
        // What comes with an error is the default, which must not pass for the
        // user's choice: it would take the image off the login screen.
        loaded.settings = Read::Unread;
        match error {
            // The file as a whole cannot be read. The session settings come from
            // the same file, and `config.rs` has already given the warning.
            ConfigError::Syntax { .. } | ConfigError::Read { .. } => {
                info!("vordr: no wallpaper until config.toml can be read");
            }
            error => warn!("{error} — no wallpaper until this is corrected"),
        }
    }
    let mut watcher = config.watch(TABLE, &loaded);
    settings.send_replace(loaded.settings);
    while let Some(event) = watcher.next().await {
        match event {
            Event::Changed(new) => {
                settings.send_replace(new);
            }
            Event::Error(error) => warn!("{error} — the wallpaper stays as it is"),
            // The enum may get more variants; none of them can matter yet.
            _ => {}
        }
    }
}
