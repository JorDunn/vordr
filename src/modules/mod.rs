//! The daemon's three concerns, each a pure state machine over injected
//! events (Architecture): `sleep` (Stage 4, the safety core — logind
//! before-sleep locking and the session `Lock` signal), `idle` (Stage 5,
//! `ext-idle-notify-v1` policy), and `inhibit` (Stage 6, the
//! `org.freedesktop.ScreenSaver` shim).
//!
//! `sleep` is the safety core. It also owns the crate's single locker-spawn
//! path ([`sleep::SessionLocker`]) — `idle`'s idle-lock timeout reuses that
//! handle rather than growing a second implementation (Architecture: "one
//! implementation, not two").
//!
//! `idle` (Stage 5) is `ext-idle-notify-v1` policy: a pure state machine
//! (`idle::IdlePolicy`) fed by a dedicated Wayland-dispatch thread, same
//! trait-and-fake shape as `sleep`.
//!
//! `inhibit` (Stage 6) is the `org.freedesktop.ScreenSaver` shim: a pure
//! cookie-bookkeeping machine (`inhibit::InhibitStore`) plus a conditional
//! D-Bus name claim, feeding `idle`'s inhibit-active `watch` channel and
//! never touching `sleep` at all (inhibits gate idle only, per Architecture).
//!
//! `appearance`, `wallpaper`, `login_wallpaper` and `niri_files` are not among
//! the three. The first tells other toolkits the Midgard mode and accent color,
//! the second runs `swaybg`, the third copies an image for the login screen, and
//! the last writes the niri config files that Midgard owns. Each has a thread of
//! its own and may fail without taking the daemon down. None is handed anything
//! by the other modules, except that `wallpaper_settings` follows one table of
//! settings for both wallpaper modules.

pub mod appearance;
mod child;
pub mod idle;
pub mod inhibit;
pub mod login_wallpaper;
pub mod niri_files;
mod read;
pub mod sleep;
pub mod wallpaper;
pub mod wallpaper_settings;

/// What this thread logs, for the tests of warnings.
#[cfg(test)]
pub(crate) mod logged {
    use std::io;
    use std::sync::{Arc, Mutex, OnceLock};

    use tracing::level_filters::LevelFilter;
    use tracing::subscriber::Interest;
    use tracing::{Dispatch, Event, Metadata, Subscriber, span};

    #[derive(Clone, Default)]
    pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

    impl Log {
        /// Catches what this thread logs for as long as the guard lives.
        pub(crate) fn capture() -> (Log, tracing::subscriber::DefaultGuard) {
            static ASK_EACH_TIME: OnceLock<Dispatch> = OnceLock::new();
            ASK_EACH_TIME.get_or_init(|| Dispatch::new(AskEachTime));

            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            (log, tracing::subscriber::set_default(subscriber))
        }

        pub(crate) fn warnings(&self) -> Vec<String> {
            let bytes = self.0.lock().unwrap().clone();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let warnings = text.lines().filter(|line| line.contains("WARN"));
            warnings.map(str::to_string).collect()
        }
    }

    /// Keeps `tracing` from deciding for all threads that nobody wants a log line.
    ///
    /// Teaching note: `tracing` remembers for each `warn!` in the code whether
    /// anybody wants it, once for the whole process. While there is only one
    /// subscriber, it asks the thread that gets to that `warn!` first. Tests run
    /// side by side, so that can be a thread that captures nothing: the answer is
    /// "never", and the test that does capture misses its warning.
    ///
    /// With this second subscriber, which is never dropped, `tracing` asks all
    /// subscribers instead of the thread, and this one always says "sometimes":
    /// ask the thread's own subscriber each time. It must be there before the
    /// first capture. Until then the highest level is "off", which it does not
    /// change, so nothing can have been remembered yet.
    struct AskEachTime;

    impl Subscriber for AskEachTime {
        fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
            Interest::sometimes()
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(LevelFilter::OFF)
        }

        // No thread uses this subscriber, so the rest is never called.
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, _: &Event<'_>) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }

    impl io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    /// Tests run side by side, and most of them capture nothing.
    #[test]
    fn a_warning_is_caught_although_another_thread_gave_it_first() {
        fn give() {
            tracing::warn!("given by two threads");
        }
        let (log, _guard) = Log::capture();
        std::thread::spawn(give).join().unwrap();
        give();
        assert_eq!(log.warnings().len(), 1);
    }
}
