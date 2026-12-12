//! `switchboard update`: replace this binary with the latest GitHub release.
//!
//! A release is tagged `v<version>-<build>`, its build number counting up
//! across all releases, so a release can repeat a version. A tag without a
//! build, from before releases had one, counts as build 0.
//!
//! Each release has a `SHA256SUMS` listing its files' hashes, signed with
//! minisign under the trusted comment `switchboard <tag>`. The update checks
//! that signature against the key compiled in here, then the binary's hash,
//! before it touches the installed binary.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use minisign_verify::{PublicKey, Signature};
use sha2::{Digest, Sha256};

/// Where switchboard's releases are published.
pub const RELEASES: &str = "https://github.com/plow-pbc/switchboard/releases";

/// The minisign public key (id B22DB645F4432E80) that releases' `SHA256SUMS`
/// is signed with: the base64 line of its public key file.
pub const SWITCHBOARD_RELEASE_PUBKEY: &str =
    "RWSALkP0RbYtsrtJ/bb0ANiUzLIFhnB+N1z/vw7OcyMuqW+8CTnOImOi";

/// The release tag this binary was built as, set by the release workflow. A
/// local build has none.
pub const RELEASE_TAG: Option<&str> = option_env!("SWITCHBOARD_RELEASE_TAG");

/// What `--version` shows for a binary built as release `tag`: `0.1.0 (2)`,
/// or `0.1.0 (local)` for a local build.
pub fn version(tag: Option<&str>) -> String {
    let build = tag.map_or_else(|| "local".to_owned(), |tag| build(tag).to_string());
    format!("{} ({build})", env!("CARGO_PKG_VERSION"))
}

/// The build number of release `tag`.
fn build(tag: &str) -> u64 {
    let (_, number) = tag.rsplit_once('-').unwrap_or_default();
    number.parse().unwrap_or(0)
}

const INSTALL: &str =
    "curl -fsSL https://github.com/plow-pbc/switchboard/releases/latest/download/install.sh | sh";

/// Replace the binary at `exe`, built as release `running` (`None` for a
/// local build), with the latest release under `releases` if its build is
/// newer. Its `SHA256SUMS` must be signed with `key`. Returns what to tell
/// the user.
pub async fn update(
    releases: &str,
    key: &str,
    running: Option<&str>,
    exe: &Path,
) -> io::Result<String> {
    let Some(running) = running else {
        return Err(io::Error::other(format!(
            "this switchboard is a local build, not a release, so it can't update itself; install a release with: {INSTALL}"
        )));
    };
    let key = PublicKey::from_base64(key)
        .map_err(|_| io::Error::other("this switchboard has no valid release key"))?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .expect("the HTTP client settings are valid");

    let latest = latest_tag(&http, releases).await?;
    if build(&latest) <= build(running) {
        return Ok(format!("switchboard {running} is already up to date"));
    }

    let folder = format!("{releases}/download/{latest}");
    let sums = download(&http, &format!("{folder}/SHA256SUMS")).await?;
    let signature = download(&http, &format!("{folder}/SHA256SUMS.minisig")).await?;
    check_signature(&key, &sums, &signature, &format!("switchboard {latest}"))
        .map_err(|why| io::Error::other(format!("{folder}/SHA256SUMS {why}")))?;

    let asset = asset()?;
    let Some(hash) = listed_hash(&sums, asset) else {
        return Err(io::Error::other(format!(
            "{folder}/SHA256SUMS lists no {asset}"
        )));
    };
    let url = format!("{folder}/{asset}");
    let binary = download(&http, &url).await?;
    if hex(&Sha256::digest(&binary)) != hash {
        return Err(io::Error::other(format!(
            "{url} doesn't match its hash in SHA256SUMS"
        )));
    }

    replace(exe, &binary).map_err(|error| {
        io::Error::other(format!("could not replace {}: {error}", exe.display()))
    })?;
    Ok(format!(
        "updated switchboard from {running} to {latest}; rerun `switchboard install claude` in projects that already use the Switchboard plugin, then restart your Claude Code and Codex sessions to use it"
    ))
}

/// The release asset built for this platform.
pub fn asset() -> io::Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("switchboard-darwin-arm64"),
        ("macos", "x86_64") => Ok("switchboard-darwin-x86_64"),
        ("linux", "x86_64") => Ok("switchboard-linux-x86_64"),
        ("linux", "aarch64") => Ok("switchboard-linux-aarch64"),
        (os, arch) => Err(io::Error::other(format!(
            "switchboard has no release for {os} on {arch}"
        ))),
    }
}

/// The latest release's tag: `latest` redirects to that release's page,
/// `.../tag/<tag>`.
async fn latest_tag(http: &reqwest::Client, releases: &str) -> io::Result<String> {
    let url = format!("{releases}/latest");
    let response = http
        .head(&url)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|error| {
            io::Error::other(format!("could not reach {url}: {}", error.without_url()))
        })?;
    match response.url().path().rsplit_once("/tag/") {
        Some((_, tag)) if !tag.is_empty() => Ok(tag.to_owned()),
        _ => Err(io::Error::other(format!(
            "{url} led to {}, not a release",
            response.url()
        ))),
    }
}

async fn download(http: &reqwest::Client, url: &str) -> io::Result<Vec<u8>> {
    let failed = |error: reqwest::Error| {
        io::Error::other(format!("could not download {url}: {}", error.without_url()))
    };
    let response = http
        .get(url)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(failed)?;
    Ok(response.bytes().await.map_err(failed)?.to_vec())
}

/// Whether `signature` signs `sums` with `key` under the trusted comment
/// `comment`; if not, why, as words to follow the file's name.
fn check_signature(
    key: &PublicKey,
    sums: &[u8],
    signature: &[u8],
    comment: &str,
) -> Result<(), &'static str> {
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
        .ok_or("has a signature that can't be read")?;
    key.verify(sums, &signature, false)
        .map_err(|_| "is not signed with switchboard's release key")?;
    if signature.trusted_comment() != comment {
        return Err("is signed for another release");
    }
    Ok(())
}

/// The hash `SHA256SUMS` lists for `asset`, from its `<hash>  <file>` lines.
fn listed_hash<'a>(sums: &'a [u8], asset: &str) -> Option<&'a str> {
    let sums = std::str::from_utf8(sums).ok()?;
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once("  ")?;
        (file == asset).then_some(hash)
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Write `binary` beside `exe` and rename it over `exe`, so a failure
/// leaves `exe` as it was.
fn replace(exe: &Path, binary: &[u8]) -> io::Result<()> {
    let temp = exe.with_file_name(format!(".switchboard-update-{}", std::process::id()));
    let written = fs::write(&temp, binary)
        .and_then(|()| fs::set_permissions(&temp, fs::Permissions::from_mode(0o755)))
        .and_then(|()| fs::rename(&temp, exe));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}
