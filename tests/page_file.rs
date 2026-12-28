//! The page file for the settings app, checked by that app's own command.
//!
//! `ivaldi check-page` applies every rule of the page format. It is not a
//! dependency of this crate, so the test passes without checking where `ivaldi`
//! is not installed. Set `IVALDI` to the path of a build to use that one. What
//! the page says about this daemon is tested in `src/config.rs`, everywhere.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

#[test]
fn ivaldi_accepts_the_page_file() {
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("contrib/pages/session.toml");
    let chosen = std::env::var_os("IVALDI").filter(|path| !path.is_empty());
    let program = chosen.clone().unwrap_or_else(|| "ivaldi".into());
    let scratch = std::env::temp_dir().join(format!("vordr-page-{}", std::process::id()));

    // `check-page` reads no user settings. The scratch `HOME` keeps that true
    // whatever a later version does. `PATH` stays, because the child's is the
    // one that `ivaldi` is looked up on.
    let result = Command::new(program)
        .arg("check-page")
        .arg(&page)
        .env_clear()
        .env("HOME", &scratch)
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .output();

    let output = match result {
        Ok(output) => output,
        Err(error) if chosen.is_none() && error.kind() == ErrorKind::NotFound => {
            eprintln!("ivaldi is not installed: the page file was not checked with it");
            return;
        }
        Err(error) => panic!("ivaldi did not start: {error}"),
    };
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
