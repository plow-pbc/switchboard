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
async fn a_missing_binary_leaves_the_installed_one() {
    let home = home("missing");
    let mut release = good(&key());
    release.files.remove(asset().unwrap());

    let output = install(release, &home).await;

    assert!(!output.status.success());
    assert_untouched(&home);
}

#[tokio::test]
async fn a_binary_that_does_not_match_its_hash_leaves_the_installed_one() {
    let home = home("bad-hash");
    let mut release = good(&key());
    release
        .files
        .insert(asset().unwrap().to_owned(), b"something else".to_vec());

    let output = install(release, &home).await;

    assert!(!output.status.success());
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(
        said.contains("doesn't match its hash in SHA256SUMS"),
        "{said}"
    );
    assert_untouched(&home);
}
