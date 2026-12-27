use std::cell::Cell;
use std::fs;
use std::os::unix::fs::MetadataExt;

use midgard_config::Config;
use midgard_config::niri::{Input, KeyBindings, Layout, MAIN_FILE};

use super::super::render::MARK;
use super::*;
use crate::modules::logged::Log;

struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Folder {
        let folder =
            std::env::temp_dir().join(format!("vordr-write-{}-{test}", std::process::id()));
        fs::remove_dir_all(&folder).ok();
        fs::create_dir_all(&folder).unwrap();
        Folder(folder)
    }

    fn target(&self) -> Target {
        Target::new(&self.0, MAIN_FILE)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap()
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// Refuses a file that holds one of `bad`, or both of `clash`.
#[derive(Default)]
struct Fake {
    bad: Vec<&'static str>,
    clash: Option<(&'static str, &'static str)>,
    /// Says this instead of an answer.
    broken: Option<&'static str>,
    hangs: bool,
    asked: Cell<usize>,
}

impl Niri for Fake {
    async fn accepts(&self, file: &Path) -> Result<bool, String> {
        self.asked.set(self.asked.get() + 1);
        if self.hangs {
            std::future::pending::<()>().await;
        }
        if let Some(reason) = self.broken {
            return Err(reason.into());
        }
        let text = fs::read_to_string(file).unwrap();
        let bad = self.bad.iter().any(|bad| text.contains(bad));
        let clash = self
            .clash
            .is_some_and(|(a, b)| text.contains(a) && text.contains(b));
        Ok(!bad && !clash)
    }
}

/// Bindings `F1` and so on, and a gap of `gaps`.
fn document(gaps: u32, bindings: u32) -> Document {
    let folder = Folder::new(&format!(
        "config-{gaps}-{bindings}-{:?}",
        std::thread::current().id()
    ));
    let mut text = format!("layout.gaps = {gaps}\n[key-bindings]\n");
    for n in 1..=bindings {
        text += &format!("F{n:02} = {{ action = \"quit\" }}\n");
    }
    fs::write(folder.path("config.toml"), text).unwrap();
    let bindings = Config::in_dir(&folder.0).load::<KeyBindings>(KeyBindings::TABLE);
    let layout = Config::in_dir(&folder.0).load::<Layout>(Layout::TABLE);
    Document::main(
        &Input::default(),
        &layout.settings,
        &bindings.settings,
        "overview {\n}\n",
    )
}

#[tokio::test]
async fn the_file_is_written_and_nothing_else_is_left_behind() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("written");
    fs::write(folder.path("config.kdl"), "mine").unwrap();

    folder
        .target()
        .update(document(3, 1), &Fake::default())
        .await;

    assert_eq!(folder.names(), ["config.kdl", MAIN_FILE]);
    assert_eq!(folder.read(MAIN_FILE), document(3, 1).text(&[0, 1]));
    assert_eq!(folder.read("config.kdl"), "mine");
    assert_eq!(log.warnings(), [""; 0]);
}

#[tokio::test]
async fn the_niri_folder_is_made_when_it_is_missing() {
    let folder = Folder::new("no-folder");
    let mut target = Target::new(&folder.path("a/niri"), MAIN_FILE);
    target.update(document(3, 0), &Fake::default()).await;
    assert!(folder.read("a/niri/midgard.kdl").contains("gaps 3.0"));
}

#[tokio::test]
async fn the_file_is_replaced_only_when_its_content_changes() {
    let folder = Folder::new("unchanged");
    folder
        .target()
        .update(document(3, 0), &Fake::default())
        .await;
    let inode = || fs::metadata(folder.path(MAIN_FILE)).unwrap().ino();
    let first = inode();

    // As after a restart of the daemon.
    folder
        .target()
        .update(document(3, 0), &Fake::default())
        .await;
    assert_eq!(inode(), first);

    // By rename: an open file still has the old content.
    let old = fs::File::open(folder.path(MAIN_FILE)).unwrap();
    folder
        .target()
        .update(document(4, 0), &Fake::default())
        .await;
    assert_ne!(inode(), first);
    assert!(std::io::read_to_string(old).unwrap().contains("gaps 3.0"));
    assert!(folder.read(MAIN_FILE).contains("gaps 4.0"));
    assert_eq!(folder.names(), [MAIN_FILE]);
}

#[tokio::test]
async fn an_unchanged_document_is_not_validated_again() {
    let folder = Folder::new("asked");
    let niri = Fake::default();
    let mut target = folder.target();
    target.update(document(3, 0), &niri).await;
    let asked = niri.asked.get();
    target.update(document(3, 0), &niri).await;
    assert_eq!(niri.asked.get(), asked);
}

#[tokio::test]
async fn each_refused_setting_is_left_out_with_one_warning_that_names_it() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("refused");
    let niri = Fake {
        bad: vec!["F03", "F17"],
        ..Fake::default()
    };
    let mut target = folder.target();

    target.update(document(3, 20), &niri).await;

    let text = folder.read(MAIN_FILE);
    let written = (1..=20).filter(|n| text.contains(&format!("F{n:02}")));
    assert_eq!(written.count(), 18, "{text}");
    assert!(text.contains("gaps 3.0"));
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    assert!(warnings[0].contains("key-bindings.F03"), "{warnings:#?}");
    assert!(warnings[1].contains("key-bindings.F17"), "{warnings:#?}");

    // Another change does not repeat them.
    target.update(document(4, 20), &niri).await;
    assert!(folder.read(MAIN_FILE).contains("gaps 4.0"));
    assert_eq!(log.warnings().len(), 2);
}

/// Two names for one key, for example. Each is fine alone.
#[tokio::test]
async fn of_two_settings_that_clash_the_later_one_is_left_out() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("clash");
    let niri = Fake {
        clash: Some(("F02", "F05")),
        ..Fake::default()
    };
    folder.target().update(document(3, 6), &niri).await;
    let text = folder.read(MAIN_FILE);
    assert!(text.contains("F02") && !text.contains("F05"), "{text}");
    assert!(text.contains("F06"), "{text}");
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(warnings[0].contains("key-bindings.F05"), "{warnings:#?}");
}

#[tokio::test]
async fn without_an_answer_from_niri_the_last_file_stays() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("no-answer");
    let mut target = folder.target();
    target.update(document(3, 0), &Fake::default()).await;
    let broken = Fake {
        broken: Some("fake: not installed"),
        ..Fake::default()
    };

    target.update(document(4, 0), &broken).await;
    target.update(document(5, 0), &broken).await;

    assert!(folder.read(MAIN_FILE).contains("gaps 3.0"));
    assert_eq!(folder.names(), [MAIN_FILE]);
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(warnings[0].contains("fake: not installed"), "{warnings:#?}");

    // The same document is tried again, because the last try failed.
    target.update(document(5, 0), &Fake::default()).await;
    assert!(folder.read(MAIN_FILE).contains("gaps 5.0"));
}

/// Then a setting is not the cause, and naming each of them would be wrong.
#[tokio::test]
async fn when_niri_refuses_even_the_look_the_last_file_stays() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("bad-look");
    let niri = Fake {
        bad: vec!["overview"],
        ..Fake::default()
    };
    folder.target().update(document(3, 9), &niri).await;
    assert_eq!(folder.names(), [""; 0]);
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(!warnings[0].contains("key-bindings"), "{warnings:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_niri_that_hangs_is_given_up() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("hangs");
    let niri = Fake {
        hangs: true,
        ..Fake::default()
    };
    folder.target().update(document(3, 0), &niri).await;
    assert_eq!(folder.names(), [""; 0]);
    assert_eq!(log.warnings().len(), 1);
}

const EXPORTED: &str = "// The niri look of the Midgard theme \"index\" in dark mode.\n";

#[tokio::test]
async fn a_file_that_midgard_did_not_write_gets_a_backup_once() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("backup");
    fs::write(folder.path(MAIN_FILE), EXPORTED).unwrap();
    let mut target = folder.target();

    target.update(document(3, 0), &Fake::default()).await;
    target.update(document(4, 0), &Fake::default()).await;

    assert_eq!(folder.names(), [MAIN_FILE, "midgard.kdl.bak"]);
    assert_eq!(folder.read("midgard.kdl.bak"), EXPORTED);
    assert!(folder.read(MAIN_FILE).starts_with(MARK));
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    for name in [MAIN_FILE, "midgard.kdl.bak"] {
        let path = folder.path(name).display().to_string();
        assert!(warnings[0].contains(&path), "{warnings:#?}");
    }
}

#[tokio::test]
async fn an_existing_backup_is_never_overwritten() {
    let folder = Folder::new("backups");
    fs::write(folder.path("midgard.kdl.bak"), "first").unwrap();
    // Taken too, though it leads nowhere.
    std::os::unix::fs::symlink("nowhere", folder.path("midgard.kdl.bak.1")).unwrap();
    fs::write(folder.path(MAIN_FILE), EXPORTED).unwrap();

    folder
        .target()
        .update(document(3, 0), &Fake::default())
        .await;

    assert_eq!(folder.read("midgard.kdl.bak"), "first");
    assert!(folder.path("midgard.kdl.bak.1").is_symlink());
    assert_eq!(folder.read("midgard.kdl.bak.2"), EXPORTED);
}

#[tokio::test]
async fn a_foreign_file_stays_in_place_while_there_is_nothing_valid_to_write() {
    let folder = Folder::new("foreign-stays");
    fs::write(folder.path(MAIN_FILE), EXPORTED).unwrap();
    let broken = Fake {
        broken: Some("fake"),
        ..Fake::default()
    };
    folder.target().update(document(3, 0), &broken).await;
    assert_eq!(folder.names(), [MAIN_FILE]);
    assert_eq!(folder.read(MAIN_FILE), EXPORTED);
}

/// As dotfile managers make them. What the link leads to is not ours to change.
#[tokio::test]
async fn a_link_is_kept_as_the_backup_and_its_target_is_not_changed() {
    let folder = Folder::new("link");
    fs::create_dir(folder.path("dotfiles")).unwrap();
    fs::write(folder.path("dotfiles/mine.kdl"), EXPORTED).unwrap();
    std::os::unix::fs::symlink("dotfiles/mine.kdl", folder.path(MAIN_FILE)).unwrap();

    folder
        .target()
        .update(document(3, 0), &Fake::default())
        .await;

    assert_eq!(folder.read("dotfiles/mine.kdl"), EXPORTED);
    assert!(folder.path("midgard.kdl.bak").is_symlink());
    assert!(!folder.path(MAIN_FILE).is_symlink());

    // A link that leads nowhere is the user's as well.
    let folder = Folder::new("dead-link");
    std::os::unix::fs::symlink("nowhere", folder.path(MAIN_FILE)).unwrap();
    folder
        .target()
        .update(document(3, 0), &Fake::default())
        .await;
    assert!(folder.path("midgard.kdl.bak").is_symlink());
    assert!(folder.read(MAIN_FILE).starts_with(MARK));
}

/// Midgard never makes a link, so somebody else did, whatever it leads to.
#[tokio::test]
async fn a_link_to_a_file_of_midgard_is_kept_as_the_backup_too() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("link-to-ours");
    let ours = format!("{MARK}\n// from another machine\n");
    fs::create_dir(folder.path("dotfiles")).unwrap();
    fs::write(folder.path("dotfiles/midgard.kdl"), &ours).unwrap();
    std::os::unix::fs::symlink("dotfiles/midgard.kdl", folder.path(MAIN_FILE)).unwrap();

    folder
        .target()
        .update(document(3, 0), &Fake::default())
        .await;

    assert_eq!(folder.read("dotfiles/midgard.kdl"), ours);
    assert!(folder.path("midgard.kdl.bak").is_symlink());
    assert!(!folder.path(MAIN_FILE).is_symlink());
    assert_eq!(log.warnings().len(), 1, "{:#?}", log.warnings());
}

#[tokio::test]
async fn a_folder_in_the_way_gives_one_warning() {
    let (log, _guard) = Log::capture();
    let folder = Folder::new("in-the-way");
    fs::create_dir(folder.path(MAIN_FILE)).unwrap();
    let mut target = folder.target();
    target.update(document(3, 0), &Fake::default()).await;
    target.update(document(4, 0), &Fake::default()).await;
    assert_eq!(folder.names(), [MAIN_FILE]);
    assert_eq!(log.warnings().len(), 1, "{:#?}", log.warnings());
}

#[test]
fn the_folder_is_the_one_that_niri_uses() {
    let found = |vars: &[(&str, &str)]| {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.into()))
            .collect();
        folder(move |name| {
            let found = vars.iter().find(|(known, _)| known == name);
            found.map(|(_, value)| value.clone())
        })
    };
    let ok = |path: &str| Ok(PathBuf::from(path));
    assert_eq!(found(&[("HOME", "/h")]), ok("/h/.config/niri"));
    assert_eq!(
        found(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]),
        ok("/x/niri")
    );
    assert_eq!(
        found(&[("XDG_CONFIG_HOME", "/x"), ("NIRI_CONFIG", "/n/my.kdl")]),
        ok("/n")
    );
    // niri ignores these.
    let ignored = [
        ("HOME", "/h"),
        ("XDG_CONFIG_HOME", "x"),
        ("NIRI_CONFIG", ""),
    ];
    assert_eq!(found(&ignored), ok("/h/.config/niri"));
    // It is relative to a folder that only niri knows.
    assert!(
        found(&[("HOME", "/h"), ("NIRI_CONFIG", "my.kdl")]).is_err_and(|e| e.contains("my.kdl"))
    );
    assert!(found(&[]).is_err());
}

/// With the real niri, where it is installed.
#[tokio::test]
async fn a_key_that_niri_does_not_know_is_refused_by_the_real_niri() {
    let folder = Folder::new("real");
    let (good, bad) = (folder.path("good.kdl"), folder.path("bad.kdl"));
    fs::write(&good, "binds {\n    \"Mod+Q\" { quit; }\n}\n").unwrap();
    fs::write(&bad, "binds {\n    \"Mod+Foo\" { quit; }\n}\n").unwrap();
    match Program.accepts(&good).await {
        Err(reason) if reason.contains("not installed") => {
            eprintln!("niri is not installed: not tried");
        }
        answer => {
            assert_eq!(answer, Ok(true));
            assert_eq!(Program.accepts(&bad).await, Ok(false));
        }
    }
}
