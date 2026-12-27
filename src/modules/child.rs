//! Child processes that must not outlive the daemon.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Makes the kernel send `SIGTERM` to the child when the thread that starts it
/// ends, however it ends. `wallpaper.rs` says why the kernel has to do it, and
/// why it matters which thread that is.
pub fn end_with_this_thread(command: &mut Command) {
    let daemon = rustix::process::getpid();
    let ask = move || {
        rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))?;
        // The daemon may have died before that call, and then no signal
        // will come.
        if rustix::process::getppid() != Some(daemon) {
            return Err(io::Error::from(rustix::io::Errno::SRCH));
        }
        Ok(())
    };
    // SAFETY: the closure runs in the new process, between `fork` and
    // `exec`. Other threads of the daemon do not exist there, so a lock one
    // of them held stays locked for ever. The closure must therefore not
    // allocate or lock. It makes two plain system calls, and both error
    // values hold only a number.
    unsafe { command.pre_exec(ask) };
}
