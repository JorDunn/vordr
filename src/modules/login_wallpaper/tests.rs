use std::cell::Cell;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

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

    fn keeper(&self, converter: &Fake) -> Keeper<Fake, System> {
        let record = self.0.join("state/record");
        Keeper::new(
            Shelf::at(&self.shelf()),
            Some(record),
            converter.clone(),
            System,
        )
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

impl<D: Disk> Keeper<Fake, D> {
    /// One round of `serve`, without waiting for a change.
    async fn bring_once(&mut self, image: &Path) -> Result<(), String> {
        self.bring(image, &mut Changes::of(image)).await
    }
}

/// Runs `serve` until it waits for a change.
async fn serve(keeper: &mut Keeper<Fake, System>, wish: &Wish) {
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
    keeper.bring_once(&image).await.unwrap_err();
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
    scratch.keeper(&fake).bring_once(&image).await.unwrap();

    // Another start, with only the note to go by.
    scratch.keeper(&fake).bring_once(&image).await.unwrap();
    assert_eq!(fake.runs.get(), 1);

    // The copy was replaced or removed by somebody else.
    std::fs::remove_file(scratch.shelf().join("wallpaper")).unwrap();
    scratch.keeper(&fake).bring_once(&image).await.unwrap();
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

    let (brought, ()) = tokio::join!(keeper.bring_once(&image), async {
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

    let (brought, ()) = tokio::join!(keeper.bring_once(&image), async {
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
    keeper.bring_once(&good).await.unwrap();

    // New content that is no use.
    scratch.image("good", "bad");
    let why = keeper.bring_once(&good).await.unwrap_err();
    assert!(why.contains("keeps the last copy"), "{why}");
    assert_eq!(scratch.copy().as_deref(), Some("good"));

    let why = keeper.bring_once(&bad).await.unwrap_err();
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
        .bring_once(&missing)
        .await
        .unwrap_err();

    assert_eq!(scratch.copy(), None);
}

#[tokio::test(start_paused = true)]
async fn a_copy_that_cannot_be_removed_gives_a_warning_and_is_tried_again() {
    let scratch = Scratch::new("stuck");
    let image = scratch.image("a", "a");
    let mut keeper = scratch.keeper(&Fake::default());
    keeper.bring_once(&image).await.unwrap();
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

/// Follows `settings` with `keeper` for as long as `script` takes.
async fn follow_during(settings: &Settings, keeper: Keeper<Fake, impl Disk>, script: impl Future) {
    tokio::select! {
        () = run(settings.subscribe(), keeper) => panic!("it ended by itself"),
        _ = script => {}
    }
}

fn sharing(image: &Path) -> Read<Wallpaper> {
    let mut settings = Wallpaper::default();
    settings.login_screen_path = Some(image.to_path_buf());
    Read::Good(settings)
}

#[tokio::test(start_paused = true)]
async fn the_copy_of_another_image_goes_in_time_although_the_new_one_keeps_changing() {
    let scratch = Scratch::new("restless");
    let old = scratch.image("old", "old");
    let new = scratch.image("new", "1");
    let fake = Fake::default();
    let mut keeper = scratch.keeper(&fake);
    keeper.bring_once(&old).await.unwrap();
    let (log, _guard) = Log::capture();

    let settings = Settings::new(sharing(&new));
    follow_during(&settings, keeper, async {
        let mut file = File::options().append(true).open(&new).unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            sleep(QUIET * 6 / 10).await;
            file.write_all(b"1").unwrap();
            if start.elapsed() < Duration::from_secs(9) {
                assert_eq!(scratch.copy().as_deref(), Some("old"));
            } else if start.elapsed() > Duration::from_secs(11) {
                assert_eq!(scratch.names(), 0, "after {:?}", start.elapsed());
            }
        }
        assert_eq!(fake.runs.get(), 1);
        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("not ready"), "{warnings:#?}");

        // It holds still at last.
        sleep(Duration::from_secs(5)).await;
        assert!(scratch.copy().unwrap().starts_with("11"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn more_changes_of_the_settings_give_the_old_copy_no_more_time() {
    let scratch = Scratch::new("undecided");
    let old = scratch.image("old", "old");
    let images = [scratch.image("b", "b"), scratch.image("c", "c")];
    let mut keeper = scratch.keeper(&Fake {
        time: Duration::from_secs(5),
        ..Fake::default()
    });
    keeper.bring_once(&old).await.unwrap();

    let settings = Settings::new(sharing(&images[0]));
    follow_during(&settings, keeper, async {
        for image in images.iter().cycle().take(6) {
            settings.send_replace(sharing(image));
            sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(scratch.copy(), None);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn each_copy_gets_its_own_time_when_the_image_changes_twice() {
    let scratch = Scratch::new("twice");
    let [a, b, c] = ["a", "b", "c"].map(|name| scratch.image(name, name));
    let mut keeper = scratch.keeper(&Fake {
        time: Duration::from_secs(5),
        ..Fake::default()
    });
    keeper.bring_once(&a).await.unwrap();
    let (log, _guard) = Log::capture();

    let settings = Settings::new(sharing(&b));
    follow_during(&settings, keeper, async {
        sleep(OLD_COPY_STAYS * 2).await;
        assert_eq!(scratch.copy().as_deref(), Some("b"));

        settings.send_replace(sharing(&c));
        sleep(Duration::from_secs(4)).await;
        assert_eq!(scratch.copy().as_deref(), Some("b"), "c is not ready yet");
        sleep(Duration::from_secs(4)).await;
        assert_eq!(scratch.copy().as_deref(), Some("c"));
    })
    .await;
    assert_eq!(log.warnings(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_copy_that_was_wanted_again_gets_its_full_time() {
    let scratch = Scratch::new("back");
    let [a, b] = ["a", "b"].map(|name| scratch.image(name, name));
    let mut keeper = scratch.keeper(&Fake {
        time: Duration::from_secs(5),
        ..Fake::default()
    });
    keeper.bring_once(&a).await.unwrap();
    let (log, _guard) = Log::capture();

    let settings = Settings::new(sharing(&b));
    follow_during(&settings, keeper, async {
        for image in [&a, &b] {
            sleep(Duration::from_secs(4)).await;
            settings.send_replace(sharing(image));
            sleep(OLD_COPY_STAYS).await;
        }
        assert_eq!(scratch.copy().as_deref(), Some("b"));
    })
    .await;
    assert_eq!(log.warnings(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn an_old_copy_that_could_not_be_deleted_in_time_is_tried_again() {
    let scratch = Scratch::new("retry");
    let old = scratch.image("old", "old");
    let new = scratch.image("new", "new");
    let mut keeper = scratch.keeper(&Fake {
        time: Duration::from_secs(100),
        ..Fake::default()
    });
    keeper.bring_once(&old).await.unwrap();
    let (log, _guard) = Log::capture();

    let settings = Settings::new(sharing(&new));
    follow_during(&settings, keeper, async {
        // The new copy has been started by then.
        sleep(Duration::from_secs(5)).await;
        scratch.set_mode(0o500);
        if File::create(scratch.shelf().join("probe")).is_ok() {
            return; // Root may do everything, so there is nothing to test.
        }
        sleep(OLD_COPY_STAYS * 3).await;
        assert_eq!(scratch.copy().as_deref(), Some("old"));
        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("tried again"), "{warnings:#?}");

        scratch.set_mode(0o700);
        sleep(OLD_COPY_STAYS).await;
        assert_eq!(scratch.copy(), None);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_slow_new_image_still_arrives_after_the_old_copy_has_gone() {
    let scratch = Scratch::new("slow");
    let old = scratch.image("old", "old");
    let new = scratch.image("new", "new");
    let mut keeper = scratch.keeper(&Fake {
        time: Duration::from_secs(20),
        ..Fake::default()
    });
    keeper.bring_once(&old).await.unwrap();

    let settings = Settings::new(sharing(&new));
    follow_during(&settings, keeper, async {
        sleep(Duration::from_secs(15)).await;
        assert_eq!(scratch.copy(), None);
        sleep(Duration::from_secs(10)).await;
        assert_eq!(scratch.copy().as_deref(), Some("new"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_leftover_that_cannot_be_deleted_does_not_keep_the_copy_on_show() {
    let scratch = Scratch::new("leftover");
    std::fs::write(scratch.shelf().join("wallpaper"), "old").unwrap();
    // A folder is not deleted like a file. Files on both sides of it by name.
    std::fs::create_dir(scratch.shelf().join(".wallpaper.5")).unwrap();
    for name in [".wallpaper.1", ".wallpaper.9"] {
        std::fs::write(scratch.shelf().join(name), "half").unwrap();
    }
    let (log, _guard) = Log::capture();

    serve(&mut scratch.keeper(&Fake::default()), &Wish::Nothing).await;

    assert_eq!(scratch.copy(), None);
    assert_eq!(scratch.names(), 1, "only the folder is left");
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(warnings[0].contains("unfinished"), "{warnings:#?}");
    assert!(!warnings[0].contains("still shows"), "{warnings:#?}");
}

#[tokio::test(start_paused = true)]
async fn an_unfinished_file_goes_at_the_next_start_whatever_the_settings_say() {
    let scratch = Scratch::new("unfinished");
    let image = scratch.image("a", "a");
    let fake = Fake::default();
    scratch.keeper(&fake).bring_once(&image).await.unwrap();

    for settings in [sharing(&image), Read::Unread] {
        std::fs::write(scratch.shelf().join(".wallpaper.77"), "half").unwrap();
        follow_during(&Settings::new(settings), scratch.keeper(&fake), async {
            sleep(Duration::from_secs(5)).await;
        })
        .await;
        assert_eq!(scratch.names(), 1);
        assert_eq!(scratch.copy().as_deref(), Some("a"));
    }
    assert_eq!(fake.runs.get(), 1, "it was up to date");
}

#[tokio::test(start_paused = true)]
async fn nothing_is_deleted_through_a_link_in_place_of_the_folder() {
    let scratch = Scratch::new("through");
    let image = scratch.image("a", "a");
    std::fs::write(scratch.shelf().join("wallpaper"), "theirs").unwrap();
    std::fs::write(scratch.shelf().join(".wallpaper.77"), "theirs").unwrap();
    let link = scratch.0.join("link");
    std::os::unix::fs::symlink(scratch.shelf(), &link).unwrap();

    for settings in [Read::Good(Wallpaper::default()), sharing(&image)] {
        let (log, _guard) = Log::capture();
        let mut keeper = scratch.keeper(&Fake::default());
        keeper.shelf = Shelf::at(&link);
        follow_during(&Settings::new(settings), keeper, async {
            sleep(Duration::from_secs(100)).await;
        })
        .await;
        assert_eq!(scratch.names(), 2);
        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("not a folder"), "{warnings:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_image_that_is_the_copy_itself_gives_one_warning_and_no_copying() {
    let scratch = Scratch::new("itself");
    let link = scratch.0.join("link");
    std::os::unix::fs::symlink("shelf/wallpaper", &link).unwrap();

    for image in [scratch.shelf().join("wallpaper"), link] {
        std::fs::write(scratch.shelf().join("wallpaper"), "old").unwrap();
        let (log, _guard) = Log::capture();
        let fake = Fake::default();
        follow_during(
            &Settings::new(sharing(&image)),
            scratch.keeper(&fake),
            async {
                sleep(Duration::from_secs(100)).await;
            },
        )
        .await;
        assert_eq!(fake.runs.get(), 0);
        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("the copy itself"), "{warnings:#?}");
    }
}

/// A disk where each call about an image named "hung" waits for [`answer`].
///
/// [`answer`]: HungDisk::answer
#[derive(Clone, Default)]
struct HungDisk {
    answers: Arc<(Mutex<bool>, Condvar)>,
    hanging: Arc<AtomicUsize>,
}

impl HungDisk {
    fn answer(&self) {
        *self.answers.0.lock().unwrap() = true;
        self.answers.1.notify_all();
    }

    async fn wait_for_calls(&self, count: usize) {
        let start = std::time::Instant::now();
        while self.hanging.load(Ordering::SeqCst) < count {
            assert!(start.elapsed() < Duration::from_secs(10), "no call came");
            tokio::task::yield_now().await;
        }
    }
}

impl Disk for HungDisk {
    fn call<T>(&self, image: &Path, call: impl FnOnce(&Path) -> T) -> T {
        if image.ends_with("hung") {
            self.hanging.fetch_add(1, Ordering::SeqCst);
            // Not for ever, so that a mistake makes a test fail, not hang.
            let most = Duration::from_secs(20);
            let answers = self.answers.0.lock().unwrap();
            let waited = self
                .answers
                .1
                .wait_timeout_while(answers, most, |yes| !*yes);
            drop(waited.unwrap());
            self.hanging.fetch_sub(1, Ordering::SeqCst);
        }
        call(image)
    }
}

/// Lets go of the threads when the test ends, also when it fails: the runtime
/// waits for them.
struct AnswerAtEnd(HungDisk);

impl Drop for AnswerAtEnd {
    fn drop(&mut self) {
        self.0.answer();
    }
}

/// With an old copy, and a disk that hangs for the image "hung".
async fn hung_keeper(scratch: &Scratch, fake: &Fake) -> (Keeper<Fake, HungDisk>, AnswerAtEnd) {
    let old = scratch.image("old", "old");
    scratch.image("hung", "hung");
    scratch.keeper(fake).bring_once(&old).await.unwrap();
    let disk = HungDisk::default();
    let shelf = Shelf::at(&scratch.shelf());
    let record = Some(scratch.0.join("state/record"));
    let keeper = Keeper::new(shelf, record, fake.clone(), disk.clone());
    (keeper, AnswerAtEnd(disk))
}

/// On the real clock, which the module must not stop.
#[tokio::test]
async fn sharing_can_be_turned_off_while_the_disk_of_the_image_hangs() {
    let scratch = Scratch::new("hung-off");
    let (keeper, disk) = hung_keeper(&scratch, &Fake::default()).await;

    let settings = Settings::new(sharing(&scratch.0.join("hung")));
    follow_during(&settings, keeper, async {
        disk.0.wait_for_calls(1).await;
        assert_eq!(scratch.copy().as_deref(), Some("old"));

        settings.send_replace(Read::Good(Wallpaper::default()));
        sleep(Duration::from_secs(1)).await;
        assert_eq!(disk.0.hanging.load(Ordering::SeqCst), 1);
        assert_eq!(scratch.names(), 0);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_old_copy_goes_in_time_while_the_disk_of_the_new_image_hangs() {
    let scratch = Scratch::new("hung-old");
    let (keeper, disk) = hung_keeper(&scratch, &Fake::default()).await;

    let settings = Settings::new(sharing(&scratch.0.join("hung")));
    follow_during(&settings, keeper, async {
        disk.0.wait_for_calls(1).await;
        // The clock does not go on by itself while a call hangs.
        tokio::time::advance(OLD_COPY_STAYS - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(scratch.copy().as_deref(), Some("old"));
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(scratch.copy(), None);

        // The mount is back.
        disk.0.answer();
        sleep(Duration::from_secs(5)).await;
        assert_eq!(scratch.copy().as_deref(), Some("hung"));
    })
    .await;
}

#[tokio::test]
async fn changes_of_the_settings_do_not_add_hanging_threads_without_limit() {
    let scratch = Scratch::new("hung-many");
    let (keeper, disk) = hung_keeper(&scratch, &Fake::default()).await;
    let good = scratch.image("good", "good");

    let settings = Settings::new(Read::Unread);
    follow_during(&settings, keeper, async {
        for change in 1..=3 * disk::MOST_CALLS {
            settings.send_replace(sharing(&scratch.0.join("hung")));
            disk.0.wait_for_calls(change.min(disk::MOST_CALLS)).await;
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(disk.0.hanging.load(Ordering::SeqCst), disk::MOST_CALLS);

        // Another image has to wait too, and gets its turn when the mount is back.
        settings.send_replace(sharing(&good));
        disk.0.answer();
        sleep(QUIET * 3).await;
        assert_eq!(scratch.copy().as_deref(), Some("good"));
    })
    .await;
}

/// The greeter could not read such a copy.
#[test]
fn a_copy_without_the_group_of_the_folder_is_not_put_in_place() {
    let scratch = Scratch::new("group");
    let own = rustix::process::getegid().as_raw();
    // Without the setgid bit, a new file gets the group of the process. Root may
    // give the folder any group, others only one that they are in.
    let other = if rustix::process::geteuid().is_root() {
        Some(own + 1)
    } else {
        let groups = rustix::process::getgroups().unwrap();
        groups
            .iter()
            .map(|group| group.as_raw())
            .find(|group| *group != own)
    };
    let Some(other) = other else {
        // Not `eprintln!`, which the test runner hides when a test passes.
        let note = "NOT TESTED, this user is in one group only: the group of the copy";
        writeln!(std::io::stderr(), "{note}").unwrap();
        return;
    };
    std::os::unix::fs::chown(scratch.shelf(), None, Some(other)).unwrap();

    let part = Shelf::at(&scratch.shelf()).part().unwrap();
    part.file().set_len(1).unwrap();
    let why = part.put().unwrap_err().to_string();

    assert!(why.contains("does not pass its group on"), "{why}");
    assert_eq!(scratch.names(), 0);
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
