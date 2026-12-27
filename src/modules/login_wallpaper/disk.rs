//! Asks the disk about the image, which can be on a network mount that hangs.
//!
//! A call to such a mount may never return, and nothing can cancel it. So each
//! one runs on a thread of its own, and this module can stop waiting for it. The
//! folder of the copy is on the machine's own disk, and is not used through this.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Semaphore;

/// How many calls may hang at the same time. With more, each change of the
/// settings would leave another thread behind. The next call then waits until one
/// of them returns.
pub const MOST_CALLS: usize = 4;

/// A trait, so that a test can have a disk that hangs.
pub trait Disk: Clone + Send + 'static {
    /// Runs `call`, which asks the disk about `image`. It may never return.
    fn call<T>(&self, image: &Path, call: impl FnOnce(&Path) -> T) -> T {
        call(image)
    }
}

/// The real one.
#[derive(Clone)]
pub struct System;

impl Disk for System {}

pub struct Calls<D> {
    disk: D,
    free: Arc<Semaphore>,
}

impl<D: Disk> Calls<D> {
    pub fn new(disk: D) -> Self {
        Calls {
            disk,
            free: Arc::new(Semaphore::new(MOST_CALLS)),
        }
    }

    /// Runs `call` with `image` where only the caller waits for it. An error
    /// means that `call` panicked.
    pub async fn ask<T: Send + 'static>(
        &self,
        image: &Path,
        call: impl FnOnce(&Path) -> T + Send + 'static,
    ) -> io::Result<T> {
        let place = Arc::clone(&self.free).acquire_owned().await;
        let (disk, image): (D, PathBuf) = (self.disk.clone(), image.to_path_buf());
        // Teaching note: when this future is dropped, the thread goes on. So the
        // thread has to own `place`, and gives it back when the call returns.
        let answer = tokio::task::spawn_blocking(move || {
            let _place = place;
            disk.call(&image, call)
        });
        answer.await.map_err(io::Error::other)
    }
}
