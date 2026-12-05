//! `install.sh` against a local release that redirects like GitHub.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use switchboard::update::asset;

use crate::update::{NEW, OLD, Release, good, key, serve};

/// A new home folder with `OLD` installed in `.local/bin`.
fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!(
        "switchboard-installer-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("switchboard"), OLD).unwrap();
    home
}

/// Run `install.sh` with `home` as `HOME`, from a server for `release`.
async fn install(release: Release, home: &Path) -> Output {
    let (url, _) = serve(release).await;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    tokio::process::Command::new("sh")
        .arg(script)
        .env("HOME", home)
        .env("SWITCHBOARD_RELEASES", url)
        .output()
        .await
        .unwrap()
}

fn assert_untouched(home: &Path) {
    let bin = home.join(".local/bin");
    assert_eq!(std::fs::read(bin.join("switchboard")).unwrap(), OLD);
    let names: Vec<_> = std::fs::read_dir(bin)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["switchboard"], "no temp file is left");
}

#[tokio::test]
async fn the_latest_release_is_installed() {
    let home = home("good");

    let output = install(good(&key()), &home).await;

    assert!(output.status.success(), "{output:?}");
    let installed = home.join(".local/bin/switchboard");
    assert_eq!(std::fs::read(&installed).unwrap(), NEW);
    let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(
        said.starts_with("switchboard v0.2.0 installed to "),
        "{said}"
    );
}

#[tokio::test]
async fn failed_downloads_leave_the_installed_one() {
    let asset = asset().unwrap();
    let mut missing = good(&key());
    missing.files.remove(asset);
    let mut bad_hash = good(&key());
    bad_hash
        .files
        .insert(asset.to_owned(), b"something else".to_vec());

    for (name, release, expected) in [
        ("missing", missing, "404"),
        ("bad-hash", bad_hash, "doesn't match its hash in SHA256SUMS"),
    ] {
        let home = home(name);

        let output = install(release, &home).await;

        assert!(!output.status.success(), "{name}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(said.contains(expected), "{name}: {said}");
        assert_untouched(&home);
    }
}
