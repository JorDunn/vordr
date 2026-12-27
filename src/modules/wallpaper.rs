//! The desktop wallpaper: runs `swaybg` for the `[wallpaper]` table of the
//! shared `config.toml`, and follows changes to that table.
//!
//! # Kept apart from locking (binding)
//!
//! A wallpaper is a convenience; the daemon's other modules keep the session
//! locked. So nothing in here may stop, delay or crash them:
//!
//! - [`start`] only starts a thread and returns. Everything else, reading the
//!   file and looking at the image included, happens on that thread, with a
//!   small tokio runtime of its own. A disk that hangs blocks only this module.
//! - It is not in `main.rs`'s `JoinSet`, whose rule is "a task that ends takes
//!   the daemon down". A thread that ends, or panics, ends alone: the user has
//!   no wallpaper and is still protected. A panic gives one warning
//!   ([`contain`], which also says what that needs).
//! - It gets nothing from the other modules and gives them nothing.
//!
//! # How `swaybg` ends when the daemon does (teaching note)
//!
//! The systemd unit has `KillMode=process`, so that a restart does not kill a
//! lock screen. It means that systemd leaves `swaybg` alone too, and the next
//! daemon would start a second one. No code of ours can clean up after a
//! `SIGKILL`, so the kernel does it: each `swaybg` asks for a `SIGTERM` when its
//! parent dies (`PR_SET_PDEATHSIG`, in [`Swaybg::start`]). That works the same
//! with and without systemd, and for a normal stop as well, which is why this
//! module needs no shutdown signal.
//!
//! For the kernel, "parent" is the *thread* that started the process, not the
//! whole program. That is one more reason for a thread of our own: it lives as
//! long as the wallpaper does, which tokio does not promise for its workers.
//!
//! # Changing the image without a flash
//!
//! `swaybg` cannot change its image, so a new one is started. It does not say
//! when its image is on the screen, and decoding a large one takes seconds. But
//! the newest `swaybg` is drawn on top, and until its image is ready the old one
//! shows. So the old one is stopped after a generous fixed time, [`OVERLAP`].
//!
//! Screens that are plugged in later need nothing from us: `swaybg` covers
//! them by itself.

use std::fs::File;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::task::Poll;
use std::time::Duration;

use midgard_config::{Config, ConfigError, Event, Wallpaper, Watcher};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// The shared table in `config.toml`.
const TABLE: &str = "wallpaper";

/// How long the old `swaybg` stays under a new one. It costs only memory, so it
/// is much longer than an image normally takes: an 8K PNG took 3 seconds.
const OVERLAP: Duration = Duration::from_secs(10);

/// How many old ones may wait for that, when the image changes often.
const MAX_OLDER: usize = 3;

/// How often a `swaybg` that ends by itself is started again. The waits
/// between are 1, 2, 4, 8 and 16 seconds, which also covers a compositor that
/// is not ready yet, or that restarts.
const MAX_RESTARTS: u32 = 5;

/// After running this long, a `swaybg` has all its restarts again.
const STABLE: Duration = Duration::from_secs(60);

/// Starts the module on its own thread. Never fails: without the thread there
/// is a warning and no wallpaper.
pub fn start() {
    // The handle is dropped: nothing waits for this thread, and it ends with
    // the program.
    let started = std::thread::Builder::new()
        .name("wallpaper".into())
        .spawn(|| {
            contain(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(run(&Config::new())),
                    Err(error) => warn!(%error, "vordr: no wallpaper: could not start its runtime"),
                }
            });
        });
    if let Err(error) = started {
        warn!(%error, "vordr: no wallpaper: could not start its thread");
    }
}

/// Runs `work`. A panic stops here: it would end only this thread anyway, but
/// without a line in the journal that says what is missing now.
///
/// This needs Cargo's default `panic = "unwind"`. With `"abort"` there is
/// nothing to catch, and a panic here would end the daemon, locking included.
fn contain(work: impl FnOnce() + std::panic::UnwindSafe) {
    if std::panic::catch_unwind(work).is_err() {
        warn!(
            "vordr: the wallpaper part has panicked — there is no wallpaper until the daemon is \
             restarted; idle, sleep and locking are not affected"
        );
    }
}

/// Reads the table, then follows it and shows what it says.
async fn run(config: &Config) {
    let loaded = config.load::<Wallpaper>(TABLE);
    match &loaded.error {
        None => {}
        // The file as a whole cannot be read. The session settings come from
        // the same file, and `config.rs` has already given the warning.
        Some(ConfigError::Syntax { .. } | ConfigError::Read { .. }) => {
            info!("vordr: no wallpaper until config.toml can be read");
        }
        Some(error) => warn!("{error} — no wallpaper until this is corrected"),
    }
    // A `watch` channel holds the settings now in force. Whatever else needs
    // to act on this table can `subscribe()` to it.
    let settings = watch::Sender::new(loaded.settings.clone());
    let watcher = config.watch(TABLE, &loaded);
    // Teaching note: `join!` runs both on this one thread, which matters for
    // `swaybg` (module doc comment). When following ends, showing goes on.
    tokio::join!(
        follow(watcher, &settings),
        show(settings.subscribe(), Swaybg)
    );
}

/// Passes each change of the table on to `settings`. A mistake in the file
/// gives a warning and changes nothing.
async fn follow(mut watcher: Watcher<Wallpaper>, settings: &watch::Sender<Wallpaper>) {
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
    debug!("vordr: changes to the wallpaper setting are no longer followed");
}

/// Shows the image in `wanted` until the sender is gone.
async fn show<L: Launcher>(mut wanted: watch::Receiver<Wallpaper>, launcher: L) {
    let mut painter = Painter::new(launcher);
    loop {
        // A copy, so that the channel is not locked while we work.
        let path = wanted.borrow_and_update().path.clone();
        painter.want(path).await;
        // Look after what is running until the settings change.
        loop {
            tokio::select! {
                changed = wanted.changed() => match changed {
                    Ok(()) => break,
                    Err(_gone) => return,
                },
                how = exited(&mut painter.current) => painter.crashed(&how),
                // Waiting for an old one that ends by itself keeps it from
                // staying as a zombie.
                gone = any_exited(&mut painter.older) => {
                    painter.older.remove(gone);
                }
                () = at(painter.restart_at) => painter.restart().await,
                () = at(painter.retire_at) => painter.retire().await,
            }
        }
    }
}

/// Decides when a `swaybg` is started and stopped.
struct Painter<L: Launcher> {
    launcher: L,
    /// The path in the settings, whether or not it can be shown.
    wanted: Option<PathBuf>,
    /// The image of `current`, or of the one that is to be started again.
    image: Option<PathBuf>,
    /// The newest `swaybg`.
    current: Option<L::Process>,
    started: Instant,
    /// Crashes in a row.
    crashes: u32,
    restart_at: Option<Instant>,
    /// The ones that `current` replaces, oldest first.
    older: Vec<L::Process>,
    retire_at: Option<Instant>,
}

impl<L: Launcher> Painter<L> {
    fn new(launcher: L) -> Self {
        Painter {
            launcher,
            wanted: None,
            image: None,
            current: None,
            started: Instant::now(),
            crashes: 0,
            restart_at: None,
            older: Vec::new(),
            retire_at: None,
        }
    }

    /// The settings say `path` now.
    async fn want(&mut self, path: Option<PathBuf>) {
        if path == self.wanted {
            return;
        }
        self.wanted = path.clone();
        let Some(image) = path else {
            info!("vordr: no wallpaper is set, stopping swaybg");
            self.stop_all().await;
            return;
        };
        let alive = self.current.is_some() || self.restart_at.is_some();
        if alive && self.image.as_ref() == Some(&image) {
            return;
        }
        if self.launch(image).await {
            self.crashes = 0;
        }
    }

    /// Starts a `swaybg` for `image` on top of what is there. If that fails,
    /// the user gets the reason and everything stays as it is.
    async fn launch(&mut self, image: PathBuf) -> bool {
        let new = match self.launcher.start(&image) {
            Ok(new) => new,
            Err(reason) => {
                warn!("vordr: cannot show the wallpaper: {reason}");
                return false;
            }
        };
        info!(image = %image.display(), "vordr: wallpaper started");
        self.older.extend(self.current.replace(new));
        self.image = Some(image);
        self.started = Instant::now();
        self.restart_at = None;
        // Not the oldest: that one is the most sure to have its image on the
        // screen, and without it the bare background could show.
        if self.older.len() > MAX_OLDER {
            self.older.remove(1).stop().await;
        }
        self.retire_at = (!self.older.is_empty()).then(|| self.started + OVERLAP);
        true
    }

    /// `current` ended by itself. The older ones stay until a new one is up.
    fn crashed(&mut self, how: &str) {
        self.current = None;
        self.retire_at = None;
        if self.started.elapsed() >= STABLE {
            self.crashes = 0;
        }
        if self.crashes == MAX_RESTARTS {
            warn!(
                "vordr: swaybg keeps ending by itself (last: {how}), giving up until the \
                 wallpaper setting changes"
            );
            return;
        }
        let wait = Duration::from_secs(1 << self.crashes);
        self.crashes += 1;
        self.restart_at = Some(Instant::now() + wait);
        info!("vordr: swaybg ended by itself ({how}), starting it again in {wait:?}");
    }

    async fn restart(&mut self) {
        self.restart_at = None;
        if let Some(image) = self.image.clone() {
            self.launch(image).await;
        }
    }

    /// `current` has had its time to load; the older ones are out of sight.
    async fn retire(&mut self) {
        self.retire_at = None;
        for mut old in self.older.drain(..) {
            old.stop().await;
        }
    }

    async fn stop_all(&mut self) {
        self.restart_at = None;
        self.image = None;
        self.older.extend(self.current.take());
        self.retire().await;
    }
}

/// Waits for `process` to end by itself; forever if there is none.
async fn exited<P: Process>(process: &mut Option<P>) -> String {
    match process {
        Some(process) => process.exited().await,
        None => std::future::pending().await,
    }
}

/// Waits for one of `processes` to end by itself, and says which; forever if
/// there is none.
async fn any_exited<P: Process>(processes: &mut [P]) -> usize {
    // Teaching note: the futures are made once and live as long as this one, so
    // that the wake-up each has registered is not lost between two polls.
    let mut waits: Vec<_> = processes
        .iter_mut()
        .map(|process| Box::pin(process.exited()))
        .collect();
    std::future::poll_fn(|context| {
        for (index, wait) in waits.iter_mut().enumerate() {
            if wait.as_mut().poll(context).is_ready() {
                return Poll::Ready(index);
            }
        }
        Poll::Pending
    })
    .await
}

/// Waits until `time`; forever if there is none.
async fn at(time: Option<Instant>) {
    match time {
        Some(time) => tokio::time::sleep_until(time).await,
        None => std::future::pending().await,
    }
}

/// Starts a `swaybg`. A trait, so that tests can use a fake one.
trait Launcher {
    type Process: Process;

    /// Fails with a reason for the user, also when `image` is no use:
    /// `swaybg` itself would run on and paint the screen black.
    fn start(&self, image: &Path) -> Result<Self::Process, String>;
}

/// A running `swaybg` that we started.
trait Process {
    /// Waits until it ends by itself, and says how. Can be cancelled.
    async fn exited(&mut self) -> String;

    /// Stops it, and returns when it is gone.
    async fn stop(&mut self);
}

/// The real program, from `$PATH`.
struct Swaybg;

impl Launcher for Swaybg {
    type Process = Child;

    fn start(&self, image: &Path) -> Result<Child, String> {
        check_image(image)?;
        let mut command = std::process::Command::new("swaybg");
        command.arg("-i").arg(image).args(["-m", "fill"]);
        // Its messages go to the journal with ours, as the locker's do.
        command.stdin(Stdio::null());

        let daemon = rustix::process::getpid();
        let end_with_daemon = move || {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))?;
            // The daemon may have died before that call, and then no signal
            // will come.
            if rustix::process::getppid() != Some(daemon) {
                return Err(io::Error::from(rustix::io::Errno::SRCH));
            }
            Ok(())
        };
        // SAFETY: the closure runs in the new process, between `fork` and
        // `exec`. Other threads of the daemon do not exist there, so a lock one
        // of them held stays locked for ever. The closure must therefore not
        // allocate or lock. It makes two plain system calls, and both error
        // values hold only a number.
        unsafe { command.pre_exec(end_with_daemon) };

        // `kill_on_drop` covers a panic in this module.
        Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => "swaybg is not installed".to_string(),
                _ => format!("swaybg did not start: {error}"),
            })
    }
}

impl Process for Child {
    async fn exited(&mut self) -> String {
        match self.wait().await {
            Ok(status) => status.to_string(),
            Err(error) => error.to_string(),
        }
    }

    /// `SIGKILL`: it has nothing to save. Only a child that we have not waited
    /// for can get it, so the signal never reaches another program.
    async fn stop(&mut self) {
        if let Err(error) = self.kill().await {
            debug!(%error, "vordr: could not stop an old swaybg");
        }
    }
}

/// Why `image` cannot be shown, if so. What is in the file is up to `swaybg`.
fn check_image(image: &Path) -> Result<(), String> {
    // The type comes first: opening a pipe would wait for a writer.
    let found = std::fs::metadata(image).and_then(|found| match found.is_file() {
        true => File::open(image).map(drop),
        false => Err(io::Error::other("not a file")),
    });
    found.map_err(|error| format!("{}: {error}", image.display()))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use tokio::sync::Notify;
    use tokio::time::sleep;

    use super::*;
    use crate::modules::logged::Log;

    /// Every fake `swaybg` started, in order.
    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Vec<Rc<Started>>>>);

    struct Started {
        image: PathBuf,
        at: Instant,
        up: RefCell<bool>,
        crash: Notify,
        /// Somebody waited for its end, so it is not a zombie.
        reaped: RefCell<bool>,
    }

    struct FakeProcess(Rc<Started>);

    impl Launcher for Fake {
        type Process = FakeProcess;

        fn start(&self, image: &Path) -> Result<FakeProcess, String> {
            if image == Path::new("/missing") {
                return Err("fake: no such image".into());
            }
            let started = Rc::new(Started {
                image: image.into(),
                at: Instant::now(),
                up: RefCell::new(true),
                crash: Notify::new(),
                reaped: RefCell::new(false),
            });
            self.0.borrow_mut().push(Rc::clone(&started));
            Ok(FakeProcess(started))
        }
    }

    impl Process for FakeProcess {
        async fn exited(&mut self) -> String {
            self.0.crash.notified().await;
            *self.0.reaped.borrow_mut() = true;
            "fake: crashed".into()
        }

        async fn stop(&mut self) {
            *self.0.up.borrow_mut() = false;
        }
    }

    /// `show`, running against the fake while a test changes the settings.
    struct Rig {
        settings: watch::Sender<Wallpaper>,
        fake: Fake,
    }

    impl Rig {
        async fn set(&self, path: Option<&str>) {
            self.settings
                .send_modify(|settings| settings.path = path.map(PathBuf::from));
            settle().await;
        }

        /// The images of the ones that are up, oldest first.
        fn up(&self) -> Vec<String> {
            let started = self.fake.0.borrow();
            let up = started.iter().filter(|one| *one.up.borrow());
            up.map(|one| one.image.display().to_string()).collect()
        }

        fn starts(&self) -> usize {
            self.fake.0.borrow().len()
        }

        /// The newest one ends by itself.
        async fn crash(&self) {
            let newest = self.fake.0.borrow().last().cloned();
            let newest = newest.expect("one was started");
            *newest.up.borrow_mut() = false;
            newest.crash.notify_one();
            settle().await;
        }

        fn last_start(&self) -> Instant {
            self.fake.0.borrow().last().expect("one was started").at
        }
    }

    /// Lets `show` react. The clock is a fake one, so this costs no real time.
    async fn settle() {
        sleep(Duration::from_millis(1)).await;
    }

    /// Runs `script` beside `show`, which starts with `path` in the settings.
    async fn play(path: Option<&str>, script: impl AsyncFnOnce(&Rig)) {
        let mut settings = Wallpaper::default();
        settings.path = path.map(PathBuf::from);
        let rig = Rig {
            settings: watch::Sender::new(settings),
            fake: Fake::default(),
        };
        let script = async {
            settle().await;
            script(&rig).await;
        };
        tokio::select! {
            () = show(rig.settings.subscribe(), rig.fake.clone()) => panic!("it ended by itself"),
            () = script => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_image_in_the_settings_is_shown() {
        play(Some("/a"), async |rig| assert_eq!(rig.up(), ["/a"])).await;
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_path_nothing_is_started_until_there_is_one() {
        play(None, async |rig| {
            sleep(STABLE).await;
            assert_eq!(rig.starts(), 0);

            rig.set(Some("/a")).await;
            assert_eq!(rig.up(), ["/a"]);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_old_image_stays_up_until_the_new_one_had_time_to_load() {
        play(Some("/a"), async |rig| {
            rig.set(Some("/b")).await;
            assert_eq!(rig.up(), ["/a", "/b"]);

            sleep(OVERLAP - Duration::from_millis(100)).await;
            assert_eq!(rig.up(), ["/a", "/b"]);

            sleep(Duration::from_millis(200)).await;
            assert_eq!(rig.up(), ["/b"]);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn quick_changes_do_not_pile_up() {
        play(Some("/0"), async |rig| {
            for n in 1..=8 {
                rig.set(Some(&format!("/{n}"))).await;
            }
            // "/0" is the one whose image is on the screen for sure.
            assert_eq!(rig.up(), ["/0", "/6", "/7", "/8"]);

            sleep(OVERLAP).await;
            settle().await;
            assert_eq!(rig.up(), ["/8"]);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn another_setting_in_the_table_does_not_restart_it() {
        play(Some("/a"), async |rig| {
            rig.settings
                .send_modify(|settings| settings.use_on_login_screen = true);
            settle().await;
            assert_eq!(rig.starts(), 1);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_removed_path_stops_every_one_we_started() {
        play(Some("/a"), async |rig| {
            rig.set(Some("/b")).await;
            rig.set(None).await;
            assert_eq!(rig.up(), [""; 0]);

            rig.set(Some("/b")).await;
            assert_eq!(rig.up(), ["/b"]);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_image_that_cannot_be_shown_leaves_the_old_one_up() {
        play(Some("/a"), async |rig| {
            rig.set(Some("/missing")).await;
            sleep(OVERLAP * 2).await;
            assert_eq!(rig.up(), ["/a"]);

            // The old one is still looked after.
            rig.crash().await;
            sleep(Duration::from_secs(2)).await;
            assert_eq!(rig.up(), ["/a"]);

            // Going back to it changes nothing.
            rig.set(Some("/a")).await;
            assert_eq!(rig.starts(), 2);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_crashed_one_is_started_again_a_limited_number_of_times() {
        play(Some("/a"), async |rig| {
            for wait in [1, 2, 4, 8, 16] {
                let crashed = Instant::now();
                rig.crash().await;
                assert_eq!(rig.up(), [""; 0]);
                sleep(Duration::from_secs(wait)).await;
                settle().await;
                assert_eq!(rig.up(), ["/a"]);
                let waited = rig.last_start() - crashed;
                assert_eq!(waited.as_secs(), wait);
            }
            rig.crash().await;
            sleep(Duration::from_secs(3600)).await;
            assert_eq!(rig.up(), [""; 0]);

            // Another image gets its own chances.
            rig.set(Some("/b")).await;
            rig.crash().await;
            sleep(Duration::from_secs(2)).await;
            assert_eq!(rig.up(), ["/b"]);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_crash_after_a_long_run_counts_as_the_first() {
        play(Some("/a"), async |rig| {
            for _ in 0..3 * MAX_RESTARTS {
                sleep(STABLE).await;
                rig.crash().await;
                sleep(Duration::from_secs(1)).await;
                settle().await;
                assert_eq!(rig.up(), ["/a"]);
            }
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_old_image_stays_while_the_new_one_keeps_crashing() {
        play(Some("/a"), async |rig| {
            rig.set(Some("/b")).await;
            for wait in [1, 2, 4, 8, 16] {
                rig.crash().await;
                assert_eq!(rig.up(), ["/a"]);
                sleep(Duration::from_secs(wait)).await;
                settle().await;
                assert_eq!(rig.up(), ["/a", "/b"]);
            }
            rig.crash().await;
            sleep(STABLE).await;
            assert_eq!(rig.up(), ["/a"]);
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_one_that_ends_after_the_last_restart_is_waited_for() {
        play(Some("/a"), async |rig| {
            rig.set(Some("/b")).await;
            for wait in [1, 2, 4, 8, 16] {
                rig.crash().await;
                sleep(Duration::from_secs(wait)).await;
                settle().await;
            }
            rig.crash().await;
            assert_eq!(rig.up(), ["/a"]);

            let old = Rc::clone(&rig.fake.0.borrow()[0]);
            *old.up.borrow_mut() = false;
            old.crash.notify_one();
            settle().await;

            assert!(*old.reaped.borrow(), "it would stay a zombie");
            assert_eq!(rig.starts(), 7, "an old image is not started again");
        })
        .await;
    }

    #[test]
    fn a_panic_in_the_module_gives_one_warning_and_goes_no_further() {
        let (log, _guard) = Log::capture();

        contain(|| panic!("a bad wallpaper"));

        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("no wallpaper"), "{warnings:#?}");
        assert!(
            warnings[0].contains("locking are not affected"),
            "{warnings:#?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_that_is_waiting_ends_with_the_path() {
        play(Some("/a"), async |rig| {
            rig.crash().await;
            rig.set(None).await;
            sleep(STABLE).await;
            assert_eq!(rig.starts(), 1);
        })
        .await;
    }

    #[test]
    fn an_image_must_be_a_file_that_can_be_read() {
        assert_eq!(check_image(Path::new("/proc/self/status")), Ok(()));
        let missing = check_image(Path::new("/nonexistent/a.png"));
        assert!(missing.is_err_and(|why| why.contains("/nonexistent/a.png")));
        let folder = check_image(Path::new("/"));
        assert!(folder.is_err_and(|why| why.contains("not a file")));
    }
}
