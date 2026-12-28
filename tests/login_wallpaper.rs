//! The copy of the wallpaper for the login screen, with the built daemon.
//!
//! The daemon gets an empty environment in which every folder is a scratch one,
//! and bus addresses that lead nowhere, as in `wallpaper.rs`. A scratch folder
//! also stands in for `/var/lib/midgard-wallpapers`. The long waits are tested
//! in `src/modules/login_wallpaper/`, where the clock is a fake.

use std::io::Cursor;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::{ImageEncoder, ImageFormat, Rgb, RgbImage};
use rustix::process::{Pid, Signal, kill_process};

const PATIENCE: Duration = Duration::from_secs(60);

/// Long enough for the daemon to do something that it should not do.
const QUIET: Duration = Duration::from_secs(4);

const RED: Rgb<u8> = Rgb([200, 20, 20]);
const BLUE: Rgb<u8> = Rgb([20, 20, 200]);

/// The scratch folders of one test. They go when the test ends.
struct Scratch {
    folder: PathBuf,
    daemon: Option<Child>,
}

impl Scratch {
    /// With `red.png` and `blue.png`, and this user's folder for the copy.
    fn new(test: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("vordr-login-{}-{test}", std::process::id()));
        std::fs::remove_dir_all(&folder).ok();
        std::fs::create_dir_all(&folder).expect("temp dir is writable");
        let scratch = Scratch {
            folder,
            daemon: None,
        };
        std::fs::create_dir_all(scratch.shelf()).expect("temp dir is writable");
        scratch.save("red.png", &png(RED));
        scratch.save("blue.png", &png(BLUE));
        scratch
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }

    /// This user's folder in the shared one.
    fn shelf(&self) -> PathBuf {
        let user = rustix::process::getuid().as_raw();
        self.path("shared").join(user.to_string())
    }

    fn copy(&self) -> PathBuf {
        self.shelf().join("wallpaper")
    }

    /// Saves as most editors do: a new file, renamed into place.
    fn save(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.path("part"), bytes).expect("temp dir is writable");
        std::fs::rename(self.path("part"), self.path(name)).expect("same folder");
    }

    /// The `[wallpaper]` table. `{dir}` stands for the scratch folder.
    fn config(&self, table: &str) {
        let table = table.replace("{dir}", &self.folder.display().to_string());
        self.save("config.toml", format!("[wallpaper]\n{table}\n").as_bytes());
    }

    fn start(&mut self) {
        let nowhere = format!("unix:path={}", self.path("no-bus").display());
        let log = std::fs::File::create(self.path("daemon.log")).expect("temp dir is writable");
        let child = Command::new(env!("CARGO_BIN_EXE_vordr"))
            .env_clear()
            .env("NO_COLOR", "1")
            // No `swaybg` and no `niri`.
            .env("PATH", "/nonexistent")
            .env("HOME", &self.folder)
            .env("MIDGARD_CONFIG_DIR", &self.folder)
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_CONFIG_DIRS", self.path("etc"))
            .env("XDG_DATA_DIRS", self.path("share"))
            .env("VORDR_LOGIN_WALLPAPERS_DIR", self.path("shared"))
            .env("DBUS_SYSTEM_BUS_ADDRESS", &nowhere)
            .env("DBUS_SESSION_BUS_ADDRESS", &nowhere)
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("a second handle"))
            .stderr(log)
            .spawn()
            .expect("the built binary starts");
        self.daemon = Some(child);
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            child.kill().ok();
            child.wait().ok();
        }
    }

    /// The warnings about the login screen.
    fn warnings(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.path("daemon.log")).unwrap_or_default();
        log.lines()
            .filter(|line| line.contains("WARN") || line.contains("ERROR"))
            .filter(|line| line.contains("modules::login_wallpaper"))
            .map(str::to_string)
            .collect()
    }

    /// Waits for one warning, and checks that it stays the only one and that the
    /// daemon runs on.
    fn assert_one_warning(&mut self, about: &str) {
        wait_until("a warning", || !self.warnings().is_empty());
        std::thread::sleep(QUIET);
        let warnings = self.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains(about), "{warnings:#?}");
        self.assert_running();
    }

    fn assert_running(&mut self) {
        let child = self.daemon.as_mut().expect("it was started");
        let status = child.try_wait().expect("our own child");
        assert_eq!(status, None, "the daemon must go on");
    }

    fn shows(&self, color: Rgb<u8>) -> bool {
        let Ok(bytes) = std::fs::read(self.copy()) else {
            return false;
        };
        let copy = image::load_from_memory(&bytes).expect("never half a picture");
        is(*copy.to_rgb8().get_pixel(1, 1), color)
    }

    fn wait_for(&self, color: Rgb<u8>) {
        wait_until("the copy", || self.shows(color));
    }

    fn wait_for_removal(&self) {
        wait_until("the copy to go", || !self.copy().exists());
    }

    fn names(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.shelf()).expect("it is there");
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.stop();
        std::fs::remove_dir_all(&self.folder).ok();
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// JPEG changes a color a little.
fn is(found: Rgb<u8>, wanted: Rgb<u8>) -> bool {
    std::iter::zip(found.0, wanted.0).all(|(a, b)| a.abs_diff(b) < 12)
}

fn png(color: Rgb<u8>) -> Vec<u8> {
    let mut bytes = Vec::new();
    RgbImage::from_pixel(64, 40, color)
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("a small picture");
    bytes
}

/// Makes a PNG claim another size in its header.
fn enlarge(png: &mut [u8], width: u32, height: u32) {
    png[16..20].copy_from_slice(&width.to_be_bytes());
    png[20..24].copy_from_slice(&height.to_be_bytes());
    // The checksum of the header, bit by bit.
    let mut sum = u32::MAX;
    for byte in &png[12..29] {
        sum ^= u32::from(*byte);
        for _ in 0..8 {
            sum = (sum >> 1) ^ (0xEDB8_8320 * (sum & 1));
        }
    }
    png[29..33].copy_from_slice(&(!sum).to_be_bytes());
}

/// EXIF data that says "turn me a quarter to the right", followed by `secret`.
fn exif(secret: &str) -> Vec<u8> {
    let mut exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
    exif.extend_from_slice(secret.as_bytes());
    exif
}

const SHARED: &str = "path = \"{dir}/red.png\"\nuse_on_login_screen = true";
const OTHER: &str = "path = \"{dir}/blue.png\"\nuse_on_login_screen = true";
const NOT_SHARED: &str = "path = \"{dir}/red.png\"";

#[test]
fn the_shared_wallpaper_is_copied_with_the_name_and_mode_of_the_contract() {
    let mut scratch = Scratch::new("copied");
    std::fs::write(scratch.shelf().join("theirs"), "keep").expect("temp dir is writable");
    scratch.config(SHARED);
    scratch.start();

    scratch.wait_for(RED);

    let found = std::fs::symlink_metadata(scratch.copy()).expect("it is there");
    assert!(found.is_file());
    assert_eq!(found.permissions().mode() & 0o7777, 0o640);
    assert_eq!(found.uid(), rustix::process::getuid().as_raw());
    let bytes = std::fs::read(scratch.copy()).expect("it is ours");
    assert_eq!(image::guess_format(&bytes).ok(), Some(ImageFormat::Jpeg));
    assert_eq!(scratch.names(), ["theirs", "wallpaper"]);
    assert_eq!(scratch.warnings(), [""; 0]);
    scratch.assert_running();
}

#[test]
fn an_unchanged_image_is_not_copied_again_at_the_next_start() {
    let mut scratch = Scratch::new("again");
    scratch.config(SHARED);
    scratch.start();
    scratch.wait_for(RED);
    std::thread::sleep(QUIET);
    let first = std::fs::metadata(scratch.copy())
        .expect("it is there")
        .ino();
    scratch.stop();

    scratch.start();
    std::thread::sleep(QUIET);
    let second = std::fs::metadata(scratch.copy())
        .expect("it is there")
        .ino();
    assert_eq!(first, second);

    // The daemon does look: this is a change that nobody was there to see.
    scratch.stop();
    scratch.save("red.png", &png(BLUE));
    scratch.start();
    scratch.wait_for(BLUE);
}

#[test]
fn a_separate_login_image_needs_no_switch() {
    let mut scratch = Scratch::new("separate");
    scratch.config("path = \"{dir}/red.png\"\nlogin_screen_path = \"{dir}/blue.png\"");
    scratch.start();
    scratch.wait_for(BLUE);

    // Without it, the switch decides, and that is off.
    scratch.config(NOT_SHARED);
    scratch.wait_for_removal();
    scratch.config(SHARED);
    scratch.wait_for(RED);
    assert_eq!(scratch.warnings(), [""; 0]);
}

#[test]
fn a_copy_from_before_is_removed_at_a_start_with_sharing_off() {
    let mut scratch = Scratch::new("old");
    std::fs::write(scratch.copy(), "old").expect("temp dir is writable");
    std::fs::write(scratch.shelf().join(".wallpaper.77"), "old").expect("temp dir is writable");
    scratch.config(NOT_SHARED);
    scratch.start();

    scratch.wait_for_removal();
    wait_until("the leftover to go", || scratch.names().is_empty());
}

#[test]
fn new_content_at_the_same_path_updates_the_copy() {
    let mut scratch = Scratch::new("content");
    scratch.config(SHARED);
    scratch.start();
    scratch.wait_for(RED);

    // Renamed into place.
    scratch.save("red.png", &png(BLUE));
    scratch.wait_for(BLUE);

    // Written in place, with a pause in the middle.
    let bytes = png(RED);
    let (first, second) = bytes.split_at(bytes.len() / 2);
    let mut file = std::fs::File::create(scratch.path("red.png")).expect("temp dir is writable");
    std::io::Write::write_all(&mut file, first).expect("temp dir is writable");
    std::thread::sleep(Duration::from_millis(700));
    std::io::Write::write_all(&mut file, second).expect("temp dir is writable");
    drop(file);
    scratch.wait_for(RED);

    // A link that leads somewhere else now.
    scratch.config("login_screen_path = \"{dir}/link\"");
    symlink("blue.png", scratch.path("link")).expect("temp dir is writable");
    scratch.wait_for(BLUE);
    symlink("red.png", scratch.path("part")).expect("temp dir is writable");
    std::fs::rename(scratch.path("part"), scratch.path("link")).expect("same folder");
    scratch.wait_for(RED);
    scratch.assert_running();
}

#[test]
fn the_copy_is_upright_small_enough_and_without_metadata() {
    let mut scratch = Scratch::new("photo");
    // Red on the left, so on top when it is upright.
    let photo = RgbImage::from_fn(5000, 2500, |x, _| if x < 2500 { RED } else { BLUE });
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new(&mut bytes);
    encoder
        .set_exif_metadata(exif("GPS 63.4 N"))
        .expect("JPEG has EXIF");
    encoder.encode_image(&photo).expect("a picture");
    assert!(bytes.windows(4).any(|part| part == b"GPS "));
    scratch.save("photo.jpg", &bytes);
    scratch.config("login_screen_path = \"{dir}/photo.jpg\"");
    scratch.start();

    wait_until("the copy", || scratch.copy().exists());

    let bytes = std::fs::read(scratch.copy()).expect("it is ours");
    assert!(
        !bytes
            .windows(4)
            .any(|part| part == b"GPS " || part == b"Exif")
    );
    let copy = image::load_from_memory(&bytes)
        .expect("a picture")
        .to_rgb8();
    assert_eq!(copy.dimensions(), (1920, 3840));
    assert!(is(*copy.get_pixel(900, 100), RED));
    assert!(is(*copy.get_pixel(900, 3700), BLUE));
}

#[test]
fn a_folder_that_appears_late_still_gets_the_copy() {
    let mut scratch = Scratch::new("late");
    std::fs::remove_dir(scratch.shelf()).expect("it is empty");
    scratch.config(SHARED);
    scratch.start();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!scratch.shelf().exists(), "the daemon must not create it");

    std::fs::create_dir(scratch.shelf()).expect("temp dir is writable");
    scratch.wait_for(RED);
    assert_eq!(scratch.warnings(), [""; 0]);
}

#[test]
fn a_bad_image_gives_one_warning_and_takes_another_image_off_the_login_screen() {
    let mut scratch = Scratch::new("bad");
    scratch.save("bad.png", b"not a picture");
    scratch.config(SHARED);
    scratch.start();
    scratch.wait_for(RED);

    scratch.config("login_screen_path = \"{dir}/bad.png\"");

    scratch.assert_one_warning("bad.png");
    assert!(!scratch.copy().exists());

    // It is corrected in place.
    scratch.save("bad.png", &png(BLUE));
    scratch.wait_for(BLUE);
}

#[test]
fn a_picture_that_needs_too_much_memory_gives_one_warning() {
    let mut scratch = Scratch::new("huge");
    // Few bytes, but 900 MB of pixels.
    let mut bytes = Vec::new();
    image::GrayAlphaImage::new(100, 100)
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("a small picture");
    enlarge(&mut bytes, 30_000, 15_000);
    scratch.save("huge.png", &bytes);
    scratch.config("login_screen_path = \"{dir}/huge.png\"");
    scratch.start();

    scratch.assert_one_warning("it is too large, only 768 MiB may be used for it");
    assert_eq!(scratch.names(), [""; 0]);
}

/// Here the pixels alone would fit, but not with what the decoder needs besides.
#[test]
fn a_photo_that_needs_too_much_memory_to_decode_gives_the_same_warning() {
    let mut scratch = Scratch::new("progressive");
    let mut bytes = Vec::new();
    JpegEncoder::new(&mut bytes)
        .encode_image(&RgbImage::new(64, 64))
        .expect("a small picture");
    // The frame header: a progressive JPEG of 12000 x 12000.
    let at = bytes
        .windows(2)
        .position(|marker| marker == [0xFF, 0xC0])
        .expect("a frame");
    bytes[at + 1] = 0xC2;
    bytes[at + 5..at + 7].copy_from_slice(&12_000_u16.to_be_bytes());
    bytes[at + 7..at + 9].copy_from_slice(&12_000_u16.to_be_bytes());
    scratch.save("photo.jpg", &bytes);
    scratch.config("login_screen_path = \"{dir}/photo.jpg\"");
    scratch.start();

    scratch.assert_one_warning("it is too large, only 768 MiB may be used for it");
}

/// The process that converts for `daemon`, once it is there.
fn converter_of(daemon: u32) -> Option<Pid> {
    let parent = format!("PPid:\t{daemon}\n");
    std::fs::read_dir("/proc").ok()?.find_map(|entry| {
        let folder = entry.ok()?.path();
        let pid = folder.file_name()?.to_str()?.parse().ok()?;
        let status = std::fs::read_to_string(folder.join("status")).ok()?;
        let command = std::fs::read(folder.join("cmdline")).ok()?;
        let flag = b"--convert-login-wallpaper";
        let ours = status.contains(&parent) && command.windows(flag.len()).any(|part| part == flag);
        ours.then(|| Pid::from_raw(pid)).flatten()
    })
}

#[test]
fn a_conversion_ends_with_a_daemon_that_is_killed() {
    let mut scratch = Scratch::new("killed");
    // Large enough to be caught at work.
    let mut bytes = Vec::new();
    RgbImage::from_pixel(6000, 4000, RED)
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("a picture");
    scratch.save("large.png", &bytes);
    scratch.config("login_screen_path = \"{dir}/large.png\"");
    scratch.start();
    let daemon = scratch.daemon.as_ref().expect("it was started").id();
    let mut converter = None;
    wait_until("the conversion", || {
        converter = converter_of(daemon);
        converter.is_some()
    });
    let converter = converter.expect("it was found");
    let status = format!("/proc/{}/status", converter.as_raw_nonzero());
    let status = || std::fs::read_to_string(&status).expect("it is held");
    // Held, so that it cannot end because its work is done. On a busy machine it
    // takes a moment before it stops, and until then SIGTERM would come first.
    kill_process(converter, Signal::STOP).expect("it is at work");
    wait_until("it to stop", || status().contains("State:\tT"));

    scratch.stop();

    // SIGTERM is signal 15, so bit 14 of the signals that wait for it.
    let status = status();
    let waiting = status
        .lines()
        .find_map(|line| line.strip_prefix("ShdPnd:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .expect("Linux tells");
    // Whatever was found, this process must not stay.
    kill_process(converter, Signal::KILL).ok();
    assert_eq!(waiting >> 14 & 1, 1, "nothing told it to end: {status}");
}

#[test]
fn a_missing_image_keeps_its_own_copy_with_one_warning() {
    let mut scratch = Scratch::new("missing");
    scratch.config(SHARED);
    scratch.start();
    scratch.wait_for(RED);

    std::fs::remove_file(scratch.path("red.png")).expect("it is there");

    scratch.assert_one_warning("red.png");
    assert!(scratch.shows(RED));

    scratch.config(OTHER);
    scratch.wait_for(BLUE);
}

#[test]
fn a_config_that_cannot_be_read_changes_nothing() {
    let mut scratch = Scratch::new("broken");
    scratch.config(SHARED);
    scratch.start();
    scratch.wait_for(RED);

    scratch.config("path = ");
    std::thread::sleep(QUIET);
    assert!(scratch.shows(RED));

    scratch.stop();
    scratch.start();
    std::thread::sleep(QUIET);
    assert!(scratch.shows(RED));

    // Corrected to a file that shares nothing.
    scratch.save("config.toml", b"");
    scratch.wait_for_removal();
    scratch.assert_running();
}
