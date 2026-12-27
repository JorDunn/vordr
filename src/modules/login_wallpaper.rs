//! Copies an image for the login screen, which cannot read a home folder.
//!
//! `Wallpaper::login_screen_image` says which image that is; this module has no
//! rule of its own for it. The copy goes to this user's folder in
//! `/var/lib/midgard-wallpapers`. `docs/ARCHITECTURE.md` in JorDunn/modgud,
//! "Login wallpapers", is the contract for that folder.
//!
//! - [`convert`] makes the new image, in a process of its own.
//! - [`shelf`] is the folder: how the copy is put there and removed.
//! - This file decides when, and which copy may stay when something fails.
//!
//! # Which copy may stay
//!
//! The user has agreed to show the image that the settings name. When that image
//! cannot be copied, an older copy of the same path stays. A copy of any other
//! image is removed. Settings that cannot be read change nothing.
//!
//! # Kept apart from locking (binding)
//!
//! As `wallpaper.rs`: [`start`] only starts a thread, which has a runtime of its
//! own. `main.rs` neither waits for it nor watches it. An image is never decoded
//! in the daemon's own process, because a decoder that runs out of memory ends
//! the whole process, and there is no panic to catch.

use std::fs::File;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use inotify::Inotify;
use midgard_config::Wallpaper;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use super::appearance::folders::{Folders, concerned, drain};
use super::read::Read;
use super::wallpaper_settings::Settings;
use convert::{Converter, Program};
use shelf::{Record, Shelf, Stamp};

pub mod convert;
mod shelf;

/// An image is copied when it has not changed for this long, because it may
/// still be written. If it was not finished after all, the end of the writing is
/// a change too, and it is copied again.
const QUIET: Duration = Duration::from_secs(1);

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
    let record = midgard_theme::paths::state_dir().map(|dir| dir.join("vordr/login-wallpaper"));
    let keeper = Keeper::new(Shelf::of_this_user(), record, Program);
    runtime.block_on(run(settings.subscribe(), keeper));
    Ok(())
}

/// Follows the settings. `start` keeps a sender, so this never ends.
async fn run<C: Converter>(mut settings: watch::Receiver<Read<Wallpaper>>, mut keeper: Keeper<C>) {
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
struct Keeper<C> {
    shelf: Shelf,
    /// What the copy was made from.
    record: Option<Record>,
    /// Where that is remembered between two starts.
    record_file: Option<PathBuf>,
    converter: C,
    /// The last warning, which is not repeated until something has worked.
    warned: Option<String>,
}

impl<C: Converter> Keeper<C> {
    fn new(shelf: Shelf, record_file: Option<PathBuf>, converter: C) -> Self {
        let record = record_file.as_deref().and_then(Record::load);
        Keeper {
            shelf,
            record,
            record_file,
            converter,
            warned: None,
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
                self.report(removed);
            }
            Wish::Image(image) => {
                let mut changes = Changes::of(image);
                loop {
                    // The watches come first. A change made after that gives an
                    // event, and one made before is in what is read.
                    changes.arm();
                    let brought = self.bring(image).await;
                    self.report(brought);
                    changes.next().await;
                }
            }
        }
        std::future::pending().await
    }

    fn report(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.warned = None,
            Err(why) if self.warned.as_ref() == Some(&why) => {}
            Err(why) => {
                warn!("vordr: {why}");
                self.warned = Some(why);
            }
        }
    }

    /// Makes sure that the copy is one of `image` as it is now. An error is a
    /// sentence for the user.
    async fn bring(&mut self, image: &Path) -> Result<(), String> {
        let Err(why) = self.try_bring(image).await else {
            return Ok(());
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

    async fn try_bring(&mut self, image: &Path) -> Result<(), String> {
        self.wait_for_shelf().await?;
        if self.is_up_to_date(image) {
            return Ok(());
        }
        loop {
            quiet(image).await.map_err(|error| error.to_string())?;
            let (source, seen) = open(image).map_err(|error| error.to_string())?;
            let part = self.shelf.part().map_err(cannot_write)?;
            let target = part.file().try_clone().map_err(cannot_write)?;
            let converted = self.converter.convert(source, target).await;
            // It changed meanwhile, so this may be half of each.
            if Stamp::of(image).ok() != Some(seen) {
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
            self.record = Some(record);
            info!(image = %image.display(), "vordr: wallpaper copied for the login screen");
            return Ok(());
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

    fn is_up_to_date(&self, image: &Path) -> bool {
        self.has_copy_of(image)
            && self
                .record
                .as_ref()
                .is_some_and(|record| Stamp::of(image).ok() == Some(record.seen))
    }

    /// Whether the copy that is there now was made from `image`, in whatever
    /// state that was then.
    fn has_copy_of(&self, image: &Path) -> bool {
        self.record.as_ref().is_some_and(|record| {
            record.image == image && self.shelf.stamp().ok() == Some(record.copy)
        })
    }

    fn remove(&mut self) -> io::Result<()> {
        if self.shelf.remove()? {
            info!("vordr: the copy of a wallpaper was removed from the login screen");
        }
        self.record = None;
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

/// Waits until `image` stays as it is.
async fn quiet(image: &Path) -> io::Result<()> {
    let mut before = Stamp::of(image);
    loop {
        sleep(QUIET).await;
        let now = Stamp::of(image);
        match (&before, now) {
            (Ok(before), Ok(now)) if *before == now => return Ok(()),
            // Missing twice in a row, so this is no save that replaces the file.
            (Err(_), Err(error)) => return Err(error),
            (_, now) => before = now,
        }
    }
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
    fn arm(&mut self) {
        let Some((inotify, folders)) = &mut self.follower else {
            return;
        };
        let refused = folders.arm(std::slice::from_ref(&self.image));
        // The folder above is watched as well, only to see the folder itself go.
        let own = self.image.parent();
        if let Some((_, error)) = refused.iter().find(|(folder, _)| Some(&**folder) == own) {
            debug!(%error, "vordr: cannot watch the folder of the login wallpaper");
        }
        if let Err(error) = drain(inotify.get_mut()) {
            self.give_up(&error);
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
