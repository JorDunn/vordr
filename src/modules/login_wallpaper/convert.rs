//! Makes the picture for the login screen from an image file of any size.
//!
//! # Why a process of its own (binding)
//!
//! Decoding a large image takes hundreds of megabytes. When a program cannot
//! have the memory it asks for, Rust ends the whole process; there is no panic
//! to catch. And when the machine itself runs out, the kernel picks a process to
//! kill. Neither may ever be the daemon, which locks the session. So the daemon
//! starts its own program again with [`FLAG`], and that process only does this:
//!
//! - It gets the image as standard input and the new file as standard output,
//!   both opened by the daemon. It opens no other file but one in `/proc`.
//! - Before it reads anything, it sets its own limits ([`limit_self`]). It ends
//!   if it cannot.
//! - The daemon stops it after [`TIME`], and the kernel does when the daemon
//!   ends (`child.rs`).
//!
//! # What it makes
//!
//! A new JPEG from the pixels alone: upright, opaque and in 8 bits. Nothing else
//! of the file gets into it, so no location, camera or preview.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageError, ImageReader, Limits};
use rustix::process::{DumpableBehavior, Resource, Rlimit, Signal};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::shelf::MAX_BYTES;
use crate::modules::child::end_with_this_thread;

/// Makes `main.rs` call [`run`] instead of starting the daemon.
pub const FLAG: &str = "--convert-login-wallpaper";

/// The longest side. The greeter takes twice that, but it says that this looks
/// best, and it scales anything larger down itself.
const MAX_SIDE: u32 = 3840;

/// All memory that the process can have, its own code included. Enough for a
/// photo of 100 megapixels, or one of 48 in a progressive JPEG.
const MEMORY: u64 = 768 * MIB;

/// What one decoder may ask for. Less than [`MEMORY`], so that a picture that is
/// too large mostly gives a clear message instead of a process that ends.
const DECODER_MEMORY: u64 = 640 * MIB;

const MIB: u64 = 1024 * 1024;

/// Processor time. The slowest images that fit in the memory took 5 seconds.
const WORK: Duration = Duration::from_secs(60);

/// Time on the clock, for a disk that hangs. It is longer, because the process
/// lets all others go first.
const TIME: Duration = Duration::from_secs(180);

/// How much of its error output the daemon keeps, in bytes. Our own messages are
/// far shorter.
const MOST_ERROR_OUTPUT: u64 = 4096;

/// What Rust writes before it ends a process that got no memory.
const OUT_OF_MEMORY: &str = "memory allocation of";

/// The first one that gives a file within the greeter's limit is used. The first
/// does for all but the noisiest pictures.
const QUALITIES: [u8; 3] = [90, 75, 50];

// ============================================================================
// In the daemon
// ============================================================================

/// Makes the picture. A trait, so that tests can use a fake one.
pub trait Converter {
    /// Reads the image from `source` and writes the picture to the empty file
    /// `target`. Can be cancelled. An error is a reason for the user.
    async fn convert(&self, source: File, target: File) -> Result<(), String>;
}

/// This program, in a process of its own.
pub struct Program;

impl Converter for Program {
    async fn convert(&self, source: File, target: File) -> Result<(), String> {
        // Not the path of the program: after an upgrade that is another version,
        // or nothing. This leads to the one that is running.
        let mut command = Command::new("/proc/self/exe");
        command.arg(FLAG).env_clear();
        command.stdin(source).stdout(target);
        end_with_this_thread(&mut command);
        run_to_end(command).await
    }
}

/// Runs the other process, and says why it failed.
async fn run_to_end(mut command: Command) -> Result<(), String> {
    let lost = |error: io::Error| format!("the process for it was lost: {error}");
    command.stderr(Stdio::piped());
    // Teaching note: when the time is up or this future is dropped, the child is
    // dropped with it, and `kill_on_drop` stops the process.
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("the process for it did not start: {error}"))?;
    let errors = child.stderr.take();
    let ended = async {
        let output = match errors {
            Some(errors) => start_of(errors).await?,
            None => String::new(),
        };
        Ok((output, child.wait().await?))
    };
    let (output, status) = tokio::time::timeout(TIME, ended)
        .await
        .map_err(|_| format!("it took more than {} seconds", TIME.as_secs()))?
        .map_err(lost)?;
    match status.code() {
        Some(0) => Ok(()),
        // Our own message. Anything else comes from a panic or the kernel.
        Some(1) => Err(output.trim().to_string()),
        None if status.signal() == Some(Signal::ABORT.as_raw())
            && output.contains(OUT_OF_MEMORY) =>
        {
            Err(too_large())
        }
        _ => Err(format!(
            "it is damaged or too large, the process that reads it failed ({status})"
        )),
    }
}

/// The first [`MOST_ERROR_OUTPUT`] bytes of `stream`. The rest is read as well,
/// because the process would otherwise wait for a reader, but not kept.
async fn start_of(stream: impl AsyncRead + Unpin) -> io::Result<String> {
    let mut start = Vec::new();
    let mut stream = stream.take(MOST_ERROR_OUTPUT);
    stream.read_to_end(&mut start).await?;
    tokio::io::copy(&mut stream.into_inner(), &mut tokio::io::sink()).await?;
    Ok(String::from_utf8_lossy(&start).into_owned())
}

// ============================================================================
// In the other process
// ============================================================================

/// The whole life of the other process.
pub fn run() -> ExitCode {
    match limit_self()
        .map_err(|error| format!("its limits could not be set: {error}"))
        .and_then(|()| convert_standard_streams())
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            // `eprintln!` would panic if nobody listens any more.
            writeln!(io::stderr(), "{reason}").ok();
            ExitCode::from(1)
        }
    }
}

/// Makes sure that this process can do no harm, whatever is in the image.
fn limit_self() -> io::Result<()> {
    // If the machine runs out of memory all the same, this process is the one to
    // end, not the daemon. Without this line the limits below still hold.
    std::fs::write("/proc/self/oom_score_adj", "1000").ok();
    // No copy of the user's picture in a crash report.
    rustix::process::set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    rustix::process::nice(10).ok();
    for (resource, most) in [
        (Resource::As, MEMORY),
        (Resource::Cpu, WORK.as_secs()),
        (Resource::Fsize, MAX_BYTES),
        (Resource::Core, 0),
    ] {
        // A lower limit that is already there cannot be raised, and need not be.
        let now = rustix::process::getrlimit(resource).maximum;
        let most = Some(now.map_or(most, |now| now.min(most)));
        let limit = Rlimit {
            current: most,
            maximum: most,
        };
        rustix::process::setrlimit(resource, limit)?;
    }
    Ok(())
}

fn convert_standard_streams() -> Result<(), String> {
    let lost = |error: io::Error| format!("it could not be read or written: {error}");
    // As plain files: the `Stdin` type cannot jump, and a decoder has to.
    let source = File::from(io::stdin().as_fd().try_clone_to_owned().map_err(lost)?);
    let mut target = File::from(io::stdout().as_fd().try_clone_to_owned().map_err(lost)?);
    let picture = convert(BufReader::new(source))?;
    target.write_all(&picture).map_err(lost)
}

/// The new file for the image in `source`.
fn convert(source: impl BufRead + Seek) -> Result<Vec<u8>, String> {
    let picture = decode(source).map_err(explain)?.into_rgb8();
    for quality in QUALITIES {
        let mut file = Vec::new();
        JpegEncoder::new_with_quality(&mut file, quality)
            .encode_image(&picture)
            .map_err(explain)?;
        if file.len() as u64 <= MAX_BYTES {
            return Ok(file);
        }
    }
    Err("the picture stays too large for the login screen".into())
}

/// Reads the pixels, and makes the picture opaque, small enough and upright.
fn decode(source: impl BufRead + Seek) -> Result<DynamicImage, ImageError> {
    let mut reader = ImageReader::new(source).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(DECODER_MEMORY);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    // The decoder does not count the pixels that it is going to give.
    limits.reserve(decoder.total_bytes())?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    // Before the pixels are made fewer, or colors that nobody sees would get
    // into the edges.
    put_on_black(&mut image);
    // Before the turn, which needs the memory of the picture twice.
    image = shrink(image);
    image.apply_orientation(orientation);
    Ok(image)
}

fn too_large() -> String {
    format!(
        "it is too large, only {} MiB may be used for it",
        MEMORY / MIB
    )
}

fn explain(error: ImageError) -> String {
    match error {
        ImageError::Limits(_) => too_large(),
        // The JPEG decoder has no kind of error for this, only a text.
        ImageError::Decoding(error) if error.to_string().contains("Could not allocate") => {
            too_large()
        }
        ImageError::Unsupported(_) => "it is not a JPEG, PNG or WebP image that can be read".into(),
        error => format!("it cannot be read as an image: {error}"),
    }
}

/// Makes the longest side [`MAX_SIDE`] at most.
fn shrink(image: DynamicImage) -> DynamicImage {
    let longest = image.width().max(image.height());
    if longest <= MAX_SIDE {
        return image;
    }
    let scale = f64::from(MAX_SIDE) / f64::from(longest);
    // The product is at most `MAX_SIDE`, so nothing is cut off.
    let side = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    let (width, height) = (side(image.width()), side(image.height()));
    if longest >= 2 * MAX_SIDE {
        // The mean of whole pixels: good at this scale, and it takes no memory.
        image.thumbnail_exact(width, height)
    } else {
        image.resize_exact(width, height, FilterType::CatmullRom)
    }
}

/// Puts what is see-through on black, as `swaybg` does on the desktop.
fn put_on_black(image: &mut DynamicImage) {
    match image {
        DynamicImage::ImageLumaA8(image) => darken::<u8, 2>(image, 0xFF),
        DynamicImage::ImageRgba8(image) => darken::<u8, 4>(image, 0xFF),
        DynamicImage::ImageLumaA16(image) => darken::<u16, 2>(image, 0xFFFF),
        DynamicImage::ImageRgba16(image) => darken::<u16, 4>(image, 0xFFFF),
        // The three formats give no other kind with alpha.
        _ => {}
    }
}

/// For pixels of `N` numbers, of which the last is the alpha.
fn darken<T: Copy + Into<u32> + TryFrom<u32>, const N: usize>(numbers: &mut [T], opaque: u32) {
    for pixel in numbers.as_chunks_mut::<N>().0 {
        let alpha: u32 = pixel[N - 1].into();
        for color in &mut pixel[..N - 1] {
            // At most what it was, so it always fits.
            if let Ok(darker) = T::try_from((*color).into() * alpha / opaque) {
                *color = darker;
            }
        }
    }
}

#[cfg(test)]
mod tests;
