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
//! `appearance`, `wallpaper` and `niri_files` are not among the three. The first
//! tells other toolkits the Midgard mode and accent color, the second runs
//! `swaybg`, and the third writes the niri config files that Midgard owns. Each
//! has a thread of its own, is handed nothing by the other modules, and may fail
//! without taking the daemon down.

pub mod appearance;
pub mod idle;
pub mod inhibit;
pub mod niri_files;
pub mod sleep;
pub mod wallpaper;

/// What this thread logs, for the tests of warnings.
#[cfg(test)]
pub(crate) mod logged {
    use std::io;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

    impl Log {
        /// Catches what this thread logs for as long as the guard lives.
        pub(crate) fn capture() -> (Log, tracing::subscriber::DefaultGuard) {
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

    impl io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
