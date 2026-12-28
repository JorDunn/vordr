//! Tells other toolkits (GTK, Qt, Electron) the Midgard mode and accent color.
//!
//! Those apps ask the desktop settings portal, `xdg-desktop-portal`, for
//! `org.freedesktop.appearance` `color-scheme` and `accent-color`. The portal
//! asks its backends. This module is one of them, and it answers for these two
//! values only.
//!
//! # Who decides the color scheme
//!
//! - `mode = "light"` or `"dark"` in `theme.toml`: that file does. This backend
//!   answers with it, and the portal takes the first answer.
//! - `mode = "auto"`: the GSettings key `color-scheme` does, through the GTK or
//!   GNOME backend. This backend then has no color scheme, because Midgard
//!   itself follows the portal in `auto`. An answer of ours would come back as
//!   the system's wish, and `auto` would never change again.
//!
//! This module never writes GSettings. `libmidgard` does, when the user picks a
//! mode, and always writes what `theme.toml` says. So there is nothing to fight
//! about: with a fixed mode, both say the same and ours is asked first.
//!
//! # One trap in the portal
//!
//! For a read the first backend counts, but a change signal of *any* backend
//! goes to all apps. So a program that changes the GSettings key while the mode
//! is fixed makes running apps switch, though a read still gives our value.
//! The module listens to the portal and repeats its own value then
//! ([`policy::Policy::correct`]).
//!
//! # Kept away from locking
//!
//! Colors are not worth a missed lock. [`start`] therefore gives this module a
//! thread and a runtime of its own, and `main.rs` neither waits for it nor
//! watches it. When it ends, for whatever reason, there is one warning in the
//! journal, and idle, sleep and locking carry on. This module, `wallpaper.rs`
//! and `niri_files.rs` are the exceptions to the rule that a module's end takes the process down
//! (`CLAUDE.md`).

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use midgard_theme::paths::Env;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use zbus::fdo::RequestNameFlags;
use zbus::zvariant::{OwnedValue, Value};

use crate::modules::sleep::BoxFuture;
use policy::{Heard, Policy, Served, Setting};

pub(super) mod folders;
pub(super) mod policy;
pub(super) mod theme;

/// The backend's bus name. `contrib/portal/midgard-appearance.portal` tells the
/// portal about it, so the two must agree.
const BACKEND_NAME: &str = "io.nodetwo.Midgard.Appearance1";

/// The portal and all its backends use this one path.
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_INTERFACE: &str = "org.freedesktop.portal.Settings";

const NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME: &str = "color-scheme";
const ACCENT_COLOR: &str = "accent-color";

/// How long to wait for the portal's answer. Long, because at login the first
/// question also starts the portal and its backends.
const PORTAL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the signals must be quiet before another backend's value is
/// corrected. `libmidgard` writes GSettings the moment it saves a new mode, so
/// that signal is ahead of our own look at the file. This is well above the time
/// that look takes.
const SETTLE: Duration = Duration::from_secs(1);

/// What the driver reacts to.
#[derive(Debug)]
pub(super) enum Event<L = policy::Rgb> {
    Theme(policy::Themed<L>),
    /// The portal sent a change signal to all apps.
    Heard(Setting),
    PortalStarted,
    BusLost,
}

/// The session bus, as the driver sees it. A trait so that the tests can put a
/// fake portal in its place, as in `sleep.rs`.
trait Desktop: Send + Sync {
    /// Answer reads with `served` from now on.
    fn serve(&self, served: Served);
    /// Take the backend's name on the bus.
    fn claim(&self) -> BoxFuture<'_, Result<(), String>>;
    /// Ask the portal, as any app does, for the color scheme.
    fn read_scheme(&self) -> BoxFuture<'_, Result<u32, String>>;
    /// Tell the portal, and through it all apps, about a new value.
    fn signal(&self, setting: Setting) -> BoxFuture<'_, ()>;
}

/// Start the module and return at once. It never fails: without this module,
/// everything else still works.
pub fn start() {
    let started = std::thread::Builder::new()
        .name("appearance".into())
        .spawn(|| contain(serve_until_over));
    if let Err(error) = started {
        warn!(%error, "vordr: no thread for the appearance backend — {}", CONSEQUENCE);
    }
}

const CONSEQUENCE: &str = "apps of other toolkits do not follow the Midgard mode and accent color; idle, sleep \
     and locking are not affected";

/// Run `work` and report how it ended. A panic stops here. It would end only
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
    warn!(%error, "vordr: the appearance backend has ended — {}", CONSEQUENCE);
}

fn serve_until_over() -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    let result = runtime.block_on(run());
    // Do not wait for a look at the files that hangs.
    runtime.shutdown_background();
    result
}

/// Everything in one task, so that a panic anywhere ends all of it.
async fn run() -> Result<(), String> {
    let served = Arc::new(RwLock::new(Served::default()));
    let connection = zbus::connection::Builder::session()
        .and_then(|builder| {
            builder.serve_at(
                PORTAL_PATH,
                Backend {
                    served: served.clone(),
                },
            )
        })
        .map_err(|e| format!("no session bus: {e}"))?
        .build()
        .await
        .map_err(|e| format!("no session bus: {e}"))?;
    // Before anything is said, so that nothing is missed.
    let Portal {
        proxy: portal,
        changes,
        dbus,
        owners,
    } = Portal::listen(&connection).await?;
    let missing = is_missing(&dbus).await;
    if missing {
        warn!(
            "vordr: no settings portal (install xdg-desktop-portal) — {}",
            CONSEQUENCE
        );
    }
    let bus = Bus {
        connection,
        portal,
        served,
    };

    let (tx, rx) = mpsc::channel(16);
    tokio::select! {
        result = drive(&bus, rx, missing) => result,
        () = async {
            tokio::join!(
                theme::follow(Env::from_process(), theme::ACCENT, tx.clone()),
                listen(changes, tx.clone()),
                watch_portal(owners, tx.clone()),
            );
            // `drive` ends first: on `BusLost`, which is on its way to it.
            std::future::pending::<()>().await;
        } => Ok(()),
    }
}

/// Carry out what [`Policy`] decides, until the bus is lost. `warned`: the
/// journal already says that there is no portal.
async fn drive(
    desktop: &dyn Desktop,
    mut events: mpsc::Receiver<Event>,
    warned: bool,
) -> Result<(), String> {
    let mut driver = Driver {
        desktop,
        policy: Policy::default(),
        unanswered: warned,
    };
    // Nothing is on offer before the theme is known, so that the portal never
    // asks us in vain.
    let first = loop {
        match events.recv().await {
            Some(Event::Theme(themed)) => break themed,
            Some(Event::BusLost) | None => return Err("the session bus is gone".into()),
            Some(Event::Heard(_) | Event::PortalStarted) => {}
        }
    };
    let step = driver.policy.theme(first);
    desktop.serve(driver.policy.served());
    desktop.claim().await?;
    info!("vordr: other toolkits can ask for the Midgard mode and accent color");
    driver.carry_out(step).await;

    // A portal that already ran needs a moment after the claim before it lets
    // our signals through, so everything is said once more.
    let mut say_all = true;
    let mut check_at = Some(Instant::now() + SETTLE);
    loop {
        let quiet = async {
            match check_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let event = tokio::select! {
            biased;
            event = events.recv() => event,
            () = quiet => {
                check_at = None;
                let corrections = driver.policy.correct();
                let signals = if std::mem::take(&mut say_all) {
                    driver.policy.all()
                } else {
                    corrections
                };
                driver.signal(signals).await;
                continue;
            }
        };
        match event {
            Some(Event::Theme(themed)) => {
                let step = driver.policy.theme(themed);
                desktop.serve(driver.policy.served());
                driver.carry_out(step).await;
            }
            Some(Event::Heard(setting)) => match driver.policy.heard(setting) {
                Heard::Nothing => {}
                Heard::ReadSystem => driver.read_system().await,
                Heard::CheckLater => check_at = Some(Instant::now() + SETTLE),
            },
            Some(Event::PortalStarted) => {
                if driver.policy.follows_system() {
                    driver.read_system().await;
                }
            }
            Some(Event::BusLost) | None => return Err("the session bus is gone".into()),
        }
    }
}

struct Driver<'a> {
    desktop: &'a dyn Desktop,
    policy: Policy,
    /// The last question to the portal had no answer. For one warning, not one
    /// for each try.
    unanswered: bool,
}

impl Driver<'_> {
    async fn carry_out(&mut self, step: policy::Step) {
        self.signal(step.signals).await;
        if step.read_system {
            self.read_system().await;
        }
    }

    async fn read_system(&mut self) {
        let signals = match self.desktop.read_scheme().await {
            Ok(scheme) => {
                self.unanswered = false;
                self.policy.system(scheme)
            }
            Err(error) => {
                if !std::mem::replace(&mut self.unanswered, true) {
                    warn!(
                        %error,
                        "vordr: the settings portal did not say which color scheme the system \
                         prefers — other toolkits get the accent color of the last known mode, \
                         or of the theme's default mode"
                    );
                }
                self.policy.system_unknown()
            }
        };
        self.desktop.serve(self.policy.served());
        self.signal(signals).await;
    }

    async fn signal(&self, signals: Vec<Setting>) {
        for setting in signals {
            debug!(?setting, "vordr: telling other toolkits");
            self.desktop.signal(setting).await;
        }
    }
}

// ============================================================================
// D-Bus plumbing: checked live on a private bus, not unit-tested, except for
// the answers of `Backend`.
// ============================================================================

struct Bus {
    connection: zbus::Connection,
    portal: zbus::Proxy<'static>,
    served: Arc<RwLock<Served>>,
}

impl Desktop for Bus {
    fn serve(&self, served: Served) {
        // Nothing can panic while it holds this lock, but a poisoned one would
        // still hold a good value.
        *self.served.write().unwrap_or_else(PoisonError::into_inner) = served;
    }

    fn claim(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.connection
                .request_name_with_flags(BACKEND_NAME, RequestNameFlags::DoNotQueue.into())
                .await
                .map(|_| ())
                .map_err(|e| format!("cannot take the name {BACKEND_NAME}: {e}"))
        })
    }

    fn read_scheme(&self) -> BoxFuture<'_, Result<u32, String>> {
        Box::pin(read_scheme(&self.portal))
    }

    fn signal(&self, setting: Setting) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let sent = async {
                let emitter =
                    zbus::object_server::SignalEmitter::new(&self.connection, PORTAL_PATH)?;
                let (key, value) = entry(setting);
                Backend::setting_changed(&emitter, NAMESPACE, key, value).await
            };
            if let Err(error) = sent.await {
                debug!(%error, "vordr: a change of the appearance was not sent");
            }
        })
    }
}

/// The settings portal as a client sees it: a way to ask, and what it tells.
/// Also for `modules/niri_files`, on a connection of its own.
pub(super) struct Portal {
    pub(super) proxy: zbus::Proxy<'static>,
    pub(super) changes: zbus::proxy::SignalStream<'static>,
    dbus: zbus::fdo::DBusProxy<'static>,
    pub(super) owners: zbus::fdo::NameOwnerChangedStream,
}

impl Portal {
    /// Does not start the portal.
    pub(super) async fn listen(connection: &zbus::Connection) -> Result<Portal, String> {
        let listen = |e: zbus::Error| format!("cannot listen to the settings portal: {e}");
        let watch = |e: zbus::Error| format!("cannot watch for the settings portal: {e}");
        let proxy = portal(connection).await.map_err(listen)?;
        let changes = proxy
            .receive_signal("SettingChanged")
            .await
            .map_err(listen)?;
        let dbus = zbus::fdo::DBusProxy::new(connection).await.map_err(watch)?;
        let owners = dbus
            .receive_name_owner_changed_with_args(&[(0, PORTAL_NAME)])
            .await
            .map_err(watch)?;
        Ok(Portal {
            proxy,
            changes,
            dbus,
            owners,
        })
    }
}

/// The system color scheme, asked for as any app does.
pub(super) async fn read_scheme(portal: &zbus::Proxy<'_>) -> Result<u32, String> {
    let call = portal.call::<_, _, OwnedValue>("ReadOne", &(NAMESPACE, COLOR_SCHEME));
    match tokio::time::timeout(PORTAL_TIMEOUT, call).await {
        Ok(Ok(value)) => match setting(COLOR_SCHEME, &value) {
            Some(Setting::ColorScheme(scheme)) => Ok(scheme),
            _ => Err("its answer is not a number".into()),
        },
        // The portal is there, and no backend has the setting.
        Ok(Err(zbus::Error::MethodError(name, _, _)))
            if name.as_str() == "org.freedesktop.portal.Error.NotFound" =>
        {
            Ok(0)
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_elapsed) => Err("no answer in time".into()),
    }
}

async fn portal(connection: &zbus::Connection) -> zbus::Result<zbus::Proxy<'static>> {
    zbus::proxy::Builder::new(connection)
        .destination(PORTAL_NAME)?
        .path(PORTAL_PATH)?
        .interface(PORTAL_INTERFACE)?
        // Its only property is `version`, and reading it would start the portal.
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

/// Whether no portal runs and the bus cannot start one. When the bus does not
/// say, there is one as far as we know.
async fn is_missing(dbus: &zbus::fdo::DBusProxy<'_>) -> bool {
    let has_portal =
        |names: Vec<zbus::names::OwnedBusName>| names.iter().any(|n| *n == PORTAL_NAME);
    let running = dbus.list_names().await.map(has_portal);
    let startable = dbus.list_activatable_names().await.map(has_portal);
    matches!((running, startable), (Ok(false), Ok(false)))
}

/// Pass on the portal's change signals about our two settings.
pub(super) async fn listen<L>(
    mut changes: zbus::proxy::SignalStream<'static>,
    out: mpsc::Sender<Event<L>>,
) {
    while let Some(message) = next(&mut changes).await {
        let body = message.body();
        let Ok((namespace, key, value)) = body.deserialize::<(String, String, Value<'_>)>() else {
            continue;
        };
        if namespace != NAMESPACE {
            continue;
        }
        if let Some(setting) = setting(&key, &value)
            && out.send(Event::Heard(setting)).await.is_err()
        {
            return;
        }
    }
    let _ = out.send(Event::BusLost).await;
}

/// Say when a portal starts, also when it starts again.
pub(super) async fn watch_portal<L>(
    mut owners: zbus::fdo::NameOwnerChangedStream,
    out: mpsc::Sender<Event<L>>,
) {
    while let Some(change) = next(&mut owners).await {
        let started = change.args().is_ok_and(|args| args.new_owner().is_some());
        if started && out.send(Event::PortalStarted).await.is_err() {
            return;
        }
    }
    let _ = out.send(Event::BusLost).await;
}

/// `futures::StreamExt::next`, written out: see `sleep.rs`.
async fn next<S>(stream: &mut S) -> Option<S::Item>
where
    S: zbus::export::futures_core::Stream + Unpin,
{
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

/// A setting as the portal writes it.
fn entry(setting: Setting) -> (&'static str, Value<'static>) {
    match setting {
        Setting::ColorScheme(scheme) => (COLOR_SCHEME, Value::from(scheme)),
        Setting::AccentColor([r, g, b]) => (ACCENT_COLOR, Value::from((r, g, b))),
    }
}

/// The opposite of [`entry`]. `None` for other keys and for wrong types.
fn setting(key: &str, value: &Value<'_>) -> Option<Setting> {
    let value = match value {
        Value::Value(inner) => inner,
        value => value,
    };
    match key {
        COLOR_SCHEME => u32::try_from(value).ok().map(Setting::ColorScheme),
        ACCENT_COLOR => {
            let (r, g, b) = value.try_clone().ok()?.try_into().ok()?;
            Some(Setting::AccentColor([r, g, b]))
        }
        _ => None,
    }
}

/// The interface that the portal calls. It answers from memory, at once: the
/// portal waits for each backend, and all apps wait for the portal.
struct Backend {
    served: Arc<RwLock<Served>>,
}

impl Backend {
    fn settings(&self) -> Vec<Setting> {
        let served = *self.served.read().unwrap_or_else(PoisonError::into_inner);
        let scheme = served.color_scheme.map(Setting::ColorScheme);
        let accent = served.accent.map(Setting::AccentColor);
        scheme.into_iter().chain(accent).collect()
    }
}

/// The error with which the portal's own backends say "ask the next one".
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
enum PortalError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotFound(String),
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl Backend {
    fn read(&self, namespace: &str, key: &str) -> Result<OwnedValue, PortalError> {
        let found = self
            .settings()
            .into_iter()
            .map(entry)
            .find(|(name, _)| namespace == NAMESPACE && *name == key);
        match found {
            Some((_, value)) => Ok(OwnedValue::try_from(value).map_err(zbus::Error::from)?),
            None => Err(PortalError::NotFound("Requested setting not found".into())),
        }
    }

    fn read_all(
        &self,
        namespaces: Vec<String>,
    ) -> Result<HashMap<&'static str, HashMap<&'static str, OwnedValue>>, PortalError> {
        let mut found = HashMap::new();
        if namespaces.is_empty() || namespaces.iter().any(|pattern| covers(pattern)) {
            let mut values = HashMap::new();
            for (key, value) in self.settings().into_iter().map(entry) {
                values.insert(key, OwnedValue::try_from(value).map_err(zbus::Error::from)?);
            }
            found.insert(NAMESPACE, values);
        }
        Ok(found)
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Value<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// Whether a pattern of `ReadAll` covers our namespace: the name itself, a
/// beginning with `*` after it, or nothing at all.
fn covers(pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(beginning) => NAMESPACE.starts_with(beginning),
        None => pattern.is_empty() || pattern == NAMESPACE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use midgard_theme::{Mode, Preference};
    use policy::{Rgb, Themed};
    use std::sync::Mutex;

    const LIGHT: Rgb = [0.0, 0.25, 1.0];
    const DARK: Rgb = [1.0, 0.5, 0.0];

    fn themed(mode: Preference<Mode>) -> Themed {
        Themed {
            mode,
            default_mode: Mode::Light,
            light: LIGHT,
            dark: DARK,
            fallback: false,
        }
    }

    const FIXED_DARK: Preference<Mode> = Preference::Fixed(Mode::Dark);
    const FIXED_LIGHT: Preference<Mode> = Preference::Fixed(Mode::Light);

    /// A portal with two backends: ours, which it asks first, and one that has
    /// the GSettings value. It passes on every signal, as the real one does.
    struct FakePortal {
        served: Mutex<Served>,
        gsettings: Mutex<Result<u32, String>>,
        events: mpsc::Sender<Event>,
        /// What apps were told, in order.
        told: Mutex<Vec<Setting>>,
        reads: Mutex<u32>,
        claim: Result<(), String>,
    }

    impl FakePortal {
        fn new(gsettings: Result<u32, String>) -> (Arc<FakePortal>, mpsc::Receiver<Event>) {
            let (events, rx) = mpsc::channel(64);
            let portal = FakePortal {
                served: Mutex::default(),
                gsettings: Mutex::new(gsettings),
                events,
                told: Mutex::default(),
                reads: Mutex::new(0),
                claim: Ok(()),
            };
            (Arc::new(portal), rx)
        }

        fn read(&self) -> Result<u32, String> {
            match self.served.lock().unwrap().color_scheme {
                Some(ours) => Ok(ours),
                None => self.gsettings.lock().unwrap().clone(),
            }
        }

        async fn theme(&self, mode: Preference<Mode>) {
            self.events.send(Event::Theme(themed(mode))).await.unwrap();
        }

        /// A program changes GSettings, and the other backend says so.
        async fn write_gsettings(&self, scheme: u32) {
            *self.gsettings.lock().unwrap() = Ok(scheme);
            self.tell(Setting::ColorScheme(scheme)).await;
        }

        async fn tell(&self, setting: Setting) {
            self.told.lock().unwrap().push(setting);
            self.events.send(Event::Heard(setting)).await.unwrap();
        }

        /// Wait until nothing more happens, and take what apps were told. The
        /// clock is a fake one, so this takes no time.
        async fn told(&self) -> Vec<Setting> {
            tokio::time::sleep(SETTLE * 5).await;
            std::mem::take(&mut *self.told.lock().unwrap())
        }

        fn served(&self) -> Served {
            *self.served.lock().unwrap()
        }
    }

    impl Desktop for FakePortal {
        fn serve(&self, served: Served) {
            *self.served.lock().unwrap() = served;
        }
        fn claim(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { self.claim.clone() })
        }
        fn read_scheme(&self) -> BoxFuture<'_, Result<u32, String>> {
            Box::pin(async {
                *self.reads.lock().unwrap() += 1;
                self.read()
            })
        }
        fn signal(&self, setting: Setting) -> BoxFuture<'_, ()> {
            Box::pin(self.tell(setting))
        }
    }

    /// Start the driver with a first theme and wait until it is quiet.
    async fn running(mode: Preference<Mode>, gsettings: Result<u32, String>) -> Arc<FakePortal> {
        let (portal, rx) = FakePortal::new(gsettings);
        let desktop = portal.clone();
        tokio::spawn(async move { drive(&*desktop, rx, false).await });
        portal.theme(mode).await;
        portal.told().await;
        portal
    }

    #[tokio::test(start_paused = true)]
    async fn a_mode_switch_reaches_apps_in_every_direction() {
        // The system prefers light all the time.
        let portal = running(FIXED_LIGHT, Ok(2)).await;
        for (mode, scheme, accent) in [
            (FIXED_DARK, 1, DARK),
            (Preference::Auto, 2, LIGHT),
            (FIXED_DARK, 1, DARK),
            (FIXED_LIGHT, 2, LIGHT),
        ] {
            portal.theme(mode).await;
            assert_eq!(
                portal.told().await,
                [Setting::ColorScheme(scheme), Setting::AccentColor(accent)],
                "{mode:?}"
            );
            assert_eq!(portal.read(), Ok(scheme));
            assert_eq!(portal.served().accent, Some(accent));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn auto_follows_the_system_and_never_answers_for_it() {
        let portal = running(Preference::Auto, Ok(2)).await;
        for (scheme, accent) in [(1, DARK), (2, LIGHT), (1, DARK), (0, LIGHT)] {
            portal.write_gsettings(scheme).await;
            assert_eq!(
                portal.told().await,
                // The first one is the other backend's own signal.
                [Setting::ColorScheme(scheme), Setting::AccentColor(accent)]
            );
            assert_eq!(portal.served().color_scheme, None);
            assert_eq!(portal.read(), Ok(scheme));
        }
    }

    /// The loop that must not happen: a fixed dark mode, then `auto`, and our
    /// dark value comes back as the system's.
    #[tokio::test(start_paused = true)]
    async fn quick_changes_through_a_fixed_mode_leave_auto_on_the_systems_value() {
        let portal = running(Preference::Auto, Ok(2)).await;
        portal.theme(FIXED_DARK).await;
        portal.theme(Preference::Auto).await;
        let told = portal.told().await;
        assert_eq!(
            told[told.len() - 2..],
            [Setting::ColorScheme(2), Setting::AccentColor(LIGHT)]
        );
        assert_eq!(portal.served().color_scheme, None);
        // And it has come to rest: nothing keeps going round.
        let reads = *portal.reads.lock().unwrap();
        assert!(portal.told().await.is_empty());
        assert_eq!(*portal.reads.lock().unwrap(), reads);
    }

    /// `libmidgard` saves the file and writes GSettings. We see the file later.
    #[tokio::test(start_paused = true)]
    async fn two_quick_switches_by_libmidgard_do_not_flash_an_old_mode() {
        let portal = running(FIXED_LIGHT, Ok(2)).await;
        portal.write_gsettings(1).await;
        portal.write_gsettings(2).await;
        portal.write_gsettings(1).await;
        tokio::time::sleep(SETTLE / 5).await;
        portal.theme(FIXED_DARK).await;
        assert_eq!(
            portal.told().await,
            [
                Setting::ColorScheme(1),
                Setting::ColorScheme(2),
                Setting::ColorScheme(1),
                Setting::ColorScheme(1),
                Setting::AccentColor(DARK)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreign_change_with_a_fixed_mode_is_put_right_once() {
        let portal = running(FIXED_DARK, Ok(1)).await;
        portal.write_gsettings(2).await;
        assert_eq!(portal.read(), Ok(1));
        assert_eq!(
            portal.told().await,
            [Setting::ColorScheme(2), Setting::ColorScheme(1)]
        );
        assert!(portal.told().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_portal_is_asked_again_when_it_starts() {
        let portal = running(Preference::Auto, Err("no portal".into())).await;
        // The theme's default mode, until there is an answer.
        assert_eq!(portal.served().accent, Some(LIGHT));
        *portal.gsettings.lock().unwrap() = Ok(1);
        portal.events.send(Event::PortalStarted).await.unwrap();
        assert_eq!(portal.told().await, [Setting::AccentColor(DARK)]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_start_is_said_twice_for_a_portal_that_was_not_ready() {
        let (portal, rx) = FakePortal::new(Ok(2));
        let desktop = portal.clone();
        tokio::spawn(async move { drive(&*desktop, rx, false).await });
        portal.theme(FIXED_DARK).await;
        let once = [Setting::ColorScheme(1), Setting::AccentColor(DARK)];
        assert_eq!(portal.told().await, [once, once].concat());
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_name_or_a_lost_bus_ends_the_driver_with_a_reason() {
        let (mut portal, rx) = FakePortal::new(Ok(2));
        Arc::get_mut(&mut portal).unwrap().claim = Err("taken".into());
        portal.theme(FIXED_DARK).await;
        assert_eq!(drive(&*portal, rx, false).await, Err("taken".into()));

        let (portal, rx) = FakePortal::new(Ok(2));
        portal.theme(FIXED_DARK).await;
        portal.events.send(Event::BusLost).await.unwrap();
        assert!(
            drive(&*portal, rx, false)
                .await
                .unwrap_err()
                .contains("bus")
        );
    }

    #[test]
    fn a_panic_in_the_module_goes_no_further() {
        let thread = std::thread::spawn(|| {
            contain(|| panic!("a bad theme"));
            "still here"
        });
        assert_eq!(thread.join().unwrap(), "still here");
    }

    fn backend(color_scheme: Option<u32>) -> Backend {
        Backend {
            served: Arc::new(RwLock::new(Served {
                color_scheme,
                accent: Some(DARK),
            })),
        }
    }

    #[test]
    fn a_read_gives_the_types_that_the_portal_documents() {
        let backend = backend(Some(1));
        let scheme = backend.read(NAMESPACE, "color-scheme").unwrap();
        assert_eq!(scheme.value_signature().to_string(), "u");
        assert_eq!(
            setting(COLOR_SCHEME, &scheme),
            Some(Setting::ColorScheme(1))
        );
        let accent = backend.read(NAMESPACE, "accent-color").unwrap();
        assert_eq!(accent.value_signature().to_string(), "(ddd)");
        assert_eq!(
            setting(ACCENT_COLOR, &accent),
            Some(Setting::AccentColor(DARK))
        );
    }

    #[test]
    fn what_is_not_ours_is_not_found() {
        let backend = backend(None);
        for (namespace, key) in [
            (NAMESPACE, "color-scheme"),
            (NAMESPACE, "contrast"),
            ("org.gnome.desktop.interface", "accent-color"),
        ] {
            let error = backend.read(namespace, key).unwrap_err();
            assert_eq!(
                zbus::DBusError::name(&error).as_str(),
                "org.freedesktop.portal.Error.NotFound"
            );
        }
        let all = backend.read_all(vec![]).unwrap();
        assert_eq!(all[NAMESPACE].keys().collect::<Vec<_>>(), [&"accent-color"]);
    }

    #[test]
    fn read_all_filters_by_namespace() {
        for (patterns, found) in [
            (vec![], true),
            (vec![""], true),
            (vec!["org.freedesktop.appearance"], true),
            (vec!["org.gnome.*", "org.freedesktop.*"], true),
            (vec!["org.gnome.*"], false),
            (vec!["org.freedesktop"], false),
        ] {
            let namespaces = patterns.iter().map(ToString::to_string).collect();
            let all = backend(Some(1)).read_all(namespaces).unwrap();
            assert_eq!(all.contains_key(NAMESPACE), found, "{patterns:?}");
        }
    }
}
