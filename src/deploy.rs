//! Local project deployment. Only the platform API receives the bearer token.
use crate::{
    auth, commands,
    config::Settings,
    http::{Api, Body, Prepared},
    Failure, Globals,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::{Arg, ArgAction, ArgMatches, Command};
use reqwest::{blocking::Client, Method, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, IsTerminal, Read, Seek, Write},
    path::Path,
    time::{Duration, Instant},
};

pub fn commands(apps: Command) -> Command {
    let target = |name: &'static str| {
        Command::new(name)
            .arg(Arg::new("app").value_name("APP").help("App slug or ID"))
            .arg(Arg::new("env").long("env").value_parser(["production", "staging"]))
    };
    apps.subcommand(target("link").about("Remember an app and environment for this directory")).subcommand(
        target("deploy").about("Build and release the current directory. Use --dry-run to inspect the archive").arg(
            Arg::new("no-wait").long("no-wait").action(ArgAction::SetTrue).help("Return after queuing the deployment"),
        ),
    )
}

fn exclude(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".git"
            | ".platform"
            | ".platformignore"
            | "node_modules"
            | ".env"
            | ".next"
            | ".nuxt"
            | ".svelte-kit"
            | ".astro"
            | ".cache"
            | ".turbo"
            | ".ds_store"
            | "coverage"
            | ".ssh"
            | ".aws"
            | ".npmrc"
            | ".pypirc"
            | "credentials.json"
            | ".docker"
            | ".kube"
            | ".netrc"
            | "id_rsa"
            | "id_ed25519"
    ) || name.starts_with(".env.")
        || name.ends_with(".pem")
        || name.ends_with(".key")
}

struct Archive {
    file: File,
    bytes: u64,
    digest: String,
    files: Vec<String>,
    original: u64,
}

fn pack(root: &Path) -> Result<Archive> {
    let mut files = vec![];
    let mut original = 0u64;
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .require_git(false)
        .add_custom_ignore_filename(".platformignore")
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| e.depth() == 0 || !exclude(&e.file_name().to_string_lossy()));
    // An anonymous temporary file keeps memory bounded and is removed even on errors.
    let mut tar = tar::Builder::new(zstd::Encoder::new(tempfile::tempfile()?, 3)?);
    for item in builder.build() {
        let item = item?;
        if let Some(error) = item.error() {
            bail!("invalid ignore file: {error}");
        }
        if !item.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let name = item.path().strip_prefix(root)?;
        let path = name.to_str().context("source paths must be UTF-8")?;
        let file = File::open(item.path()).with_context(|| format!("could not open {path}"))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && !item.path().symlink_metadata()?.is_symlink(),
            "file changed while packaging: {path}"
        );
        let size = metadata.len();
        ensure!(
            files.len() < 50_000 && size <= 1024 * 1024 * 1024 - original,
            "source exceeds 50,000 files or 1 GiB. Exclude files in .platformignore"
        );
        original += size;
        let mut header = tar::Header::new_ustar();
        header.set_path(name).with_context(|| format!("path is too long for ustar: {path}"))?;
        header.set_size(size);
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        header.set_mode(if executable { 0o755 } else { 0o644 });
        header.set_cksum();
        let mut reader = file.take(size);
        tar.append(&header, &mut reader)?;
        ensure!(reader.limit() == 0, "file changed while packaging: {path}");
        files.push(path.to_owned());
    }
    ensure!(!files.is_empty(), "no files to upload");
    measure(tar.into_inner()?.finish()?, files, original)
}

fn encrypt(mut archive: Archive, recipient: &str) -> Result<Archive> {
    let public: age::pq::Recipient = recipient.parse().map_err(|_| anyhow!("invalid deployment recipient"))?;
    let encryptor = age::Encryptor::with_recipients(std::iter::once(&public as &dyn age::Recipient))?;
    let mut output = encryptor.wrap_output(tempfile::tempfile()?)?;
    io::copy(&mut archive.file, &mut output)?;
    measure(output.finish()?, archive.files, archive.original)
}

fn measure(mut file: File, files: Vec<String>, original: u64) -> Result<Archive> {
    let bytes = file.metadata()?.len();
    ensure!(bytes <= 262144000, "compressed source exceeds 250 MiB. Exclude files in .platformignore");
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    file.rewind()?;
    Ok(Archive { file, bytes, digest: format!("{:x}", hash.finalize()), files, original })
}

fn call(settings: &Settings, api: &Api, method: Method, path: &[&str], payload: Option<Value>) -> Result<Value> {
    let bearer =
        auth::bearer(settings, api, true)?.ok_or_else(|| Failure::SignIn("Run platform auth login first.".into()))?;
    let url = api.route(&path.iter().map(|v| v.to_string()).collect::<Vec<_>>(), &[])?;
    let body = match payload {
        Some(v) => Body::Json(serde_json::to_vec(&v)?),
        None => Body::None,
    };
    let response = commands::send_as(settings, api, &Prepared { method, url, body }, &bearer)?;
    let status = response.status();
    let bytes = response.bytes()?;
    if !status.is_success() {
        return Err(commands::api_failure(status, &bytes).into());
    }
    serde_json::from_slice::<Value>(&bytes)?.get("data").cloned().context("missing API data")
}

fn upload(address: &str, archive: Archive) -> Result<()> {
    let url = Url::parse(address).map_err(|_| anyhow!("invalid storage address"))?;
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "expected an HTTPS storage URL"
    );
    let client =
        Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(900)).build()?;
    let result = client
        .put(url)
        .header("If-None-Match", "*")
        .body(reqwest::blocking::Body::sized(archive.file, archive.bytes))
        .send()
        .map_err(|_| anyhow!("source upload failed. Check connectivity and try again."))?;
    ensure!(result.status().is_success(), "storage rejected the upload ({})", result.status());
    Ok(())
}

fn prompt(label: &str) -> Result<String> {
    ensure!(io::stdin().is_terminal(), "Specify APP and --env production|staging, or run platform apps link first.");
    eprint!("{label}: ");
    io::stderr().flush()?;
    let mut value = String::new();
    io::stdin().read_line(&mut value)?;
    Ok(value.trim().to_owned())
}

pub fn run(settings: &Settings, api: &Api, args: &ArgMatches, globals: &Globals, linking: bool) -> Result<()> {
    let root = std::env::current_dir()?.canonicalize()?;
    // A checked-out project cannot silently redirect deployments. Bind links
    // to the local profile, API and canonical directory outside the tree.
    let key = serde_json::to_vec(&(&settings.api_url, &settings.profile, &root))?;
    let links = settings.dir.join("links");
    let link = links.join(format!("{:x}.json", Sha256::digest(key)));
    let explicit = args.get_one::<String>("app");
    let saved = if !linking && explicit.is_none() && link.exists() {
        serde_json::from_slice(&fs::read(&link)?)?
    } else {
        Value::Null
    };
    let app = explicit.cloned().or_else(|| saved["app"].as_str().map(String::from));
    let env = args.get_one::<String>("env").cloned().or_else(|| saved["env"].as_str().map(String::from));
    if globals.dry_run && !linking {
        let source = pack(&root)?;
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"app":app,"environment":env,"files":source.files,"originalBytes":source.original,"uploadBytes":source.bytes,"sha256":source.digest})
            )?
        );
        return Ok(());
    }
    let remember = linking || app.is_none();
    let app = match app {
        Some(v) => v,
        None => prompt("App slug or ID")?,
    };
    let env = match env {
        Some(v) => v,
        None => prompt("Environment (production/staging)")?,
    };
    ensure!(matches!(env.as_str(), "production" | "staging"), "choose production or staging");
    let app = if remember {
        let details = call(settings, api, Method::GET, &["apps", &app], None)?;
        let id = details["id"].as_str().context("missing app ID")?.to_string();
        ensure!(
            details["environments"].as_array().is_some_and(|items| items.iter().any(|e| e["name"] == env)),
            "this app has no {env} environment"
        );
        let target = json!({"app":id,"env":env});
        if !globals.dry_run {
            fs::create_dir_all(&links)?;
            fs::write(link, serde_json::to_vec(&target)?)?;
        }
        if linking {
            println!("{target}");
            return Ok(());
        }
        id
    } else {
        app
    };
    let source = pack(&root)?;
    eprintln!("Deploying {} files ({} bytes) to {app} / {env}", source.files.len(), source.bytes);
    let base = ["apps", &app, "environments", &env, "deployment-uploads"];
    let key = call(settings, api, Method::GET, &base, None)?;
    let source = encrypt(source, key["recipient"].as_str().context("missing deployment recipient")?)?;
    let reservation =
        call(settings, api, Method::POST, &base, Some(json!({"bytes":source.bytes,"sha256":source.digest})))?;
    let id = reservation["id"].as_str().context("missing upload ID")?;
    let action = |name: &str| call(settings, api, Method::POST, &[base.as_slice(), &[id, name]].concat(), None);
    let start = Instant::now();
    loop {
        let signature = action("signature")?;
        if let Some(url) = signature["putUrl"].as_str() {
            upload(url, source)?;
            break;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(60),
            "the host did not provide an upload URL. Check deployment storage configuration."
        );
        std::thread::sleep(Duration::from_secs(2));
    }
    let mut deployment = action("submit")?;
    if args.get_flag("no-wait") {
        println!("{}", json!({"data":deployment}));
        return Ok(());
    }
    let mut previous = String::new();
    let mut last_status = String::new();
    loop {
        let status = deployment["status"].as_str().context("missing deployment status")?;
        if last_status != status {
            eprintln!("{id} {status}");
            last_status = status.to_owned();
        }
        let log = deployment["log"].as_str().unwrap_or_default();
        if !globals.json && log != previous {
            eprint!(
                "{}",
                log.strip_prefix(&previous)
                    .unwrap_or(log)
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .collect::<String>()
            );
            previous = log.to_owned();
        }
        if matches!(status, "succeeded" | "failed" | "cancelled") {
            if globals.json || !io::stdout().is_terminal() {
                println!("{}", json!({"data":deployment}));
            }
            ensure!(status == "succeeded", "{}", deployment["error"].as_str().unwrap_or("deployment did not complete"));
            return Ok(());
        }
        ensure!(start.elapsed() < Duration::from_secs(7200), "still waiting for {id}. Check deployment history.");
        std::thread::sleep(Duration::from_secs(2));
        deployment = call(settings, api, Method::GET, &["apps", &app, "environments", &env, "deployments", id], None)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_only_project_source_and_measures_the_actual_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/index.ts"), b"hello").unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(root.join(".platformignore"), "private.txt\n!.env\n").unwrap();
        for name in [".env", ".ENV.local", ".npmrc", "key.pem", "ignored.txt", "private.txt"] {
            fs::write(root.join(name), b"private").unwrap();
        }
        for name in [".git", "node_modules", ".next", ".platform"] {
            fs::create_dir(root.join(name)).unwrap();
            fs::write(root.join(name).join("data"), b"private").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join(".env"), root.join("link")).unwrap();
        let mut archive = pack(root).unwrap();
        let mut bytes = vec![];
        archive.file.read_to_end(&mut bytes).unwrap();
        assert_eq!(archive.bytes, bytes.len() as u64);
        assert_eq!(archive.digest, format!("{:x}", Sha256::digest(&bytes)));
        let tar = zstd::decode_all(bytes.as_slice()).unwrap();
        let paths = tar::Archive::new(&tar[..])
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(paths, [Path::new(".gitignore"), Path::new("src/index.ts")]);
        assert!(!tar.windows(7).any(|w| w == b"private"));
    }

    #[test]
    fn upload_contains_only_encrypted_source() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.js"), b"ok").unwrap();
        let key = age::pq::Identity::generate();
        let archive = pack(dir.path()).unwrap();
        let digest = archive.digest.clone();
        let mut upload = encrypt(archive, &key.to_public().to_string()).unwrap();
        let mut wire = vec![];
        upload.file.read_to_end(&mut wire).unwrap();
        assert_eq!(wire.len() as u64, upload.bytes);
        assert_eq!(format!("{:x}", Sha256::digest(&wire)), upload.digest);
        assert_eq!(format!("{:x}", Sha256::digest(age::decrypt(&key, &wire).unwrap())), digest);
        assert!(encrypt(pack(dir.path()).unwrap(), "invalid").is_err());
    }

    #[test]
    fn refuses_insecure_destination_without_printing_the_link() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("index.js"), b"ok").unwrap();
        let error = upload("http://example.test/?secret", pack(dir.path()).unwrap()).unwrap_err();
        assert!(!error.to_string().contains("secret"));
    }
}
