//! Keeping this program current: `platform update`, and a line once a day
//! when a newer release exists.
//!
//! A release is fetched from this program's own public repository, with no
//! token and nothing of the person's sent. What is downloaded is run as the
//! person, so it is checked against the release's `SHA256SUMS` before it
//! replaces anything, and refused if that file is missing, does not list it,
//! or differs. A copy installed by a package manager is left to it.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use reqwest::blocking::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Failure;

const REPO: &str = "run-on-platform/cli";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// How often the newest release is asked for, for the line that says there is one.
const CHECK_EVERY_SECONDS: u64 = 24 * 60 * 60;
/// That check never holds a command up for longer than this.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);
/// Far above any real binary, and low enough to bound memory.
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
pub const ENV_NO_CHECK: &str = "PLATFORM_NO_UPDATE_CHECK";

/// Where releases are listed and where they are downloaded from.
fn origins() -> (String, String) {
    // The tests stand in for both on loopback. Only a build made for testing
    // listens to this: a released program asks GitHub and nobody else.
    #[cfg(debug_assertions)]
    if let Ok(origin) = std::env::var("PLATFORM_UPDATE_TEST_ORIGIN") {
        return (origin.clone(), origin);
    }
    ("https://api.github.com".to_owned(), "https://github.com".to_owned())
}

fn client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .user_agent(concat!("platform-cli/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(timeout.min(Duration::from_secs(15)))
        .timeout(timeout)
        .build()
        .context("could not set up the HTTP client")
}

/// A release's tag as a version, or nothing if it is not plainly one: it
/// becomes part of an address, so nothing else is taken.
fn parse_tag(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

fn latest(client: &Client) -> Result<Version> {
    let (api, _) = origins();
    let response = client
        .get(format!("{api}/repos/{REPO}/releases/latest"))
        .send()
        .map_err(|cause| Failure::Network(format!("could not ask for the newest release: {cause}")))?;
    if response.status().as_u16() == 404 {
        return Err(anyhow!("no release of this program has been published yet"));
    }
    if !response.status().is_success() {
        return Err(anyhow!("asking for the newest release was answered {}", response.status()));
    }
    let answer: serde_json::Value = response.json().context("the answer about the newest release was not JSON")?;
    answer
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_tag)
        .ok_or_else(|| anyhow!("the newest release has no version this program can read"))
}

/// The release file for the machine this program was built for.
fn asset_for(version: &Version) -> Option<String> {
    // One Linux binary for each kind of processor, linked statically, whatever
    // C library this copy happens to have been built against.
    let target = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-musl"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else {
        return None;
    };
    Some(format!("platform-{version}-{target}{}", if cfg!(windows) { ".exe" } else { "" }))
}

/// Where a package manager put this program, it does the updating: replacing
/// a file under it would leave its records wrong.
pub fn package_manager_hint(path: &Path) -> Option<&'static str> {
    let lower = path.to_string_lossy().to_lowercase().replace('\\', "/");
    if lower.contains("/cellar/") || lower.contains("/homebrew/") || lower.contains("/.linuxbrew/") {
        Some("This copy was installed by Homebrew. Update it with: brew upgrade platform")
    } else if lower.contains("/scoop/") {
        Some("This copy was installed by Scoop. Update it with: scoop update platform-cli")
    } else if lower.contains("/.cargo/bin/") {
        Some("This copy was installed by cargo. Update it with: cargo install --git https://github.com/run-on-platform/cli --force")
    } else {
        None
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The checksum listed for a file in `sha256sum`'s format.
fn listed_checksum(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (hex, name) = (parts.next()?, parts.next()?.trim_start_matches('*'));
        (name == asset).then(|| hex.to_ascii_lowercase())
    })
}

fn download(client: &Client, url: &str) -> Result<Vec<u8>> {
    let response =
        client.get(url).send().map_err(|cause| Failure::Network(format!("could not download {url}: {cause}")))?;
    if !response.status().is_success() {
        return Err(anyhow!("{url} was answered {}", response.status()));
    }
    if response.content_length().is_some_and(|length| length > MAX_DOWNLOAD_BYTES) {
        return Err(anyhow!("{url} is larger than any release of this program"));
    }
    let bytes = response.bytes().with_context(|| format!("could not read {url}"))?;
    if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
        return Err(anyhow!("{url} is larger than any release of this program"));
    }
    Ok(bytes.to_vec())
}

/// Writes the new program beside the old one (so that putting it in place is
/// a rename on one disk), in a file made fresh under a name nobody could
/// have made beforehand.
fn stage(beside: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_nanos());
    let path = beside.join(format!(".platform-update-{}-{nonce}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o700);
    }
    let written = options.open(&path).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(cause) = written {
        let _ = std::fs::remove_file(&path);
        return Err(cause).with_context(|| {
            format!(
                "could not write to {}: updating needs to be able to write where the program is installed",
                beside.display()
            )
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(path)
}

/// `platform update`.
pub fn run(check_only: bool, force: bool) -> Result<()> {
    let current = Version::parse(CURRENT).context("this program's own version could not be read")?;
    let program = std::env::current_exe().context("could not tell where this program is installed")?;
    if let Some(hint) = package_manager_hint(&program) {
        println!("{hint}");
        return Ok(());
    }
    let client = client(Duration::from_secs(120))?;
    let newest = latest(&client)?;
    if check_only {
        if newest > current {
            println!("A newer version is available: {newest} (this is {current}). Run `platform update`.");
        } else {
            println!("This is the newest version ({current}).");
        }
        return Ok(());
    }
    if newest <= current && !force {
        println!("This is the newest version ({current}).");
        return Ok(());
    }
    let asset = asset_for(&newest)
        .ok_or_else(|| anyhow!("no release is built for this kind of machine; build from source instead"))?;
    let (_, downloads) = origins();
    let base = format!("{downloads}/{REPO}/releases/download/v{newest}");

    println!("Downloading {asset}");
    let bytes = download(&client, &format!("{base}/{asset}"))?;
    let sums = String::from_utf8(
        download(&client, &format!("{base}/SHA256SUMS"))
            .context("the release's checksums could not be had, so nothing was installed")?,
    )
    .map_err(|_| anyhow!("the release's checksums are not text, so nothing was installed"))?;
    let expected = listed_checksum(&sums, &asset)
        .ok_or_else(|| anyhow!("the release's checksums do not list {asset}, so nothing was installed"))?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        return Err(anyhow!("{asset} is not the file the release says it is, so nothing was installed\n  expected {expected}\n  received {actual}"));
    }
    println!("Checked against the release's SHA-256 checksum");

    let beside = program.parent().ok_or_else(|| anyhow!("could not tell where this program is installed"))?;
    let staged = stage(beside, &bytes)?;
    let replaced =
        self_replace::self_replace(&staged).with_context(|| format!("could not replace {}", program.display()));
    let _ = std::fs::remove_file(&staged);
    replaced?;
    println!("Updated from {current} to {newest}.");
    Ok(())
}

#[derive(Serialize, Deserialize, Default)]
struct Checked {
    checked_at: u64,
    latest: String,
}

/// The line to show, if what was last learned is a version newer than this one.
fn notice_for(checked: &Checked, current: &Version) -> Option<String> {
    let newest = parse_tag(&checked.latest)?;
    (newest > *current).then(|| {
        format!("\nA newer version of platform is available: {newest} (this is {current}). Run `platform update`.\n")
    })
}

/// After a command: says once there is a newer release. Asks at most once a
/// day, for at most two seconds, and never where nobody is reading (a
/// pipeline, a pipe) or where it has been turned off. Whatever goes wrong is
/// kept quiet: this is a courtesy and must never be why a command fails.
pub fn notice(dir: &Path) -> Option<String> {
    let off = |name: &str| std::env::var(name).is_ok_and(|value| !value.is_empty() && value != "0" && value != "false");
    if !std::io::stderr().is_terminal() || off(ENV_NO_CHECK) || off("CI") {
        return None;
    }
    let current = Version::parse(CURRENT).ok()?;
    let path = dir.join("update-check.json");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let mut checked: Checked =
        std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    if now.saturating_sub(checked.checked_at) > CHECK_EVERY_SECONDS {
        if let Some(newest) = client(CHECK_TIMEOUT).ok().and_then(|client| latest(&client).ok()) {
            checked.latest = newest.to_string();
        }
        // The time is kept even where the asking failed, so that a machine
        // with no way out is not held up two seconds by every command.
        checked.checked_at = now;
        if std::fs::create_dir_all(dir).is_ok() {
            let _ = std::fs::write(&path, serde_json::to_string(&checked).unwrap_or_default());
        }
    }
    notice_for(&checked, &current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_version_is_taken_for_a_tag() {
        assert_eq!(parse_tag("v1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_tag("1.2.3"), Some(Version::new(1, 2, 3)));
        assert!(parse_tag("v1.2.3-rc.1").is_some());
        assert!(parse_tag("v1.2").is_none());
        assert!(parse_tag("v1.2.3/../../evil").is_none());
        assert!(parse_tag("latest").is_none());
    }

    #[test]
    fn the_line_is_shown_only_for_something_newer() {
        let current = Version::new(1, 4, 0);
        let learned = |latest: &str| Checked { checked_at: 1, latest: latest.to_owned() };
        assert!(
            notice_for(&learned("1.10.0"), &current).unwrap().contains("1.10.0 (this is 1.4.0)"),
            "versions are compared as numbers, not text"
        );
        assert!(notice_for(&learned("1.4.0"), &current).is_none());
        assert!(notice_for(&learned("1.3.9"), &current).is_none());
        assert!(
            notice_for(&learned("1.5.0-rc.1"), &Version::new(1, 5, 0)).is_none(),
            "a release candidate is not newer than its release"
        );
        assert!(notice_for(&learned(""), &current).is_none());
        assert!(notice_for(&learned("nonsense"), &current).is_none());
    }

    #[test]
    fn a_checksum_is_found_by_the_files_exact_name() {
        let sums = "AAAA  platform-1.0.0-x86_64-unknown-linux-musl.tar.gz\nbbbb  platform-1.0.0-x86_64-unknown-linux-musl\ncccc *platform-1.0.0-x86_64-pc-windows-msvc.exe\n";
        assert_eq!(listed_checksum(sums, "platform-1.0.0-x86_64-unknown-linux-musl").as_deref(), Some("bbbb"));
        assert_eq!(listed_checksum(sums, "platform-1.0.0-x86_64-pc-windows-msvc.exe").as_deref(), Some("cccc"));
        assert_eq!(listed_checksum(sums, "platform-1.0.0-x86_64-unknown-linux-musl.tar.gz").as_deref(), Some("aaaa"));
        assert_eq!(listed_checksum(sums, "platform-1.0.0-aarch64-apple-darwin"), None);
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn a_copy_a_package_manager_installed_is_left_to_it() {
        assert!(package_manager_hint(Path::new("/opt/homebrew/bin/platform")).unwrap().contains("brew upgrade"));
        assert!(package_manager_hint(Path::new("/usr/local/Cellar/platform/1.0.0/bin/platform"))
            .unwrap()
            .contains("brew upgrade"));
        assert!(package_manager_hint(Path::new(r"C:\Users\me\scoop\apps\platform-cli\current\platform.exe"))
            .unwrap()
            .contains("scoop update"));
        assert!(package_manager_hint(Path::new("/home/me/.cargo/bin/platform")).unwrap().contains("cargo install"));
        assert!(package_manager_hint(Path::new("/home/me/.local/bin/platform")).is_none());
        assert!(package_manager_hint(Path::new(r"C:\Users\me\AppData\Local\platform\bin\platform.exe")).is_none());
    }

    #[test]
    fn there_is_a_release_file_for_every_machine_this_is_tested_on() {
        let asset = asset_for(&Version::new(1, 2, 3)).unwrap();
        assert!(asset.starts_with("platform-1.2.3-"));
        assert_eq!(asset.ends_with(".exe"), cfg!(windows));
    }
}
