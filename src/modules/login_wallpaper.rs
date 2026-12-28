//! Copies an image for the login screen, which cannot read a home folder.
//!
//! `Wallpaper::login_screen_image` says which image that is; this module has no
//! rule of its own for it. The copy goes to this user's folder in
//! `/var/lib/midgard-wallpapers`. `docs/ARCHITECTURE.md` in MidgardDesktop/modgud,
//! "Login wallpapers", is the contract for that folder.
//!
//! - [`convert`] makes the new image, in a process of its own.
//! - [`shelf`] is the folder: how the copy is put there and removed.
//! - [`disk`] asks about the image without waiting for a disk that hangs.
//! - This file decides when, and which copy may stay when something fails.
//!
//! # Which copy may stay
//!
//! The user has agreed to show the image that the settings name. When that image
//! cannot be copied, an older copy of the same path stays. A copy of any other
//! image is removed: when the new one fails, and after [`OLD_COPY_STAYS`] when it
//! is only not ready yet. Settings that cannot be read change nothing.
//!
//! # Kept apart from locking (binding)
//!
//! As `wallpaper.rs`: [`start`] only starts a thread, which has a runtime of its
//! own. `main.rs` neither waits for it nor watches it. An image is never decoded
//! in the daemon's own process, because a decoder that runs out of memory ends
//! the whole process, and there is no panic to catch.

use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::mem::ManuallyDrop;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::Duration;

use inotify::Inotify;
use midgard_config::Wallpaper;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout_at};
use tracing::{debug, info, warn};

use super::appearance::folders::{Folders, concerned, drain};
use super::read::Read;
use super::wallpaper_settings::Settings;
use convert::{Converter, Program};
use disk::{Calls, Disk, System};
use shelf::{Record, Shelf, Stamp};

pub mod convert;
mod disk;
mod shelf;

/// An image is copied when it has not changed for this long, because it may
/// still be written. If it was not finished after all, the end of the writing is
/// a change too, and it is copied again.
const QUIET: Duration = Duration::from_secs(1);

/// How long a copy may stay after the settings have named another image. The new
/// one mostly takes a few seconds, and until then the old one is better than none.
const OLD_COPY_STAYS: Duration = Duration::from_secs(10);

/// The folder is made while the user logs in, so it may come a moment after the
/// daemon. These are the waits between looks at it.
const LOOKS: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

/// Starts the module on its own thread. Never fails: without the thread there is
/// a warning, and the login screen keeps what it has.
pub fn start(settings: Settings) {
    let started = std::thread::Builder::new()
        .name("login-wallpaper".into())
        .spawn(move || contain(|| copy_until_over(&settings)));
    if let Err(error) = started {
        warn!(%error, "vordr: no thread for the login wallpaper — {CONSEQUENCE}");
    }
}

const CONSEQUENCE: &str = "the login screen does not follow the wallpaper settings until the \
     daemon is restarted; idle, sleep and locking are not affected";

/// Runs `work` and reports how it ended. A panic stops here, which needs Cargo's
/// default `panic = "unwind"`, as `wallpaper.rs` says.
fn contain(work: impl FnOnce() -> Result<(), String>) {
    // Nothing that a panic could leave half done is used afterwards.
    let error = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_panic) => "it panicked".to_string(),
    };
    warn!(%error, "vordr: the part that copies the login wallpaper has ended — {CONSEQUENCE}");
}

fn copy_until_over(settings: &Settings) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("no runtime: {error}"))?;
    // After a panic, dropping it would wait for a disk that hangs, and then
    // nobody would hear of the panic.
    let runtime = ManuallyDrop::new(runtime);
    let record = midgard_theme::paths::state_dir().map(|dir| dir.join("vordr/login-wallpaper"));
    let keeper = Keeper::new(Shelf::of_this_user(), record, Program, System);
    runtime.block_on(run(settings.subscribe(), keeper));
    Ok(())
}

/// Follows the settings. `start` keeps a sender, so this never ends.
async fn run<C: Converter, D: Disk>(
    mut settings: watch::Receiver<Read<Wallpaper>>,
    mut keeper: Keeper<C, D>,
) {
    // Whatever the settings say, and also when the copy is up to date.
    let swept = keeper.sweep();
    keeper.report(swept);
    loop {
        let wish = Wish::of(&settings.borrow_and_update());
        // Teaching note: when the settings change, `select!` drops the other
        // future wherever it is. That kills a conversion (`convert.rs`) and
        // deletes the unfinished file (`shelf::Part`).
        tokio::select! {
            changed = settings.changed() => if changed.is_err() {
                return;
            },
            () = keeper.serve(&wish) => {}
        }
    }
}

/// What the settings ask for.
#[derive(Debug, PartialEq)]
enum Wish {
    /// They cannot be read, so nobody knows.
    Unknown,
    Nothing,
    Image(PathBuf),
}

impl Wish {
    fn of(settings: &Read<Wallpaper>) -> Wish {
        match settings {
            Read::Unread => Wish::Unknown,
            Read::Good(settings) => match settings.login_screen_image() {
                Some(image) => Wish::Image(image.to_path_buf()),
                None => Wish::Nothing,
            },
        }
    }
}

/// Keeps the copy in line with the wish.
struct Keeper<C, D> {
    shelf: Shelf,
    /// What the copy was made from.
    record: Option<Record>,
    /// Where that is remembered between two starts.
    record_file: Option<PathBuf>,
    converter: C,
    disk: Calls<D>,
    /// Which copy is one of an image that is no longer wanted, and since when.
    /// Another change of the settings does not start this again. It counts for
    /// that one copy only, so a new copy can never inherit the time of an older.
    old_since: Option<(Stamp, Instant)>,
    /// The last warning, which is not repeated until something has worked.
    warned: RefCell<Option<String>>,
}

impl<C: Converter, D: Disk> Keeper<C, D> {
    fn new(shelf: Shelf, record_file: Option<PathBuf>, converter: C, disk: D) -> Self {
        let record = record_file.as_deref().and_then(Record::load);
        Keeper {
            shelf,
            record,
            record_file,
            converter,
            disk: Calls::new(disk),
            old_since: None,
            warned: RefCell::new(None),
        }
    }

    /// Does what `wish` asks for, and again when the image changes. Never ends.
    async fn serve(&mut self, wish: &Wish) {
        match wish {
            Wish::Unknown => {}
            Wish::Nothing => {
                let removed = self.remove().map_err(|error| {
                    format!(
                        "cannot remove the copy of a wallpaper from the login screen: {error} — \
                         it still shows there; the next change of the wallpaper settings or \
                         start of the daemon tries again"
                    )
                });
                self.report(removed.and_then(|()| self.sweep()));
            }
            Wish::Image(image) => {
                let mut changes = Changes::of(image);
                loop {
                    let brought = self.bring(image, &mut changes).await;
                    self.report(brought);
                    changes.next().await;
                }
            }
        }
        std::future::pending().await
    }

    fn report(&self, result: Result<(), String>) {
        let mut warned = self.warned.borrow_mut();
        match result {
            Ok(()) => *warned = None,
            Err(why) if warned.as_ref() == Some(&why) => {}
            Err(why) => {
                warn!("vordr: {why}");
                *warned = Some(why);
            }
        }
    }

    fn sweep(&self) -> Result<(), String> {
        self.shelf.sweep().map_err(|error| {
            format!(
                "cannot delete an unfinished copy of a wallpaper in {}: {error} — the login \
                 screen does not show it",
                self.shelf.folder().display()
            )
        })
    }

    /// Makes sure that the copy is one of `image` as it is now, and that
    /// `changes` tells of every later change. An error is a sentence for the user.
    async fn bring(&mut self, image: &Path, changes: &mut Changes) -> Result<(), String> {
        let mut old_goes_at = self.old_goes_at(image);
        let made = {
            let mut making = pin!(async {
                // The watches come first. A change made after that gives an event,
                // and one made before is in what is read.
                changes.arm(&self.disk).await;
                self.try_bring(image).await
            });
            loop {
                let Some(end) = old_goes_at else {
                    break making.await;
                };
                match timeout_at(end, &mut making).await {
                    Ok(made) => break made,
                    Err(_) => old_goes_at = self.end_old_copy(image),
                }
            }
        };
        let why = match made {
            Ok(None) => return Ok(()),
            Ok(Some(record)) => {
                self.record = Some(record);
                return Ok(());
            }
            Err(why) => why,
        };
        let stays = if self.has_copy_of(image) {
            "the login screen keeps the last copy of it".to_string()
        } else {
            // What is there shows an image that the user has replaced.
            match self.remove() {
                Ok(()) => "the login screen shows no image of yours".to_string(),
                Err(error) => format!("an older image stays there, removing it failed: {error}"),
            }
        };
        Err(format!(
            "cannot copy the wallpaper {} for the login screen: {why} — {stays}",
            image.display()
        ))
    }

    /// When the copy that is there has to go, if it is one of another image.
    fn old_goes_at(&mut self, image: &Path) -> Option<Instant> {
        self.old_since = match self.shelf.stamp() {
            Ok(copy) if !self.has_copy_of(image) => match self.old_since {
                Some((old, since)) if old == copy => Some((old, since)),
                _ => Some((copy, Instant::now())),
            },
            _ => None,
        };
        self.old_since.map(|(_, since)| since + OLD_COPY_STAYS)
    }

    /// Removes the copy of another image while the one of `image` is being made.
    /// Says when to try again, if that failed.
    fn end_old_copy(&self, image: &Path) -> Option<Instant> {
        let seconds = OLD_COPY_STAYS.as_secs();
        let (what, again) = match self.unshelve() {
            Ok(()) => (
                "the login screen shows no image of yours until it is".to_string(),
                None,
            ),
            Err(error) => (
                format!(
                    "an older image stays there, removing it failed: {error}; that is tried \
                     again every {seconds} seconds until the new one is ready"
                ),
                Some(Instant::now() + OLD_COPY_STAYS),
            ),
        };
        self.report(Err(format!(
            "the wallpaper {} for the login screen is not ready after {seconds} seconds, because \
             it keeps changing, is slow to convert or its disk does not answer — {what}",
            image.display(),
        )));
        again
    }

    /// Makes the copy, and says what it was made from. `None` when the one that is
    /// there is up to date.
    async fn try_bring(&self, image: &Path) -> Result<Option<Record>, String> {
        self.wait_for_shelf().await?;
        let folder = self.shelf.folder().to_path_buf();
        if self
            .ask(image, move |image| Ok(Shelf::holds(&folder, image)))
            .await?
        {
            // Each copy would be a change of the image, and lead to the next copy.
            return Err("it is the copy itself, or in the folder of the copy".into());
        }
        if self.is_up_to_date(image).await {
            return Ok(None);
        }
        loop {
            self.quiet(image).await?;
            let (source, seen) = self.ask(image, open).await?;
            let part = self.shelf.part().map_err(cannot_write)?;
            let target = part.file().try_clone().map_err(cannot_write)?;
            let converted = self.converter.convert(source, target).await;
            // It changed meanwhile, so this may be half of each.
            if self.ask(image, Stamp::of).await.ok() != Some(seen) {
                continue;
            }
            converted?;
            let copy = part.put().map_err(cannot_write)?;
            let record = Record {
                image: image.to_path_buf(),
                seen,
                copy,
            };
            if let Some(file) = &self.record_file
                && let Err(error) = record.save(file)
            {
                // It costs only a needless copy at the next start.
                debug!(%error, "vordr: could not note which login wallpaper was copied");
            }
            info!(image = %image.display(), "vordr: wallpaper copied for the login screen");
            return Ok(Some(record));
        }
    }

    /// Asks the disk about `image`. An error is a reason for the user.
    async fn ask<T: Send + 'static>(
        &self,
        image: &Path,
        call: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let answer = self.disk.ask(image, call).await.flatten();
        answer.map_err(|error| error.to_string())
    }

    /// Waits until `image` stays as it is.
    async fn quiet(&self, image: &Path) -> Result<(), String> {
        let mut before = self.ask(image, Stamp::of).await;
        loop {
            sleep(QUIET).await;
            let now = self.ask(image, Stamp::of).await;
            match (&before, now) {
                (Ok(before), Ok(now)) if *before == now => return Ok(()),
                // Missing twice in a row, so this is no save that replaces the file.
                (Err(_), Err(error)) => return Err(error),
                (_, now) => before = now,
            }
        }
    }

    async fn wait_for_shelf(&self) -> Result<(), String> {
        for wait in LOOKS {
            if self.shelf.exists()? {
                return Ok(());
            }
            sleep(wait).await;
        }
        if self.shelf.exists()? {
            return Ok(());
        }
        Err(format!(
            "there is no folder {}, which a Modgud with login wallpapers makes when you log in",
            self.shelf.folder().display()
        ))
    }

    async fn is_up_to_date(&self, image: &Path) -> bool {
        match &self.record {
            Some(record) if self.has_copy_of(image) => {
                self.ask(image, Stamp::of).await.ok() == Some(record.seen)
            }
            _ => false,
        }
    }

    /// Whether the copy that is there now was made from `image`, in whatever
    /// state that was then.
    fn has_copy_of(&self, image: &Path) -> bool {
        self.record.as_ref().is_some_and(|record| {
            record.image == image && self.shelf.stamp().ok() == Some(record.copy)
        })
    }

    fn remove(&mut self) -> io::Result<()> {
        self.unshelve()?;
        self.record = None;
        Ok(())
    }

    /// Removes the copy and the note about it.
    fn unshelve(&self) -> io::Result<()> {
        if self.shelf.remove()? {
            info!("vordr: the copy of a wallpaper was removed from the login screen");
        }
        if let Some(file) = &self.record_file {
            // It is of no use now, and it names an image of the user's.
            std::fs::remove_file(file).ok();
        }
        Ok(())
    }
}

fn cannot_write(error: io::Error) -> String {
    format!("the copy could not be written: {error}")
}

/// Opens `image` and says which state of it that is.
fn open(image: &Path) -> io::Result<(File, Stamp)> {
    let file = File::options()
        .read(true)
        // Opening a pipe would otherwise wait for a writer. For a file it
        // changes nothing.
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
        .open(image)?;
    let seen = Stamp::from_metadata(&file.metadata()?)?;
    Ok((file, seen))
}

/// Tells when the image at a path may be another one.
struct Changes {
    image: PathBuf,
    /// Not there when following failed, after a warning.
    follower: Option<(AsyncFd<Inotify>, Folders)>,
}

impl Changes {
    fn of(image: &Path) -> Changes {
        let follower = Inotify::init().and_then(|inotify| {
            let folders = Folders::new(&inotify);
            let inotify = AsyncFd::with_interest(inotify, Interest::READABLE)?;
            Ok((inotify, folders))
        });
        let mut changes = Changes {
            image: image.to_path_buf(),
            follower: None,
        };
        match follower {
            Ok(follower) => changes.follower = Some(follower),
            Err(error) => changes.give_up(&error),
        }
        changes
    }

    /// Watches the folders that lead to the image now, and forgets the changes
    /// up to here.
    async fn arm<D: Disk>(&mut self, disk: &Calls<D>) {
        let Some((mut inotify, mut folders)) = self.follower.take() else {
            return;
        };
        let armed = disk.ask(&self.image, move |image| {
            let refused = folders.arm(&[image.to_path_buf()]);
            (folders, refused)
        });
        let (folders, refused) = match armed.await {
            Ok(armed) => armed,
            Err(error) => return self.give_up(&error),
        };
        // The folder above is watched as well, only to see the folder itself go.
        let own = self.image.parent();
        if let Some((_, error)) = refused.iter().find(|(folder, _)| Some(&**folder) == own) {
            debug!(%error, "vordr: cannot watch the folder of the login wallpaper");
        }
        match drain(inotify.get_mut()) {
            Ok(()) => self.follower = Some((inotify, folders)),
            Err(error) => self.give_up(&error),
        }
    }

    /// Waits for a change; forever if there is nothing to tell of one.
    async fn next(&mut self) {
        while let Some((inotify, folders)) = &mut self.follower {
            match concerned(inotify, folders).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => self.give_up(&error),
            }
        }
        std::future::pending().await
    }

    fn give_up(&mut self, error: &io::Error) {
        self.follower = None;
        warn!(
            %error,
            "vordr: cannot follow the wallpaper for the login screen — new content in the same \
             file is copied at the next start of the daemon"
        );
    }
}

#[cfg(test)]
mod tests;
