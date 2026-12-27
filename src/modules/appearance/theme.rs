//! The user's theme and mode: `theme.toml` and the theme file it names, read
//! once and then followed.
//!
//! All file work runs in `spawn_blocking`, so a slow disk never holds up the
//! answers to the portal, which run on the same thread as [`follow`].

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use inotify::Inotify;
use midgard_theme::paths::Env;
use midgard_theme::{
    Catalog, Chrome, Mode, Preference, Selection, SystemAppearance, Theme, load_with,
};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::Event;
use super::folders::Folders;
use super::policy::{Rgb, Themed};

/// One save causes several file events. Those that arrive this soon after the
/// first are answered with one read. The same time as in `libmidgard`.
const DEBOUNCE: Duration = Duration::from_millis(100);

/// A program that saves in place empties the file and then writes it. An
/// empty or broken `theme.toml` is believed when it is this old.
const HALF_SAVED: Duration = Duration::from_millis(500);

/// But while saves never pause, only for this long.
const HALF_SAVED_LIMIT: Duration = Duration::from_secs(3);

/// One look at the files.
#[derive(Debug)]
struct Look {
    themed: Themed,
    /// Why `themed` is not what the user asked for but a fallback.
    error: Option<String>,
    /// `theme.toml` may be half saved: look again after this time.
    again: Option<Duration>,
    /// The files that decide the theme, whether they exist or not.
    files: Vec<PathBuf>,
}

fn look(env: &Env) -> Look {
    let (selection, error, again) = read_selection(env);
    let catalog = Catalog::discover_in(env);
    // Without a system scheme here: `Policy` decides with it.
    let load = |mode| {
        let selection = Selection {
            mode,
            ..selection.clone()
        };
        load_with(&catalog, &selection, &SystemAppearance::default())
    };
    let default = load(Preference::Auto);
    Look {
        themed: Themed {
            mode: selection.mode,
            default_mode: default.theme.mode,
            light_accent: accent(&load(Preference::Fixed(Mode::Light)).theme),
            dark_accent: accent(&load(Preference::Fixed(Mode::Dark)).theme),
        },
        error: error.or(default.error.map(|e| e.to_string())),
        again,
        files: files(env, &catalog, &selection.theme),
    }
}

/// Midgard has no role called "accent". `interaction.active` is the color of
/// what is on, live or the primary action. It is also what `libmidgard` gives
/// iced as the primary color. Apps are windows, so it is the window's.
fn accent(theme: &Theme) -> Rgb {
    let ground = theme.ground(Chrome::Window);
    // The portal has no alpha.
    let color = ground.interaction.active.over(ground.surface.base);
    [color.r, color.g, color.b].map(|channel| f64::from(channel) / 255.0)
}

/// Like [`Selection::read`], but it also says when the file is not to be
/// believed yet. The default selection comes with an error.
fn read_selection(env: &Env) -> (Selection, Option<String>, Option<Duration>) {
    let Some(path) = env.selection_files().into_iter().find(|p| p.is_file()) else {
        return (Selection::default(), None, None);
    };
    let text = std::fs::read_to_string(&path);
    let empty = text.as_ref().is_ok_and(String::is_empty);
    let read = match text {
        Ok(text) => Selection::from_toml_str(&text).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let age = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        // A time in the future says nothing.
        .and_then(|time| time.elapsed().ok());
    let again = match age {
        Some(age) if (empty || read.is_err()) && age < HALF_SAVED => Some(HALF_SAVED - age),
        _ => None,
    };
    match read {
        Ok(selection) => (selection, None, again),
        Err(e) => (
            Selection::default(),
            Some(format!("{}: {e}", path.display())),
            again,
        ),
    }
}

/// `theme.toml` everywhere it is looked for, and for the selected theme and
/// each theme it extends, every place up to the one it is found in.
fn files(env: &Env, catalog: &Catalog, theme: &str) -> Vec<PathBuf> {
    let mut files = env.selection_files();
    let mut seen = HashSet::new();
    let mut next = Some(theme.to_string());
    while let Some(id) = next.take() {
        let found = catalog.path(&id);
        let builtin = found.is_none() && catalog.contains(&id);
        if builtin || !seen.insert(id.clone()) {
            break;
        }
        for dir in env.theme_dirs() {
            let file = dir.join(format!("{id}.toml"));
            let last = found == Some(file.as_path());
            files.push(file);
            if last {
                break;
            }
        }
        next = catalog.extends(&id);
    }
    // A relative config folder has no folder above it to wait in.
    files
        .into_iter()
        .map(|file| std::path::absolute(&file).unwrap_or(file))
        .collect()
}

/// Place the watches, then read. The order matters: a change made after the
/// watches are placed gives an event, and one made before is in what is read.
/// The files to watch depend on what the files say, hence the loop.
fn arm_and_look(env: &Env, folders: &mut Option<Folders>, files: &mut Vec<PathBuf>) -> Look {
    loop {
        if let Some(folders) = folders
            && let Some((folder, error)) = folders.arm(files)
        {
            debug!(folder = %folder.display(), %error, "vordr: cannot watch a theme folder");
        }
        let look = look(env);
        if look.files == *files {
            return look;
        }
        files.clone_from(&look.files);
    }
}

/// Send the theme once, and again after each change that matters. Returns
/// when the files cannot be followed (after a warning), or when nobody
/// listens any more. The first theme is sent in every case.
///
/// A theme that cannot be loaded gives one warning. The last good one then
/// stays in force, as in Midgard's own apps; at the start it is the fallback
/// that they take too.
pub async fn follow(env: Env, out: mpsc::Sender<Event>) {
    if let Err(error) = try_follow(env, &out).await {
        warn!(
            %error,
            "vordr: cannot follow the theme files — other toolkits keep the current colors \
             until the next login"
        );
    }
}

async fn try_follow(env: Env, out: &mpsc::Sender<Event>) -> io::Result<()> {
    let (mut inotify, mut folders, mut broken) = match Inotify::init() {
        Ok(inotify) => {
            let folders = Folders::new(&inotify);
            match AsyncFd::with_interest(inotify, Interest::READABLE) {
                Ok(inotify) => (Some(inotify), Some(folders), None),
                Err(e) => (None, None, Some(e)),
            }
        }
        Err(e) => (None, None, Some(e)),
    };
    let mut files = Vec::new();
    let mut sent: Option<Themed> = None;
    let mut last_error: Option<String> = None;
    let mut doubt: Option<Instant> = None;
    loop {
        // The values move into the blocking task and come back out of it: the
        // task may outlive this function, so it cannot borrow them.
        let look;
        let env = env.clone();
        (look, folders, files) = tokio::task::spawn_blocking(move || {
            let look = arm_and_look(&env, &mut folders, &mut files);
            (look, folders, files)
        })
        .await
        .map_err(io::Error::other)?;

        if let Some(wait) = look.again
            && doubt.get_or_insert_with(Instant::now).elapsed() < HALF_SAVED_LIMIT
        {
            tokio::time::sleep(wait).await;
            continue;
        }
        doubt = None;

        if let Some(error) = &look.error
            && last_error.as_ref() != Some(error)
        {
            warn!(
                %error,
                "vordr: the Midgard theme cannot be loaded — other toolkits keep the last \
                 good one, or get the default"
            );
        }
        let usable = look.error.is_none() || sent.is_none();
        last_error = look.error;
        if usable && sent != Some(look.themed) {
            sent = Some(look.themed);
            if out.send(Event::Theme(look.themed)).await.is_err() {
                return Ok(());
            }
        }

        if let Some(error) = broken.take() {
            return Err(error);
        }
        let (Some(inotify), Some(folders)) = (&mut inotify, &folders) else {
            return Ok(());
        };
        while !concerned(inotify, folders).await? {}
        tokio::time::sleep(DEBOUNCE).await;
        drain(inotify.get_mut())?;
    }
}

/// Room for many events: one is 16 bytes and a file name.
const BUFFER: usize = 4096;

/// Wait for events, and say whether any was about the files.
async fn concerned(inotify: &mut AsyncFd<Inotify>, folders: &Folders) -> io::Result<bool> {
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
fn drain(inotify: &mut Inotify) -> io::Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A folder of its own for one test, deleted at the end.
    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("vordr-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Home(dir)
        }

        fn env(&self) -> Env {
            Env {
                midgard_config_dir: Some(self.0.join("midgard").into()),
                xdg_config_dirs: Some(self.0.join("etc").into()),
                xdg_data_home: Some(self.0.join("data").into()),
                xdg_data_dirs: Some(self.0.join("share").into()),
                ..Env::default()
            }
        }

        fn write(&self, file: &str, text: &str) {
            let file = self.0.join("midgard").join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }

        /// Make `file` look like one that was saved long ago.
        fn age(&self, file: &str) {
            let long_ago = std::time::SystemTime::now() - Duration::from_secs(60);
            std::fs::File::options()
                .write(true)
                .open(self.0.join("midgard").join(file))
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn rgb(hex: &str) -> Rgb {
        let color = midgard_theme::Color::parse_hex(hex).unwrap();
        [color.r, color.g, color.b].map(|c| f64::from(c) / 255.0)
    }

    const TERRACOTTA: &str = "@terracotta";

    #[test]
    fn no_file_gives_the_default_theme_in_auto() {
        let home = Home::new("theme-none");
        let look = look(&home.env());
        assert_eq!(look.themed.mode, Preference::Auto);
        assert_eq!(look.error, None);
        assert_eq!(look.again, None);
        let index = |mode| accent(&Theme::index(mode));
        assert_eq!(look.themed.light_accent, index(Mode::Light));
        assert_eq!(look.themed.dark_accent, index(Mode::Dark));
        assert_ne!(look.themed.light_accent, look.themed.dark_accent);
    }

    #[test]
    fn the_accent_is_the_active_color_of_the_selected_theme() {
        let home = Home::new("theme-accent");
        home.write("theme.toml", "theme = \"classic\"\nmode = \"dark\"\n");
        let classic = look(&home.env());
        assert_eq!(classic.themed.mode, Preference::Fixed(Mode::Dark));
        // The color that classic.toml names in every ground.
        let line = midgard_theme::CLASSIC_TOML
            .lines()
            .find(|l| l.starts_with(&TERRACOTTA[1..]))
            .unwrap();
        let hex = line.split('"').nth(1).unwrap();
        assert_eq!(classic.themed.dark_accent, rgb(hex));
        assert_eq!(classic.themed.light_accent, rgb(hex));
    }

    #[test]
    fn a_missing_theme_gives_the_fallback_and_an_error_that_names_it() {
        let home = Home::new("theme-missing");
        home.write("theme.toml", "theme = \"gone\"\nmode = \"dark\"\n");
        let look = look(&home.env());
        assert_eq!(look.themed.mode, Preference::Fixed(Mode::Dark));
        assert_eq!(look.themed.dark_accent, accent(&Theme::index(Mode::Dark)));
        assert!(look.error.unwrap().contains("gone"));
    }

    #[test]
    fn an_empty_or_broken_file_is_believed_only_when_it_is_not_new() {
        let home = Home::new("theme-half");
        for text in ["", "mode = \"da"] {
            home.write("theme.toml", text);
            assert!(look(&home.env()).again.is_some(), "{text:?} is new");
            home.age("theme.toml");
            assert_eq!(look(&home.env()).again, None, "{text:?} is old");
        }
        home.write("theme.toml", "mode = \"dark\"\n");
        assert_eq!(look(&home.env()).again, None);
    }

    #[test]
    fn the_selected_theme_and_its_parent_are_followed() {
        let home = Home::new("theme-files");
        home.write("theme.toml", "theme = \"mine\"\n");
        home.write(
            "themes/mine.toml",
            "schema = 2\nid = \"mine\"\nextends = \"base\"\nname = \"Mine\"\n",
        );
        let look = look(&home.env());
        let names: Vec<&Path> = look
            .files
            .iter()
            .map(|f| f.strip_prefix(&home.0).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "midgard/theme.toml",
                "etc/midgard/theme.toml",
                "midgard/themes/mine.toml",
                // Not there yet, so every place it may appear in.
                "midgard/themes/base.toml",
                "data/midgard/themes/base.toml",
                "share/midgard/themes/base.toml",
            ]
            .map(Path::new)
        );
    }

    /// Real files and inotify, no bus.
    #[tokio::test]
    async fn changes_are_followed_from_before_the_folder_exists() {
        let home = Home::new("theme-follow");
        let (tx, mut rx) = mpsc::channel(8);
        let following = tokio::spawn(follow(home.env(), tx));
        let mut next = async || {
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv());
            match event.await {
                Ok(Some(Event::Theme(themed))) => themed,
                other => panic!("no theme: {other:?}"),
            }
        };
        assert_eq!(next().await.mode, Preference::Auto);

        home.write("theme.toml", "mode = \"dark\"\n");
        assert_eq!(next().await.mode, Preference::Fixed(Mode::Dark));

        // Two in quick succession: the last one counts.
        home.write("theme.toml", "mode = \"light\"\n");
        home.write("theme.toml", "theme = \"classic\"\nmode = \"auto\"\n");
        // (On a slow machine the first one may show in between.)
        let classic = loop {
            let themed = next().await;
            if themed.mode == Preference::Auto {
                break themed;
            }
        };
        assert_eq!(classic.dark_accent, accent(&Theme::classic(Mode::Dark)));

        // A broken file changes nothing. The next good one does.
        home.write("theme.toml", "mode = \"blue\"\n");
        tokio::time::sleep(DEBOUNCE * 3).await;
        home.write("theme.toml", "mode = \"light\"\n");
        assert_eq!(next().await.mode, Preference::Fixed(Mode::Light));
        following.abort();
    }

    #[tokio::test]
    async fn a_broken_file_at_the_start_gives_the_default_theme() {
        let home = Home::new("theme-broken-start");
        home.write("theme.toml", "mode = \"blue\"\n");
        home.age("theme.toml");
        let (tx, mut rx) = mpsc::channel(8);
        let following = tokio::spawn(follow(home.env(), tx));
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        assert!(matches!(first, Some(Event::Theme(t)) if t.mode == Preference::Auto));
        following.abort();
    }
}
