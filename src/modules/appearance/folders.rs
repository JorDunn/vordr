//! Which folders to watch with inotify, and for which names in them.
//!
//! Folders are watched, not files, because a save that renames a new file
//! into place replaces the file a watch would be on. While a file's folder is
//! missing, the nearest folder above it that exists is watched instead.
//!
//! This is `libmidgard`'s `live/folders.rs` (tag 2.5.0). That crate brings in
//! iced, so this daemon cannot depend on it, and `midgard-config` has its own
//! private copy too. If `midgard-theme` ever offers a watcher, use that and
//! delete this file. Only [`concerned`] and [`drain`] at the end are our own.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use inotify::{Event, EventMask, Inotify, WatchDescriptor, WatchMask, Watches};
use tokio::io::unix::AsyncFd;

/// A limit on the paths looked at for one file, so that symbolic links that
/// go in circles end. Linux itself gives up after 40 links.
const MAX_STEPS: usize = 64;

/// How often [`Folders::arm`] looks again when folders come and go meanwhile.
const MAX_LOOKS: usize = 16;

/// The ways the thing behind a name changes: saved in place, renamed onto,
/// made, linked, deleted, moved away, or made readable. And the folder itself
/// deleted or moved.
///
/// `MASK_ADD` is for [`Folders::arm`], which places a watch again where there
/// is one. Without it the kernel empties the old mask before it fills in the
/// new one, and an event in that moment is lost.
fn mask() -> WatchMask {
    WatchMask::CLOSE_WRITE
        | WatchMask::MOVED_TO
        | WatchMask::MOVED_FROM
        | WatchMask::CREATE
        | WatchMask::DELETE
        | WatchMask::ATTRIB
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF
        | WatchMask::ONLYDIR
        | WatchMask::MASK_ADD
}

/// The names that matter in each watched folder.
type Names = HashMap<WatchDescriptor, HashSet<OsString>>;

pub struct Folders {
    watches: Watches,
    names: Names,
}

impl Folders {
    pub fn new(inotify: &Inotify) -> Folders {
        Folders {
            watches: inotify.watches(),
            names: HashMap::new(),
        }
    }

    /// Watch the folders that matter for `files` now, and no others.
    ///
    /// A folder can appear, already filled, after the look at the disk and
    /// before the watch on its parent. So this looks again after placing the
    /// watches, until a look finds nothing new. From then on, every change
    /// gives an event.
    ///
    /// Returns the folders that could not be watched, and why, a folder once
    /// for each name wanted in it. The others are watched all the same.
    pub fn arm(&mut self, files: &[PathBuf]) -> Vec<(PathBuf, io::Error)> {
        let mut refused = Vec::new();
        for _ in 0..MAX_LOOKS {
            let mut found = Names::new();
            let mut vanished = false;
            refused.clear();
            for (folder, name) in places(files) {
                match self.watches.add(&folder, mask()) {
                    Ok(watch) => {
                        found.entry(watch).or_default().insert(name);
                    }
                    // Deleted since the look.
                    Err(e)
                        if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                    {
                        vanished = true;
                    }
                    Err(e) => {
                        refused.push((folder, e));
                    }
                }
            }
            for old in self.names.keys().filter(|old| !found.contains_key(old)) {
                // Fails when the folder is gone, and its watch with it.
                let _ = self.watches.remove(old.clone());
            }
            let settled = !vanished && found == self.names;
            self.names = found;
            if settled {
                break;
            }
        }
        refused
    }

    /// Whether `event` can change which file is read, or what is in it.
    pub fn concerns<S: AsRef<OsStr>>(&self, event: &Event<S>) -> bool {
        // The queue was full: anything may have happened.
        if event.mask.contains(EventMask::Q_OVERFLOW) {
            return true;
        }
        let Some(names) = self.names.get(&event.wd) else {
            return false;
        };
        match &event.name {
            Some(name) => names.contains(name.as_ref()),
            None => event
                .mask
                .intersects(EventMask::DELETE_SELF | EventMask::MOVE_SELF | EventMask::UNMOUNT),
        }
    }
}

/// Every folder and name in it that decides what `files` lead to.
fn places(files: &[PathBuf]) -> Vec<(PathBuf, OsString)> {
    let mut places = Vec::new();
    for file in files {
        follow(file, &mut HashSet::new(), &mut places);
    }
    places
}

fn follow(path: &Path, seen: &mut HashSet<PathBuf>, places: &mut Vec<(PathBuf, OsString)>) {
    if seen.len() == MAX_STEPS || !seen.insert(path.to_path_buf()) {
        return;
    }
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    if folder.is_dir() {
        places.push((folder.to_path_buf(), name.to_os_string()));
        // The folder's own watch reports its deletion only when no process
        // uses it any more, and a shell may still be in it. Its parent
        // reports it at once.
        if let (Some(above), Some(name)) = (folder.parent(), folder.file_name()) {
            places.push((above.to_path_buf(), name.to_os_string()));
        }
        if folder.is_symlink() {
            follow(folder, seen, places);
        }
    } else {
        // Wait for the folder in the nearest one above it that exists.
        follow(folder, seen, places);
    }
    if let Ok(target) = path.read_link() {
        follow(&folder.join(target), seen, places);
    }
}

/// Room for many events: one is 16 bytes and a file name.
const BUFFER: usize = 4096;

/// Wait for events, and say whether any was about the files.
pub async fn concerned(inotify: &mut AsyncFd<Inotify>, folders: &Folders) -> io::Result<bool> {
    let mut buffer = [0; BUFFER];
    let mut ready = inotify.readable_mut().await?;
    let read = ready.try_io(|fd| {
        let mut events = fd.get_mut().read_events(&mut buffer)?;
        Ok(events.any(|event| folders.concerns(&event)))
    });
    match read {
        Ok(Err(e)) if e.kind() == ErrorKind::Interrupted => Ok(false),
        Ok(read) => read,
        Err(_would_block) => Ok(false),
    }
}

/// Drop the events that are waiting. The read that follows answers them all.
pub fn drain(inotify: &mut Inotify) -> io::Result<()> {
    let mut buffer = [0; BUFFER];
    loop {
        match inotify.read_events(&mut buffer) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}
