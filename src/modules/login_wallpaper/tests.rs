use std::cell::Cell;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;

use tokio::time::Instant;

use super::*;
use crate::modules::logged::Log;

/// Copies the bytes as they are. "bad" is an image that cannot be read.
#[derive(Clone, Default)]
struct Fake {
    runs: Rc<Cell<usize>>,
    /// How long one takes.
    time: Duration,
}

impl Converter for Fake {
    async fn convert(&self, mut source: File, mut target: File) -> Result<(), String> {
        self.runs.set(self.runs.get() + 1);
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).unwrap();
        target.write_all(&bytes).unwrap();
        sleep(self.time).await;
        if bytes == b"bad" {
            return Err("fake: it is bad".into());
        }
        Ok(())
    }
}

/// A scratch folder, which goes when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(test: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vordr-shelf-{}-{test}", std::process::id()));
        std::fs::remove_dir_all(&path).ok();
        std::fs::create_dir_all(path.join("shelf")).unwrap();
        Scratch(path)
    }

    fn shelf(&self) -> PathBuf {
        self.0.join("shelf")
    }

    fn image(&self, name: &str, content: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn copy(&self) -> Option<String> {
        std::fs::read_to_string(self.shelf().join("wallpaper")).ok()
    }

    fn names(&self) -> usize {
        std::fs::read_dir(self.shelf()).unwrap().count()
    }

    fn keeper(&self, converter: &Fake) -> Keeper<Fake> {
        let record = self.0.join("state/record");
        Keeper::new(Shelf::at(&self.shelf()), Some(record), converter.clone())
    }

    fn set_mode(&self, mode: u32) {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(self.shelf(), mode).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A test that fails may leave it without the right to delete in it.
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(self.shelf(), mode).ok();
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// Runs `serve` until it waits for a change.
async fn serve(keeper: &mut Keeper<Fake>, wish: &Wish) {
    // The clock is a fake one, so this costs no real time.
    let long = Duration::from_secs(600);
    tokio::time::timeout(long, keeper.serve(wish))
        .await
        .expect_err("it never ends by itself");
}

#[test]
fn the_wish_is_what_the_shared_function_says() {
    let mut settings = Wallpaper::default();
    settings.path = Some("/desktop".into());
    let wish = |settings: &Wallpaper| Wish::of(&Read::Good(settings.clone()));

    assert_eq!(wish(&settings), Wish::Nothing);
    settings.use_on_login_screen = true;
    assert_eq!(wish(&settings), Wish::Image("/desktop".into()));
    settings.use_on_login_screen = false;
    settings.login_screen_path = Some("/login".into());
    assert_eq!(wish(&settings), Wish::Image("/login".into()));
    assert_eq!(Wish::of(&Read::Unread), Wish::Unknown);
}

#[tokio::test(start_paused = true)]
async fn a_folder_that_never_comes_gives_one_warning_after_a_minute() {
    let scratch = Scratch::new("no-folder");
    let image = scratch.image("a", "a");
    std::fs::remove_dir(scratch.shelf()).unwrap();
    let mut keeper = scratch.keeper(&Fake::default());
    let (log, _guard) = Log::capture();

    let start = Instant::now();
    keeper.bring(&image).await.unwrap_err();
    assert_eq!(start.elapsed(), Duration::from_secs(60));
    // The settings change twice more.
    serve(&mut keeper, &Wish::Image(image.clone())).await;
    serve(&mut keeper, &Wish::Image(image)).await;

    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(warnings[0].contains("there is no folder"), "{warnings:#?}");
    assert!(!scratch.shelf().exists());
}

#[tokio::test(start_paused = true)]
async fn nothing_to_share_and_no_folder_is_no_problem() {
    let scratch = Scratch::new("nothing");
    std::fs::remove_dir(scratch.shelf()).unwrap();
    let (log, _guard) = Log::capture();

    serve(&mut scratch.keeper(&Fake::default()), &Wish::Nothing).await;

    assert_eq!(log.warnings(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_image_is_converted_once() {
    let scratch = Scratch::new("once");
    let image = scratch.image("a", "a");
    let fake = Fake::default();
    scratch.keeper(&fake).bring(&image).await.unwrap();

    // Another start, with only the note to go by.
    scratch.keeper(&fake).bring(&image).await.unwrap();
    assert_eq!(fake.runs.get(), 1);

    // The copy was replaced or removed by somebody else.
    std::fs::remove_file(scratch.shelf().join("wallpaper")).unwrap();
    scratch.keeper(&fake).bring(&image).await.unwrap();
    assert_eq!(fake.runs.get(), 2);
    assert_eq!(scratch.copy().as_deref(), Some("a"));
}

#[tokio::test(start_paused = true)]
async fn an_image_that_changes_while_it_is_read_is_read_again() {
    let scratch = Scratch::new("changes");
    let image = scratch.image("a", "first");
    let fake = Fake {
        time: Duration::from_secs(5),
        ..Fake::default()
    };
    let mut keeper = scratch.keeper(&fake);

    let (brought, ()) = tokio::join!(keeper.bring(&image), async {
        sleep(QUIET + Duration::from_secs(1)).await;
        assert_eq!(fake.runs.get(), 1);
        scratch.image("a", "the second");
    });

    brought.unwrap();
    assert_eq!(fake.runs.get(), 2);
    assert_eq!(scratch.copy().as_deref(), Some("the second"));
}

#[tokio::test(start_paused = true)]
async fn an_image_that_is_still_written_is_not_read() {
    let scratch = Scratch::new("written");
    let image = scratch.image("a", "1");
    let fake = Fake::default();
    let mut keeper = scratch.keeper(&fake);

    let (brought, ()) = tokio::join!(keeper.bring(&image), async {
        let mut file = File::options().append(true).open(&image).unwrap();
        for _ in 0..10 {
            sleep(QUIET / 2).await;
            file.write_all(b"1").unwrap();
            assert_eq!(fake.runs.get(), 0);
        }
    });

    brought.unwrap();
    assert_eq!(fake.runs.get(), 1);
    assert_eq!(scratch.copy().as_deref(), Some("11111111111"));
}

#[tokio::test(start_paused = true)]
async fn a_change_of_the_settings_drops_an_unfinished_copy() {
    let scratch = Scratch::new("dropped");
    let slow = scratch.image("slow", "slow");
    let keeper = scratch.keeper(&Fake {
        time: Duration::from_secs(50),
        ..Fake::default()
    });
    let mut settings = Wallpaper::default();
    settings.login_screen_path = Some(slow);
    let settings = Settings::new(Read::Good(settings));
    let script = async {
        sleep(Duration::from_secs(10)).await;
        assert_eq!(scratch.names(), 1, "the unfinished file");

        settings.send_replace(Read::Good(Wallpaper::default()));
        sleep(Duration::from_millis(1)).await;
        assert_eq!(scratch.names(), 0);

        sleep(Duration::from_secs(100)).await;
        assert_eq!(scratch.names(), 0);
    };
    tokio::select! {
        () = run(settings.subscribe(), keeper) => panic!("it ended by itself"),
        () = script => {}
    }
}

#[tokio::test(start_paused = true)]
async fn when_the_new_image_fails_only_a_copy_of_the_same_path_stays() {
    let scratch = Scratch::new("stays");
    let good = scratch.image("good", "good");
    let bad = scratch.image("bad", "bad");
    let mut keeper = scratch.keeper(&Fake::default());
    keeper.bring(&good).await.unwrap();

    // New content that is no use.
    scratch.image("good", "bad");
    let why = keeper.bring(&good).await.unwrap_err();
    assert!(why.contains("keeps the last copy"), "{why}");
    assert_eq!(scratch.copy().as_deref(), Some("good"));

    let why = keeper.bring(&bad).await.unwrap_err();
    assert!(why.contains("no image of yours"), "{why}");
    assert_eq!(scratch.names(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_copy_of_unknown_origin_does_not_stay_when_the_image_fails() {
    let scratch = Scratch::new("unknown");
    std::fs::write(scratch.shelf().join("wallpaper"), "whose?").unwrap();
    let missing = scratch.0.join("missing");

    scratch
        .keeper(&Fake::default())
        .bring(&missing)
        .await
        .unwrap_err();

    assert_eq!(scratch.copy(), None);
}

#[tokio::test(start_paused = true)]
async fn a_copy_that_cannot_be_removed_gives_a_warning_and_is_tried_again() {
    let scratch = Scratch::new("stuck");
    let image = scratch.image("a", "a");
    let mut keeper = scratch.keeper(&Fake::default());
    keeper.bring(&image).await.unwrap();
    let (log, _guard) = Log::capture();

    scratch.set_mode(0o500);
    if File::create(scratch.shelf().join("probe")).is_ok() {
        return; // Root may do everything, so there is nothing to test.
    }
    serve(&mut keeper, &Wish::Nothing).await;
    serve(&mut keeper, &Wish::Nothing).await;
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(warnings[0].contains("still shows there"), "{warnings:#?}");

    scratch.set_mode(0o700);
    serve(&mut keeper, &Wish::Nothing).await;
    assert_eq!(scratch.names(), 0);
}

#[tokio::test(start_paused = true)]
async fn unknown_settings_change_nothing() {
    let scratch = Scratch::new("unread");
    std::fs::write(scratch.shelf().join("wallpaper"), "old").unwrap();

    serve(&mut scratch.keeper(&Fake::default()), &Wish::Unknown).await;

    assert_eq!(scratch.copy().as_deref(), Some("old"));
}

#[test]
fn only_a_file_is_opened_and_a_pipe_does_not_block() {
    let scratch = Scratch::new("pipe");
    let pipe = scratch.0.join("pipe");
    let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
    rustix::fs::mknodat(rustix::fs::CWD, &pipe, rustix::fs::FileType::Fifo, mode, 0).unwrap();

    for path in [&pipe, &scratch.0] {
        assert_eq!(open(path).unwrap_err().to_string(), "not a file");
    }
}

#[test]
fn a_link_in_place_of_the_folder_is_refused() {
    let scratch = Scratch::new("link");
    let link = scratch.0.join("link");
    std::os::unix::fs::symlink(scratch.shelf(), &link).unwrap();
    let refused = Shelf::at(&link).exists().unwrap_err();
    assert!(refused.contains("not a folder"), "{refused}");
}

#[test]
fn a_file_over_the_limit_or_without_content_is_not_put_in_place() {
    let scratch = Scratch::new("size");
    let shelf = Shelf::at(&scratch.shelf());
    for size in [0, shelf::MAX_BYTES + 1] {
        let part = shelf.part().unwrap();
        part.file().set_len(size).unwrap();
        part.put().unwrap_err();
        assert_eq!(scratch.names(), 0);
    }
    let part = shelf.part().unwrap();
    part.file().set_len(shelf::MAX_BYTES).unwrap();
    part.put().unwrap();
    assert_eq!(scratch.names(), 1);
}

#[test]
fn the_note_survives_any_path_and_a_damaged_one_is_no_note() {
    let scratch = Scratch::new("note");
    let file = scratch.0.join("state/vordr/note");
    let image = scratch.image("a", "a");
    let seen = Stamp::of(&image).unwrap();
    let record = Record {
        image: std::ffi::OsString::from_vec(b"/a b\n\xFF".to_vec()).into(),
        seen,
        copy: seen,
    };
    assert_eq!(Record::load(&file), None);

    record.save(&file).unwrap();
    assert_eq!(Record::load(&file), Some(record));

    for damaged in [
        "",
        "\n",
        "1 2 3\n/a",
        "2 1 1 1 1 1 1 1 1\n/a",
        "1 -1 1 1 1 1 1 1 1\n/a",
    ] {
        std::fs::write(&file, damaged).unwrap();
        assert_eq!(Record::load(&file), None, "{damaged:?}");
    }
}

#[test]
fn a_panic_in_the_module_gives_one_warning_and_goes_no_further() {
    let (log, _guard) = Log::capture();

    contain(|| panic!("a bad day"));

    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(
        warnings[0].contains("locking are not affected"),
        "{warnings:#?}"
    );
}
