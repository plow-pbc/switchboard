//! `switchboard update` against a local release that redirects like GitHub,
//! signed with a key made for each test.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use minisign::KeyPair;
use sha2::{Digest, Sha256};

use switchboard::update::{SWITCHBOARD_RELEASE_PUBKEY, asset, update, version};

pub(crate) const OLD: &[u8] = b"the old switchboard";
pub(crate) const NEW: &[u8] = b"the new switchboard";

/// A release as published: its tag and its files by name.
pub(crate) struct Release {
    tag: String,
    pub(crate) files: HashMap<String, Vec<u8>>,
}

/// Release `tag` of `binary` for this platform, its `SHA256SUMS` signed by
/// `key` under the trusted comment `comment`.
fn release(tag: &str, binary: &[u8], key: &KeyPair, comment: &str) -> Release {
    let asset = asset().unwrap();
    let hash: String = Sha256::digest(binary)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let sums = format!("{hash}  {asset}\n{hash}  install.sh\n");
    let signature = minisign::sign(Some(&key.pk), &key.sk, sums.as_bytes(), Some(comment), None)
        .unwrap()
        .to_string();
    let files = HashMap::from([
        (asset.to_owned(), binary.to_vec()),
        ("SHA256SUMS".to_owned(), sums.into_bytes()),
        ("SHA256SUMS.minisig".to_owned(), signature.into_bytes()),
    ]);
    Release {
        tag: tag.to_owned(),
        files,
    }
}

pub(crate) fn key() -> KeyPair {
    KeyPair::generate_unencrypted_keypair().unwrap()
}

/// A good release `v0.1.0-2` of `NEW`, signed by `key`.
pub(crate) fn good(key: &KeyPair) -> Release {
    release("v0.1.0-2", NEW, key, "switchboard v0.1.0-2")
}

/// A server for `release`; returns its releases URL and a count of the
/// requests it answers.
pub(crate) async fn serve(release: Release) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/releases", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .fallback(answer)
        .with_state((Arc::new(release), Arc::clone(&requests)));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, requests)
}

/// Like GitHub: `latest` redirects to the latest release's page, and a
/// download redirects to where the file is stored.
async fn answer(
    State((release, requests)): State<(Arc<Release>, Arc<AtomicUsize>)>,
    uri: Uri,
) -> Response {
    requests.fetch_add(1, Ordering::Relaxed);
    let path = uri.path();
    let found = |to: String| (StatusCode::FOUND, [(header::LOCATION, to)]).into_response();
    if path == "/releases/latest" {
        return found(format!("/releases/tag/{}", release.tag));
    }
    if path == format!("/releases/tag/{}", release.tag) {
        return StatusCode::OK.into_response();
    }
    if let Some(file) = path.strip_prefix("/releases/download/") {
        return found(format!("/storage/{file}"));
    }
    let stored = path
        .strip_prefix(&format!("/storage/{}/", release.tag))
        .and_then(|name| release.files.get(name));
    match stored {
        Some(bytes) => bytes.clone().into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// An installed switchboard holding `OLD`, alone in a new folder.
fn installed() -> PathBuf {
    let exe = crate::temp_dir().join("switchboard");
    std::fs::write(&exe, OLD).unwrap();
    exe
}

/// The names of the files in `exe`'s folder.
fn folder(exe: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(exe.parent().unwrap()).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn assert_untouched(exe: &Path) {
    assert_eq!(std::fs::read(exe).unwrap(), OLD);
    assert_eq!(folder(exe), ["switchboard"], "no temp file is left");
}

/// Update `exe`, built as `v0.1.0-1`, from `release` signed for `key`; returns
/// the error.
async fn failed_update(release: Release, key: &KeyPair, exe: &Path) -> String {
    let (url, _) = serve(release).await;
    let public = key.pk.to_base64();
    let error = update(&url, &public, Some("v0.1.0-1"), exe)
        .await
        .unwrap_err();
    error.to_string()
}

#[tokio::test]
async fn a_newer_build_is_renamed_over_the_binary() {
    let key = key();
    let (url, _) = serve(good(&key)).await;
    let exe = installed();

    let said = update(&url, &key.pk.to_base64(), Some("v0.1.0-1"), &exe)
        .await
        .unwrap();

    assert_eq!(
        said,
        "updated switchboard from v0.1.0-1 to v0.1.0-2; restart your Claude Code and Codex sessions to use it"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
    let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(folder(&exe), ["switchboard"], "no temp file is left");
}

#[tokio::test]
async fn the_latest_release_already_running_is_up_to_date() {
    let key = key();
    let (url, _) = serve(good(&key)).await;
    let exe = installed();

    let said = update(&url, &key.pk.to_base64(), Some("v0.1.0-2"), &exe)
        .await
        .unwrap();

    assert_eq!(said, "switchboard v0.1.0-2 is already up to date");
    assert_untouched(&exe);
}

#[tokio::test]
async fn an_older_build_is_never_installed() {
    let key = key();
    let (url, _) = serve(good(&key)).await;
    let exe = installed();

    let said = update(&url, &key.pk.to_base64(), Some("v0.1.0-3"), &exe)
        .await
        .unwrap();

    assert_eq!(said, "switchboard v0.1.0-3 is already up to date");
    assert_untouched(&exe);
}

#[tokio::test]
async fn a_release_tagged_without_a_build_is_build_0() {
    let key = key();
    let (url, _) = serve(good(&key)).await;
    let exe = installed();

    update(&url, &key.pk.to_base64(), Some("v0.1.0"), &exe)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&exe).unwrap(), NEW);
}

#[test]
fn the_version_shows_the_build() {
    let package = env!("CARGO_PKG_VERSION");
    assert_eq!(version(Some("v0.1.0-2")), format!("{package} (2)"));
    assert_eq!(version(Some("v0.1.0")), format!("{package} (0)"));
    assert_eq!(version(None), format!("{package} (local)"));
}

#[tokio::test]
async fn invalid_releases_leave_the_install_untouched() {
    let (key, other) = (key(), key());
    let asset = asset().unwrap();
    let mut tampered = good(&key);
    let sums = tampered.files.get_mut("SHA256SUMS").unwrap();
    sums[0] = if sums[0] == b'0' { b'1' } else { b'0' };
    let mut mismatched = good(&key);
    mismatched
        .files
        .insert(asset.to_owned(), b"something else".to_vec());
    let not_signed = "/download/v0.1.0-2/SHA256SUMS is not signed with switchboard's release key";
    let cases = [
        (tampered, not_signed.to_owned()),
        (good(&other), not_signed.to_owned()),
        (
            release("v0.1.0-2", NEW, &key, "switchboard v0.1.0-1"),
            "/download/v0.1.0-2/SHA256SUMS is signed for another release".to_owned(),
        ),
        (
            mismatched,
            format!("/download/v0.1.0-2/{asset} doesn't match its hash in SHA256SUMS"),
        ),
    ];

    for (release, expected) in cases {
        let exe = installed();
        let error = failed_update(release, &key, &exe).await;
        assert!(error.ends_with(&expected), "{error}");
        assert_untouched(&exe);
    }
}

#[tokio::test]
async fn a_missing_platform_binary_is_reported_by_url() {
    let key = key();
    let mut release = good(&key);
    release.files.remove(asset().unwrap());
    let exe = installed();

    let error = failed_update(release, &key, &exe).await;

    let asset = asset().unwrap();
    assert!(
        error.starts_with("could not download http://")
            && error.contains(&format!("/download/v0.1.0-2/{asset}: ")),
        "{error}"
    );
    assert!(error.contains("404"), "{error}");
    assert_untouched(&exe);
}

#[tokio::test]
async fn a_local_build_refuses_without_a_network_call() {
    let key = key();
    let (url, requests) = serve(good(&key)).await;
    let exe = installed();

    let error = update(&url, &key.pk.to_base64(), None, &exe)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("local build"), "{error}");
    assert!(
        error
            .to_string()
            .contains("releases/latest/download/install.sh | sh"),
        "{error}"
    );
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    assert_untouched(&exe);
}

#[test]
fn the_release_key_is_a_minisign_public_key() {
    assert!(minisign_verify::PublicKey::from_base64(SWITCHBOARD_RELEASE_PUBKEY).is_ok());
}
