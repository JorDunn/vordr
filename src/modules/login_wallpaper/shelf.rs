//! This user's folder for login wallpapers, and the note of what is in it.
//!
//! The folder belongs to the user and to the group `greeter`, and gives that
//! group to every new file in it. So a new file must be made right there: one
//! that is moved in keeps its old group, and the greeter could not read it.

use std::ffi::OsString;
use std::fs::{File, Metadata, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Holds one folder for each user id. A systemd unit of the greeter makes them.
const SHARED: &str = "/var/lib/midgard-wallpapers";

/// Names another folder instead, for tests and trial runs.
const SHARED_VARIABLE: &str = "VORDR_LOGIN_WALLPAPERS_DIR";

/// The one file that the greeter reads.
const NAME: &str = "wallpaper";

/// How the names of unfinished files start.
const PART: &str = ".wallpaper.";

/// The greeter's limit.
pub const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The owner writes, the greeter's group reads.
const MODE: u32 = 0o640;

#[derive(Debug)]
pub struct Shelf {
    folder: PathBuf,
}

impl Shelf {
    pub fn of_this_user() -> Shelf {
        let shared = std::env::var_os(SHARED_VARIABLE).filter(|folder| !folder.is_empty());
        let user = rustix::process::getuid().as_raw();
        Shelf {
            folder: PathBuf::from(shared.unwrap_or_else(|| SHARED.into())).join(user.to_string()),
        }
    }

    #[cfg(test)]
    pub fn at(folder: &Path) -> Shelf {
        Shelf {
            folder: folder.to_path_buf(),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Whether the folder is there. Something else in its place is an error.
    pub fn exists(&self) -> Result<bool, String> {
        let wrong = |what: &str| Err(format!("{}: {what}", self.folder.display()));
        match std::fs::symlink_metadata(&self.folder) {
            Ok(found) if found.is_dir() => Ok(true),
            Ok(_) => wrong("not a folder"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => wrong(&error.to_string()),
        }
    }

    /// The state of the copy that is there.
    pub fn stamp(&self) -> io::Result<Stamp> {
        Stamp::from_metadata(&std::fs::symlink_metadata(self.folder.join(NAME))?)
    }

    /// Starts a new copy, which the greeter does not see yet.
    pub fn part(&self) -> io::Result<Part> {
        self.sweep()?;
        let path = self.folder.join(format!("{PART}{}", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(Part {
            path,
            file,
            folder: self.folder.clone(),
        })
    }

    /// Whether `path` leads into the folder, also when there is no such file.
    pub fn holds(folder: &Path, path: &Path) -> bool {
        let Ok(folder) = folder.canonicalize() else {
            return false;
        };
        let mut path = path.to_path_buf();
        // Link by link, because `canonicalize` fails for a link to no file. Linux
        // itself gives up after 40.
        for _ in 0..40 {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return false;
            };
            let Ok(parent) = parent.canonicalize() else {
                return false;
            };
            if parent.starts_with(&folder) {
                return true;
            }
            match parent.join(name).read_link() {
                Ok(target) => path = parent.join(target),
                Err(_) => return false,
            }
        }
        false
    }

    /// Removes the copy, and says whether there was one. No folder is no copy.
    /// Unfinished files stay: one may be in work, and one that cannot be deleted
    /// must not keep the copy on show.
    pub fn remove(&self) -> io::Result<bool> {
        if !self.exists().map_err(io::Error::other)? {
            return Ok(false);
        }
        let removed = remove(&self.folder.join(NAME))?;
        if removed {
            sync(&self.folder);
        }
        Ok(removed)
    }

    /// Deletes what a daemon that was killed had not finished. That is an image
    /// of the user's too. One that cannot be deleted does not protect the others.
    pub fn sweep(&self) -> io::Result<()> {
        // Something else in place of the folder holds nothing of ours. Whoever
        // needs the folder reports that.
        if !matches!(self.exists(), Ok(true)) {
            return Ok(());
        }
        let mut result = Ok(());
        for entry in std::fs::read_dir(&self.folder)? {
            let entry = entry?;
            if entry.file_name().as_bytes().starts_with(PART.as_bytes())
                && let Err(error) = remove(&entry.path())
            {
                result = Err(error);
            }
        }
        result
    }
}

fn remove(file: &Path) -> io::Result<bool> {
    match std::fs::remove_file(file) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Makes a change of the names in `folder` survive a power loss. Where that is
/// not possible, the change itself has been made all the same.
fn sync(folder: &Path) {
    File::open(folder).and_then(|folder| folder.sync_all()).ok();
}

/// A copy that is not finished. It is deleted when it is dropped before
/// [`put`](Part::put).
#[derive(Debug)]
pub struct Part {
    path: PathBuf,
    file: File,
    folder: PathBuf,
}

impl Part {
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Puts it in the place of the old copy, in one step.
    pub fn put(self) -> io::Result<Stamp> {
        let found = self.file.metadata()?;
        if found.len() == 0 || found.len() > MAX_BYTES {
            return Err(io::Error::other(format!("it has {} bytes", found.len())));
        }
        if found.gid() != std::fs::metadata(&self.folder)?.gid() {
            return Err(io::Error::other(
                "the folder does not pass its group on, so the login screen could not read it; \
                 logging in again repairs the folder",
            ));
        }
        self.file.set_permissions(Permissions::from_mode(MODE))?;
        self.file.sync_all()?;
        std::fs::rename(&self.path, self.folder.join(NAME))?;
        sync(&self.folder);
        Stamp::from_metadata(&self.file.metadata()?)
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        // After `put` there is nothing with this name.
        std::fs::remove_file(&self.path).ok();
    }
}

/// Tells one state of a file from another without reading it. Not the time of
/// the last change of the inode: a new link or a backup program changes that,
/// and the content is the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    inode: u64,
    size: u64,
    seconds: i64,
    nanoseconds: i64,
}

impl Stamp {
    /// Fails for anything but a file. Follows symbolic links.
    pub fn of(path: &Path) -> io::Result<Stamp> {
        Stamp::from_metadata(&std::fs::metadata(path)?)
    }

    pub fn from_metadata(found: &Metadata) -> io::Result<Stamp> {
        if !found.is_file() {
            return Err(io::Error::other("not a file"));
        }
        Ok(Stamp {
            inode: found.ino(),
            size: found.len(),
            seconds: found.mtime(),
            nanoseconds: found.mtime_nsec(),
        })
    }

    fn numbers(self) -> [i128; 4] {
        [
            self.inode.into(),
            self.size.into(),
            self.seconds.into(),
            self.nanoseconds.into(),
        ]
    }

    fn from_numbers([inode, size, seconds, nanoseconds]: [i128; 4]) -> Option<Stamp> {
        Some(Stamp {
            inode: inode.try_into().ok()?,
            size: size.try_into().ok()?,
            seconds: seconds.try_into().ok()?,
            nanoseconds: nanoseconds.try_into().ok()?,
        })
    }
}

/// What the copy was made from. It is kept in a file, so that the next start
/// knows whether the copy is up to date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub image: PathBuf,
    /// The state of the image that was copied.
    pub seen: Stamp,
    pub copy: Stamp,
}

/// Change it when new copies look different, so that old ones are made again.
const VERSION: i128 = 1;

impl Record {
    /// `None` when there is no file that can be understood. That costs only a
    /// new copy.
    pub fn load(file: &Path) -> Option<Record> {
        let bytes = std::fs::read(file).ok()?;
        // One line of numbers. The rest is the path, which can have any bytes.
        let end = bytes.iter().position(|byte| *byte == b'\n')?;
        let (line, image) = (std::str::from_utf8(&bytes[..end]).ok()?, &bytes[end + 1..]);
        let numbers: Vec<i128> = line
            .split(' ')
            .map(|number| number.parse().ok())
            .collect::<Option<_>>()?;
        let [VERSION, a, b, c, d, e, f, g, h] = numbers[..] else {
            return None;
        };
        Some(Record {
            image: OsString::from_vec(image.to_vec()).into(),
            seen: Stamp::from_numbers([a, b, c, d])?,
            copy: Stamp::from_numbers([e, f, g, h])?,
        })
    }

    pub fn save(&self, file: &Path) -> io::Result<()> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let mut bytes = VERSION.to_string().into_bytes();
        for number in [self.seen, self.copy].map(Stamp::numbers).concat() {
            write!(bytes, " {number}")?;
        }
        bytes.push(b'\n');
        bytes.extend_from_slice(self.image.as_os_str().as_bytes());
        let part = file.with_extension("part");
        std::fs::write(&part, bytes)?;
        std::fs::rename(&part, file)
    }
}
