//! Where this program keeps what it was given: which API it talks to and
//! the credentials for it.
//!
//! Everything is in one directory of the person's own. The credentials file
//! is readable by its owner alone, is written whole and then moved into
//! place, and is only changed while a lock is held: two runs renewing a
//! browser sign-in at the same moment would otherwise each use the same
//! renewal secret, which the platform takes for theft and answers by
//! revoking the sign-in.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_API_URL: &str = "https://app.runonplatform.com";
pub const ENV_API_URL: &str = "PLATFORM_API_URL";
pub const ENV_TOKEN: &str = "PLATFORM_TOKEN";
pub const ENV_PROFILE: &str = "PLATFORM_PROFILE";
pub const ENV_CONFIG_DIR: &str = "PLATFORM_CONFIG_DIR";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credential {
    /// An API token made on the dashboard's tokens page.
    Token { token: String },
    /// What signing in through the browser gave: a secret that works for an
    /// hour and one to renew it with.
    Oauth { access_token: String, refresh_token: String, expires_at: u64, client_id: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    /// The API these credentials are for. They are sent nowhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<Credential>,
    /// The organization the credentials reach, as the API last named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Store {
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub dir: PathBuf,
    pub profile: String,
    pub api_url: String,
    /// Where the address came from, for `doctor` and `auth status` to say.
    pub api_url_from: &'static str,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|value| value.trim().to_owned()).filter(|value| !value.is_empty())
}

/// The directory everything is kept in: `PLATFORM_CONFIG_DIR`, or the
/// place each system gives a program for its settings.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = env(ENV_CONFIG_DIR) {
        return Ok(PathBuf::from(dir));
    }
    if cfg!(windows) {
        if let Some(dir) = env("APPDATA") {
            return Ok(PathBuf::from(dir).join("platform"));
        }
    }
    if let Some(dir) = env("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(dir).join("platform"));
    }
    let home = env("HOME").or_else(|| env("USERPROFILE")).ok_or_else(|| {
        anyhow!("cannot tell where your home directory is; set {ENV_CONFIG_DIR} to a directory to keep settings in")
    })?;
    Ok(PathBuf::from(home).join(".config").join("platform"))
}

/// An address as it is kept and compared: no trailing slash.
pub fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

pub fn profile_name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Which API and which profile this run is about. The address is the one
/// given on the command line, else `PLATFORM_API_URL`, else the one the
/// profile was signed in to, else the platform's own.
pub fn settings(flag_url: Option<&str>, flag_profile: Option<&str>) -> Result<Settings> {
    let dir = config_dir()?;
    let profile = flag_profile.map(str::to_owned).or_else(|| env(ENV_PROFILE)).unwrap_or_else(|| "default".to_owned());
    if !profile_name_ok(&profile) {
        return Err(anyhow!("a profile's name is letters, numbers, hyphens and underscores"));
    }
    let stored = load(&dir).ok().and_then(|store| store.profiles.get(&profile).and_then(|found| found.api_url.clone()));
    let (api_url, api_url_from) = if let Some(url) = flag_url {
        (url.to_owned(), "--api-url")
    } else if let Some(url) = env(ENV_API_URL) {
        (url, ENV_API_URL)
    } else if let Some(url) = stored {
        (url, "the profile")
    } else {
        (DEFAULT_API_URL.to_owned(), "the default")
    };
    Ok(Settings { dir, profile, api_url: normalize_url(&api_url), api_url_from })
}

pub fn credentials_path(dir: &Path) -> PathBuf {
    dir.join("credentials.json")
}

pub fn load(dir: &Path) -> Result<Store> {
    let path = credentials_path(dir);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!("{} is not as this program wrote it; move it aside and sign in again", path.display())
        }),
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(cause) => Err(cause).with_context(|| format!("could not read {}", path.display())),
    }
}

fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // On Windows the directory is under the person's own profile, which is
    // already closed to other accounts.
    options.open(path)
}

fn save(dir: &Path, store: &Store) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let path = credentials_path(dir);
    let temporary = dir.join(format!("credentials.json.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(store)?;
    let written = create_private(&temporary).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.sync_all()
    });
    if let Err(cause) = written.and_then(|()| fs::rename(&temporary, &path)) {
        let _ = fs::remove_file(&temporary);
        return Err(cause).with_context(|| format!("could not write {}", path.display()));
    }
    Ok(())
}

/// Reads the credentials, lets `change` alter them, and writes them back if
/// it says they changed, all while holding the lock: so what `change` reads
/// is what is there, and nobody else writes in between.
pub fn update<T>(dir: &Path, change: impl FnOnce(&mut Store) -> Result<(T, bool)>) -> Result<T> {
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let lock_path = dir.join("credentials.lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("could not open {}", lock_path.display()))?;
    lock.lock().with_context(|| format!("could not lock {}", lock_path.display()))?;
    let mut store = load(dir)?;
    let (value, changed) = change(&mut store)?;
    if changed {
        save(dir, &store)?;
    }
    // The lock is let go when `lock` is dropped, here.
    Ok(value)
}

/// A secret as it may be shown: what kind it is and its last four characters.
pub fn hint(secret: &str) -> String {
    let prefix: String = secret.chars().take(4).collect();
    let count = secret.chars().count();
    if count < 12 {
        return "…".to_owned();
    }
    let tail: String = secret.chars().skip(count - 4).collect();
    format!("{prefix}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("platform-cli-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn what_is_written_is_read_back_and_is_the_owners_alone() {
        let dir = scratch("roundtrip");
        let credential = Credential::Oauth {
            access_token: "oat_a".into(),
            refresh_token: "ort_b".into(),
            expires_at: 42,
            client_id: "c".into(),
        };
        update(&dir, |store| {
            store.profiles.insert(
                "default".into(),
                Profile {
                    api_url: Some("https://x.example".into()),
                    credential: Some(credential.clone()),
                    organization: None,
                },
            );
            Ok(((), true))
        })
        .unwrap();
        let read = load(&dir).unwrap();
        assert_eq!(read.profiles["default"].credential, Some(credential));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(credentials_path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Nothing is written where nothing changed.
        let before = fs::metadata(credentials_path(&dir)).unwrap().modified().unwrap();
        update(&dir, |_| Ok(((), false))).unwrap();
        assert_eq!(fs::metadata(credentials_path(&dir)).unwrap().modified().unwrap(), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_file_is_nobody_signed_in_and_a_broken_one_is_said() {
        let dir = scratch("missing");
        assert_eq!(load(&dir).unwrap(), Store::default());
        fs::create_dir_all(&dir).unwrap();
        fs::write(credentials_path(&dir), "not json").unwrap();
        assert!(load(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_secret_is_never_shown_whole() {
        let shown = hint("pat_0123456789abcdefghijklmnopqrstuvwxyzABCD");
        assert_eq!(shown, "pat_…ABCD");
        assert_eq!(hint("short"), "…");
    }

    #[test]
    fn profile_names_cannot_be_paths() {
        assert!(profile_name_ok("work-2"));
        assert!(!profile_name_ok("../x"));
        assert!(!profile_name_ok(""));
    }
}
