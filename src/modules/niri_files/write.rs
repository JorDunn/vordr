//! Puts a [`Document`] in place, next to the user's niri config.
//!
//! One mistake in an included file makes niri refuse the user's whole config,
//! and at login that means niri's built-in one. So nothing is put in place that
//! `niri validate` has not accepted, and when it cannot be asked, the last file
//! stays.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tracing::{info, warn};

use super::render::{Document, MARK, Piece};

/// How long one `niri validate` may take. It normally takes milliseconds.
const ANSWER: Duration = Duration::from_secs(10);

/// How long one file may take in all. Each wrong setting costs several calls.
const UPDATE: Duration = Duration::from_secs(60);

/// More backups than anybody has.
const MAX_BACKUPS: usize = 1000;

/// The niri program. A trait, so that tests can use a fake one.
pub trait Niri {
    /// Whether niri accepts `file` as a config. An error when it did not say.
    async fn accepts(&self, file: &Path) -> Result<bool, String>;
}

/// The real program, from `$PATH`.
pub struct Program;

impl Niri for Program {
    /// `validate` reads the file that it is given, and nothing else.
    async fn accepts(&self, file: &Path) -> Result<bool, String> {
        let status = Command::new("niri")
            .args(["validate", "-c"])
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Stops it when the time is up.
            .kill_on_drop(true)
            .status();
        let status = tokio::time::timeout(ANSWER, status)
            .await
            .map_err(|_elapsed| "niri validate did not end in time".to_string())?
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => "niri is not installed".to_string(),
                _ => format!("niri validate did not start: {error}"),
            })?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            // 2 is a mistake in the command line, so another version of niri.
            _ => Err(format!("niri validate failed: {status}")),
        }
    }
}

/// The folder of the user's niri config, found as niri finds it. A config that
/// was given to niri with `-c` cannot be known here.
pub fn folder(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    let path = |name| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(config) = path("NIRI_CONFIG") {
        return match config.parent() {
            Some(folder) if config.is_absolute() => Ok(folder.into()),
            _ => Err(format!(
                "NIRI_CONFIG is not an absolute path: {}",
                config.display()
            )),
        };
    }
    path("XDG_CONFIG_HOME")
        .filter(|folder| folder.is_absolute())
        .or_else(|| path("HOME").map(|home| home.join(".config")))
        .map(|folder| folder.join("niri"))
        .ok_or_else(|| "there is no home folder".into())
}

/// One of the two files, and what became of it so far.
pub struct Target {
    path: PathBuf,
    /// The new content until it is put in place. In the same folder, because a
    /// rename works only there.
    draft: PathBuf,
    /// What the file says, if the last update worked.
    done: Option<Document>,
    /// The settings that niri refused, so that each gives one warning.
    refused: Vec<Piece>,
    /// Why the last update did not work.
    failure: Option<String>,
}

impl Target {
    pub fn new(folder: &Path, name: &'static str) -> Target {
        Target {
            path: folder.join(name),
            draft: folder.join(format!(".{name}.new")),
            done: None,
            refused: Vec::new(),
            failure: None,
        }
    }

    /// Makes the file say what `document` says. It never fails: what goes wrong
    /// is a warning, once, and the file stays as it is.
    pub async fn update(&mut self, document: Document, niri: &impl Niri) {
        if self.done.as_ref() == Some(&document) {
            return;
        }
        let put = tokio::time::timeout(UPDATE, self.put(&document, niri)).await;
        // Gone already if it was renamed.
        let _ = fs::remove_file(&self.draft);
        match put.unwrap_or_else(|_elapsed| Err("it took too long".into())) {
            Ok(refused) => {
                for piece in refused.iter().filter(|piece| !self.refused.contains(piece)) {
                    warn!(
                        "vordr: {}: niri does not accept this setting — it is left out of {}",
                        piece.key,
                        self.path.display()
                    );
                }
                self.refused = refused;
                self.failure = None;
                self.done = Some(document);
            }
            Err(reason) => {
                if self.failure.as_ref() != Some(&reason) {
                    warn!(
                        "vordr: {} stays as it is, without the newest settings: {reason}",
                        self.path.display()
                    );
                }
                self.failure = Some(reason);
                self.done = None;
            }
        }
    }

    /// Returns the settings that niri does not accept.
    async fn put(&self, document: &Document, niri: &impl Niri) -> Result<Vec<Piece>, String> {
        if let Some(folder) = self.path.parent() {
            fs::create_dir_all(folder).map_err(about(folder))?;
        }
        let every: Vec<usize> = (0..document.len()).collect();
        let used = if self.accepts(document, &every, niri).await? {
            every
        } else {
            let used = self.accepted(document, niri).await?;
            // The last draft was not always the one with exactly these.
            if !self.accepts(document, &used, niri).await? {
                return Err("niri does not give the same answer twice".into());
            }
            used
        };
        // The draft now holds what niri has just accepted.
        self.put_in_place(&document.text(&used))
            .map_err(about(&self.path))?;
        let refused = (0..document.len()).filter(|index| !used.contains(index));
        Ok(refused
            .filter_map(|index| document.piece(index).cloned())
            .collect())
    }

    async fn accepts(
        &self,
        document: &Document,
        used: &[usize],
        niri: &impl Niri,
    ) -> Result<bool, String> {
        self.write_draft(&document.text(used))
            .map_err(about(&self.draft))?;
        niri.accepts(&self.draft).await
    }

    /// The settings that niri accepts together. Of two that clash, the first.
    ///
    /// Teaching note: niri stops at its first error and does not name our key,
    /// so this asks about groups. A group that is accepted is done; one that is
    /// refused is cut in half, down to single settings. With a few wrong ones
    /// among a hundred that takes tens of calls, not a hundred.
    async fn accepted(&self, document: &Document, niri: &impl Niri) -> Result<Vec<usize>, String> {
        if !self.accepts(document, &[], niri).await? {
            return Err("niri does not accept the look of the theme".into());
        }
        let mut used: Vec<usize> = Vec::new();
        // A stack, so that the settings are looked at in their order.
        let mut groups = vec![(0..document.len()).collect::<Vec<usize>>()];
        while let Some(mut group) = groups.pop() {
            let with_group = [used.as_slice(), group.as_slice()].concat();
            if self.accepts(document, &with_group, niri).await? {
                used = with_group;
            } else if group.len() > 1 {
                let second_half = group.split_off(group.len() / 2);
                groups.push(second_half);
                groups.push(group);
            }
        }
        Ok(used)
    }

    fn write_draft(&self, text: &str) -> io::Result<()> {
        // Not through a link that somebody put there.
        match fs::remove_file(&self.draft) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut draft = File::create_new(&self.draft)?;
        draft.write_all(text.as_bytes())
    }

    /// Renames the draft, which holds `text`, to the real name.
    fn put_in_place(&self, text: &str) -> io::Result<()> {
        let backup = match self.current()? {
            Current::Nothing => None,
            Current::Ours(current) if current == text.as_bytes() => return Ok(()),
            Current::Ours(_) => None,
            Current::Foreign => Some(self.back_up()?),
        };
        // So that a power cut cannot leave an empty file under the real name.
        let synced = File::open(&self.draft).and_then(|draft| draft.sync_all());
        if let Err(error) = synced.and_then(|()| fs::rename(&self.draft, &self.path)) {
            // The user's file is still in its place.
            if let Some(backup) = backup {
                let _ = fs::remove_file(backup);
            }
            return Err(error);
        }
        if let Some(backup) = backup {
            warn!(
                "vordr: Midgard did not write {}, so it is now {} — Midgard has put its own file \
                 in its place",
                self.path.display(),
                backup.display()
            );
        }
        info!(file = %self.path.display(), "vordr: niri settings written");
        Ok(())
    }

    fn current(&self) -> io::Result<Current> {
        // Midgard never makes a link, so it is the user's, even if it leads to
        // a file that Midgard wrote, or nowhere.
        if self.path.is_symlink() {
            return Ok(Current::Foreign);
        }
        match fs::read(&self.path) {
            Ok(content) if content.starts_with(MARK.as_bytes()) => Ok(Current::Ours(content)),
            Ok(_) => Ok(Current::Foreign),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Current::Nothing),
            Err(e) => Err(e),
        }
    }

    /// Gives the user's file a second name. Unlike a rename, this never
    /// replaces a file that has that name, and niri finds the include file at
    /// every moment. The rename of the draft then takes the first name away.
    fn back_up(&self) -> io::Result<PathBuf> {
        for number in 0..MAX_BACKUPS {
            let mut backup = self.path.clone().into_os_string();
            backup.push(".bak");
            if number > 0 {
                backup.push(format!(".{number}"));
            }
            let backup = PathBuf::from(backup);
            match fs::hard_link(&self.path, &backup) {
                Ok(()) => return Ok(backup),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(io::Error::other(format!("cannot make a backup: {error}")));
                }
            }
        }
        Err(io::Error::other("there are too many backups"))
    }
}

/// What has the name of our file now.
enum Current {
    Nothing,
    Ours(Vec<u8>),
    Foreign,
}

fn about(path: &Path) -> impl FnOnce(io::Error) -> String {
    let path = path.display().to_string();
    move |error| format!("{path}: {error}")
}

#[cfg(test)]
mod tests;
