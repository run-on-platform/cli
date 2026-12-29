//! The program itself, run against a stand-in for the dashboard on this
//! machine: its description of the API, its sign-in endpoints and a few
//! routes. Nothing here reaches a network.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PAT: &str = "pat_0123456789abcdefghijABCDEFGHIJ0123456789";

#[derive(Default)]
struct State {
    /// Every request: method, path with query, the Authorization header, the body.
    seen: Vec<(String, String, String, String)>,
    extra_route: bool,
    registered: Vec<String>,
    /// What the token endpoint gives next, and what it accepts now.
    serial: u32,
    access: String,
    refresh: String,
    renewals: u32,
    reused: bool,
    /// How long the secret given at sign-in lasts.
    first_lasts: u64,
    /// A dashboard from before the API could check a request without making it.
    no_dry_run: bool,
    /// The release the stand-in for the program's repository offers, and
    /// whether its checksums are for some other file.
    release: Vec<u8>,
    release_tampered: bool,
}

struct Dashboard {
    base: String,
    state: Arc<Mutex<State>>,
}

fn document(extra: bool) -> Value {
    let mut paths = json!({
        "/token": { "get": { "tags": ["Token"], "summary": "What this token is", "description": "Needs the permission `organization.read`.", "parameters": [] } },
        "/apps": {
            "get": { "tags": ["Apps"], "summary": "The apps", "description": "Needs the permission `environment.read`.", "parameters": [] },
            "post": { "tags": ["Apps"], "summary": "Create an app", "x-permissions": ["project.create"], "description": "Needs the permission `project.create`.", "parameters": [], "requestBody": { "content": { "application/json": { "schema": {
                "type": "object", "properties": { "name": { "type": "string" }, "valkey": { "type": "boolean" } }, "required": ["name"] } } } } }
        },
        "/apps/{appId}/environments/{environment}/backups": { "get": { "tags": ["Apps / Backups"], "summary": "List backups" }, "post": { "summary": "Take a backup" } },
        "/apps/{appId}/environments/{environment}/backups/{backupId}": { "get": { "summary": "Get a backup" } },
        "/apps/{appId}/environments/staging": { "put": { "summary": "Create staging" } },
        "/apps/{appId}": { "delete": { "tags": ["Apps"], "summary": "Delete an app", "description": "", "parameters": [] }, "get": { "tags": ["Apps"], "summary": "One app", "description": "", "parameters": [] } },
        "/sandboxes/{sandbox}/files": { "get": { "tags": ["Sandboxes"], "summary": "Read a file", "description": "", "parameters": [{ "name": "path", "in": "query", "schema": { "type": "string" } }] } }
    });
    if extra {
        paths["/widgets"] = json!({ "get": { "tags": ["Widgets"], "summary": "Added after the program was built", "description": "", "parameters": [] } });
    }
    json!({ "openapi": "3.1.0", "paths": paths })
}

/// The release file for the machine the tests run on, as the release workflow names it.
fn release_asset() -> String {
    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        other => panic!("no release is built for {other:?}"),
    };
    format!("platform-9.9.9-{target}{}", std::env::consts::EXE_SUFFIX)
}

fn answer(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) {
    answer_with(stream, status, kind, "", body);
}

fn answer_with(stream: &mut TcpStream, status: &str, kind: &str, more: &str, body: &[u8]) {
    let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nx-request-id: req_test\r\n{more}connection: close\r\n\r\n", body.len());
    let _ = stream.write_all(body);
}

fn handle(mut stream: TcpStream, base: &str, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let mut body = vec![0u8; headers.get("content-length").and_then(|length| length.parse().ok()).unwrap_or(0)];
    reader.read_exact(&mut body).unwrap();
    let body = String::from_utf8_lossy(&body).into_owned();
    let authorization = headers.get("authorization").cloned().unwrap_or_default();
    let mut state = state.lock().unwrap();
    state.seen.push((method.clone(), target.clone(), authorization.clone(), body.clone()));
    let path = target.split('?').next().unwrap_or_default();
    let json_answer = |stream: &mut TcpStream, status: &str, value: Value| {
        answer(stream, status, "application/json", value.to_string().as_bytes())
    };
    let form: HashMap<String, String> = reqwest::Url::parse(&format!("http://x/?{body}"))
        .map(|url| url.query_pairs().into_owned().collect())
        .unwrap_or_default();

    match (method.as_str(), path) {
        ("GET", "/healthz") => answer(&mut stream, "200 OK", "text/plain", b"ok"),
        ("GET", "/repos/run-on-platform/cli/releases/latest") => {
            json_answer(&mut stream, "200 OK", json!({ "tag_name": "v9.9.9" }))
        }
        ("GET", download) if download.starts_with("/run-on-platform/cli/releases/download/v9.9.9/") => {
            let file = download.rsplit('/').next().unwrap_or_default();
            if file == "SHA256SUMS" {
                let listed = if state.release_tampered { b"something else".to_vec() } else { state.release.clone() };
                let sum: String = Sha256::digest(&listed).iter().map(|byte| format!("{byte:02x}")).collect();
                answer(&mut stream, "200 OK", "text/plain", format!("{sum}  {}\n", release_asset()).as_bytes());
            } else if file == release_asset() {
                answer(&mut stream, "200 OK", "application/octet-stream", &state.release.clone());
            } else {
                answer(&mut stream, "404 Not Found", "text/plain", b"no");
            }
        }
        ("GET", "/api/v1/openapi.json") => json_answer(&mut stream, "200 OK", document(state.extra_route)),
        ("GET", "/.well-known/oauth-authorization-server") => json_answer(
            &mut stream,
            "200 OK",
            json!({ "issuer": base, "authorization_endpoint": format!("{base}/oauth/authorize"), "token_endpoint": format!("{base}/oauth/token"), "registration_endpoint": format!("{base}/oauth/register") }),
        ),
        ("POST", "/oauth/register") => {
            let sent: Value = serde_json::from_str(&body).unwrap();
            state.registered =
                sent["redirect_uris"].as_array().unwrap().iter().map(|uri| uri.as_str().unwrap().to_owned()).collect();
            json_answer(&mut stream, "201 Created", json!({ "client_id": "client_1" }));
        }
        ("POST", "/oauth/token") => {
            let grant = form.get("grant_type").map(String::as_str);
            let lasts = if grant == Some("authorization_code") {
                // The code is the challenge the sign-in began with: only the
                // verifier it was made from exchanges it.
                let challenge = URL_SAFE_NO_PAD
                    .encode(Sha256::digest(form.get("code_verifier").cloned().unwrap_or_default().as_bytes()));
                if form.get("code") != Some(&challenge)
                    || form.get("client_id").map(String::as_str) != Some("client_1")
                    || !state.registered.contains(form.get("redirect_uri").unwrap_or(&String::new()))
                {
                    return json_answer(&mut stream, "400 Bad Request", json!({ "error": "invalid_grant" }));
                }
                state.first_lasts
            } else {
                if form.get("refresh_token") != Some(&state.refresh) {
                    // A renewal secret used a second time ends the sign-in.
                    state.reused = true;
                    return json_answer(&mut stream, "400 Bad Request", json!({ "error": "invalid_grant" }));
                }
                state.renewals += 1;
                3600
            };
            state.serial += 1;
            state.access = format!("oat_{:0>40}", state.serial);
            state.refresh = format!("ort_{:0>40}", state.serial);
            json_answer(
                &mut stream,
                "200 OK",
                json!({ "access_token": state.access, "token_type": "Bearer", "expires_in": lasts, "refresh_token": state.refresh }),
            );
        }
        (_, api) if api.starts_with("/api/v1/") => {
            let good = authorization == format!("Bearer {PAT}")
                || (!state.access.is_empty() && authorization == format!("Bearer {}", state.access));
            if !good {
                return json_answer(
                    &mut stream,
                    "401 Unauthorized",
                    json!({ "error": { "code": "unauthenticated", "message": "This API token is not valid.", "requestId": "req_test" } }),
                );
            }
            if method == "POST" && api.contains("/deployment-uploads/dpl_test/") {
                if headers.get("content-type").map(String::as_str) != Some("application/json") || !body.is_empty() {
                    return answer(&mut stream, "403 Forbidden", "text/plain", b"Expected an empty JSON request");
                }
                return json_answer(&mut stream, "200 OK", json!({"data": {"id":"dpl_test"}}));
            }
            // A dry run: checked as the request would be, marked as one, and nothing done.
            if let Some(route) = api.strip_prefix("/api/v1/dry-run").filter(|_| !state.no_dry_run) {
                let marked = |stream: &mut TcpStream, status: &str, value: Value| {
                    answer_with(stream, status, "application/json", "x-dry-run: true\r\n", value.to_string().as_bytes())
                };
                let named = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|sent| sent.get("name").and_then(Value::as_str).map(str::to_owned));
                return match (method.as_str(), route) {
                    ("POST", "/apps") if named.as_deref() == Some("taken by the rules") => marked(
                        &mut stream,
                        "403 Forbidden",
                        json!({ "error": { "code": "forbidden", "message": "This token does not have the permission this needs: project.create.", "requestId": "req_test" } }),
                    ),
                    ("POST", "/apps") | ("DELETE", "/apps/shop") | ("PUT", "/sandboxes/sb_1/files") => {
                        marked(&mut stream, "200 OK", json!({ "dryRun": true, "data": null }))
                    }
                    _ => marked(
                        &mut stream,
                        "404 Not Found",
                        json!({ "error": { "code": "not_found", "message": "Not found.", "requestId": "req_test" } }),
                    ),
                };
            }
            match (method.as_str(), &api["/api/v1".len()..]) {
                ("GET", "/token") => json_answer(
                    &mut stream,
                    "200 OK",
                    json!({ "data": { "organization": { "slug": "acme", "name": "Acme" }, "permissions": ["environment.read", "organization.read"], "allApps": true, "appIds": null, "address": "127.0.0.1" } }),
                ),
                ("GET", "/apps/shop/environments/staging/backups") => {
                    json_answer(&mut stream, "200 OK", json!({ "data": { "backups": [] } }))
                }
                ("PUT", "/apps/shop/environments/staging") => {
                    json_answer(&mut stream, "201 Created", json!({ "data": { "name": "staging" } }))
                }
                ("GET", "/apps") => {
                    json_answer(&mut stream, "200 OK", json!({ "data": [{ "slug": "shop", "name": "Shop" }] }))
                }
                ("POST", "/apps") => json_answer(
                    &mut stream,
                    "201 Created",
                    json!({ "data": { "received": serde_json::from_str::<Value>(&body).unwrap() } }),
                ),
                ("DELETE", "/apps/shop") => json_answer(&mut stream, "200 OK", json!({ "data": null })),
                ("GET", "/apps/missing") => json_answer(
                    &mut stream,
                    "404 Not Found",
                    json!({ "error": { "code": "not_found", "message": "Not found.", "requestId": "req_test" } }),
                ),
                ("GET", "/widgets") if state.extra_route => {
                    json_answer(&mut stream, "200 OK", json!({ "data": [{ "id": "w1" }] }))
                }
                ("GET", "/sandboxes/sb_1/files") => {
                    answer(&mut stream, "200 OK", "application/octet-stream", b"\x00\x01file\xff")
                }
                _ => json_answer(
                    &mut stream,
                    "404 Not Found",
                    json!({ "error": { "code": "not_found", "message": "There is nothing at this address.", "requestId": "req_test" } }),
                ),
            }
        }
        _ => answer(&mut stream, "404 Not Found", "text/plain", b"no"),
    }
}

fn dashboard() -> Dashboard {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let state = Arc::new(Mutex::new(State { first_lasts: 3600, ..State::default() }));
    let (for_thread, base_for_thread) = (state.clone(), base.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (state, base) = (for_thread.clone(), base_for_thread.clone());
            std::thread::spawn(move || handle(stream, &base, &state));
        }
    });
    Dashboard { base, state }
}

impl Dashboard {
    fn seen(&self, method: &str, path: &str) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(m, p, _, _)| m == method && p.split('?').next() == Some(path))
            .map(|(_, _, authorization, body)| (authorization.clone(), body.clone()))
            .collect()
    }
}

struct Home(PathBuf);
impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("platform-cli-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Home(dir)
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn platform(home: &Home, dashboard: &Dashboard) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_platform"));
    command
        .env("PLATFORM_CONFIG_DIR", &home.0)
        .env("PLATFORM_API_URL", &dashboard.base)
        .env_remove("PLATFORM_TOKEN")
        .env_remove("PLATFORM_PROFILE");
    for proxy in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env_remove(proxy);
    }
    command.stdin(Stdio::null());
    command
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn run(command: &mut Command) -> (i32, String, String) {
    let Output { status, stdout, stderr } = command.output().unwrap();
    (status.code().unwrap_or(-1), text(&stdout), text(&stderr))
}

/// Signs in as a person would: reads the address the program prints, and
/// comes back to it as the browser would after they agree.
fn sign_in(home: &Home, dashboard: &Dashboard) {
    let mut child = platform(home, dashboard)
        .args(["auth", "login", "--no-browser"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let address = loop {
        let mut line = String::new();
        assert!(stderr.read_line(&mut line).unwrap() > 0, "the program ended before it said where to sign in");
        if line.trim().starts_with("http") {
            break reqwest::Url::parse(line.trim()).unwrap();
        }
    };
    assert_eq!(address.path(), "/oauth/authorize");
    let asked: HashMap<String, String> = address.query_pairs().into_owned().collect();
    assert_eq!(asked["response_type"], "code");
    assert_eq!(asked["code_challenge_method"], "S256");
    assert_eq!(asked["client_id"], "client_1");
    assert!(asked["redirect_uri"].starts_with("http://127.0.0.1:"));
    let back = |query: &str| {
        let mut stream =
            TcpStream::connect(asked["redirect_uri"].trim_start_matches("http://").split('/').next().unwrap()).unwrap();
        write!(stream, "GET /callback?{query} HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
        let mut said = String::new();
        let _ = stream.read_to_string(&mut said);
        said
    };
    // Something else on this machine asking the port, without what the sign-in began with, is not the answer.
    back("code=stolen&state=guess");
    let said = back(&format!("code={}&state={}&iss={}", asked["code_challenge"], asked["state"], dashboard.base));
    assert!(said.contains("200 OK") && !said.contains(&asked["state"]), "the page says nothing it was sent");
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success(), "{}", text(&done.stdout));
    assert!(text(&done.stdout).contains("Signed in to Acme (acme)"));
}

#[test]
fn commands_come_from_the_api_and_a_route_added_later_is_a_command_at_once() {
    let (home, dashboard) = (Home::new("added"), dashboard());
    let (status, out, _) = run(platform(&home, &dashboard).args(["operations"]));
    assert_eq!(status, 0);
    assert!(out.contains("platform apps get <appId>") && out.contains("GET /apps/{appId}"));
    assert!(!out.contains("widgets"));
    // The copy kept is used: nothing is asked for again.
    run(platform(&home, &dashboard).args(["apps", "--help"]));
    assert_eq!(dashboard.seen("GET", "/api/v1/openapi.json").len(), 1);

    // The API gains a route. The same program, with its hour-old copy, is asked for it.
    dashboard.state.lock().unwrap().extra_route = true;
    let (status, out, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["widgets", "--json"]));
    assert_eq!(status, 0, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!([{ "id": "w1" }]));
    assert_eq!(dashboard.seen("GET", "/api/v1/openapi.json").len(), 2);

    // What does not exist is still said to be unknown, after asking once.
    let (status, _, err) = run(platform(&home, &dashboard).args(["gadgets"]));
    assert_eq!(status, 2);
    assert!(err.contains("unrecognized subcommand"));
}

#[test]
fn a_dry_run_asks_the_api_whether_it_would_and_carries_nothing_out() {
    let (home, dashboard) = (Home::new("dry"), dashboard());
    let (status, out, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "apps",
        "create",
        "--name",
        "Shop",
        "--valkey",
        "--dry-run",
    ]));
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("nothing was done"));
    assert!(out.contains(&format!("POST {}/api/v1/apps", dashboard.base)));
    assert!(out.contains("\"name\": \"Shop\"") && out.contains("\"valkey\": true"));
    assert!(out.contains("Needs the permission: project.create"));
    assert!(out.contains("The API checked this and would let it through"));
    assert!(out.contains("pat_…6789") && !out.contains(PAT), "the token is never shown whole");
    // It was asked with the token and the body, at the address that carries nothing out.
    assert_eq!(
        dashboard.seen("POST", "/api/v1/dry-run/apps"),
        [(format!("Bearer {PAT}"), r#"{"name":"Shop","valkey":true}"#.to_owned())]
    );

    // What the API would refuse is said in the API's own words, and is not a success.
    let (status, out, _) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "apps",
        "create",
        "--name",
        "taken by the rules",
        "--dry-run",
    ]));
    assert_eq!(status, 1);
    assert!(out.contains("would refuse it") && out.contains("project.create") && out.contains("request id req_test"));
    let (status, out, _) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "apps",
        "delete",
        "gone",
        "--dry-run",
        "--json",
    ]));
    assert_eq!(status, 1);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["api"]["verdict"], json!("refused"));

    // What is known here to be wrong is said without asking.
    let (status, out, _) =
        run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["apps", "create", "--dry-run", "--json"]));
    assert_eq!(status, 2);
    let shown: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown["problems"], json!(["the API requires --name and it was not given"]));
    assert_eq!(shown["api"]["verdict"], json!("not_asked"));

    // Deleting is checked without being asked "are you sure", since nothing is deleted.
    let (status, out, _) =
        run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["apps", "delete", "shop", "--dry-run"]));
    assert_eq!(status, 0);
    assert!(out.contains("DELETE") && out.contains("would let it through"));
    // A file is not sent to be checked.
    let file = home.0.join("upload.bin");
    std::fs::create_dir_all(&home.0).unwrap();
    std::fs::write(&file, b"contents").unwrap();
    let (status, out, _) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "api",
        "PUT",
        "/sandboxes/sb_1/files",
        "--upload",
        file.to_str().unwrap(),
        "--dry-run",
    ]));
    assert_eq!(status, 0);
    assert!(out.contains("(8 bytes of the file)"));
    assert_eq!(
        dashboard.seen("PUT", "/api/v1/dry-run/sandboxes/sb_1/files"),
        [(format!("Bearer {PAT}"), String::new())]
    );

    // Nobody signed in: shown, and the API is not asked.
    let (status, out, _) = run(platform(&home, &dashboard).args(["apps", "create", "--name", "Shop", "--dry-run"]));
    assert_eq!(status, 0);
    assert!(out.contains("was not asked, since nobody is signed in"));

    let state = dashboard.state.lock().unwrap();
    assert!(
        state.seen.iter().all(|(_, path, _, _)| path == "/api/v1/openapi.json" || path.starts_with("/api/v1/dry-run/")),
        "nothing was asked for but the description and dry runs: {:?}",
        state.seen
    );
}

#[test]
fn a_dry_run_against_an_api_that_has_none_does_nothing_and_says_so() {
    let (home, dashboard) = (Home::new("olddry"), dashboard());
    dashboard.state.lock().unwrap().no_dry_run = true;
    let (status, out, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "apps",
        "create",
        "--name",
        "Shop",
        "--dry-run",
    ]));
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("cannot check a request without carrying it out"));
    assert!(!out.contains("would let it through") && !out.contains("would refuse"));
    // The old API found nothing at the address: the app was not made.
    assert!(dashboard.seen("POST", "/api/v1/apps").is_empty());
}

#[test]
fn a_token_in_the_environment_is_sent_and_the_answer_is_shown() {
    let (home, dashboard) = (Home::new("env"), dashboard());
    let (status, out, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "apps",
        "create",
        "--name",
        "Shop",
        "--valkey=false",
    ]));
    assert_eq!(status, 0, "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({ "received": { "name": "Shop", "valkey": false } })
    );
    assert_eq!(
        dashboard.seen("POST", "/api/v1/apps"),
        [(format!("Bearer {PAT}"), r#"{"name":"Shop","valkey":false}"#.to_owned())]
    );

    // The same route by its address.
    let (status, out, _) =
        run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["api", "get", "/api/v1/apps"]));
    assert_eq!(status, 0);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!([{ "slug": "shop", "name": "Shop" }]));

    // What the API says went wrong is what is said, with the request to ask about.
    let (status, _, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["apps", "get", "missing"]));
    assert_eq!(status, 1);
    assert!(err.contains("Not found.") && err.contains("request id req_test"));

    // Debugging says the request and never the token.
    let (_, _, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["apps", "list", "--debug"]));
    assert!(err.contains("> GET") && err.contains("< 200 OK") && !err.contains("pat_"));

    // Nothing kept on disk by any of that.
    assert!(!home.0.join("credentials.json").exists());
}

#[test]
fn a_saved_token_is_checked_kept_private_and_sent_only_where_it_was_made_for() {
    let (home, dashboard, elsewhere) = (Home::new("saved"), dashboard(), dashboard());
    let give = |token: &str| {
        let mut child = platform(&home, &dashboard)
            .args(["auth", "token"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(format!("{token}\n").as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };
    // One the API refuses is not kept.
    let refused = give("pat_ffffffffffffffffffffffffffffffffffffffff");
    assert_eq!(refused.status.code(), Some(3));
    assert!(!home.0.join("credentials.json").exists());
    assert_eq!(give("hello").status.code(), Some(2));

    let saved = give(PAT);
    assert!(saved.status.success(), "{}", text(&saved.stderr));
    assert!(text(&saved.stdout).contains("Acme (acme)") && !text(&saved.stdout).contains(PAT));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(home.0.join("credentials.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let (status, out, _) = run(platform(&home, &dashboard).args(["apps", "list", "--json"]));
    assert_eq!(status, 0);
    assert!(out.contains("shop"));
    let (_, out, _) = run(platform(&home, &dashboard).args(["auth", "status"]));
    assert!(out.contains("pat_…6789") && out.contains("Acme (acme)") && !out.contains(PAT));

    // Pointed at another address, the token kept for this one stays here.
    let (status, _, err) = run(platform(&home, &dashboard).args(["--api-url", &elsewhere.base, "apps", "list"]));
    assert_eq!(status, 3, "{err}");
    assert!(elsewhere.state.lock().unwrap().seen.iter().all(|(_, _, authorization, _)| authorization.is_empty()));

    let (status, _, _) = run(platform(&home, &dashboard).args(["auth", "logout"]));
    assert_eq!(status, 0);
    assert_eq!(run(platform(&home, &dashboard).args(["apps", "list"])).0, 3);
}

#[test]
fn signing_in_through_the_browser_works_and_is_renewed_once_however_many_run_at_once() {
    let (home, dashboard) = (Home::new("browser"), dashboard());
    // The secret given at sign-in has already run out, so the next command must renew it.
    dashboard.state.lock().unwrap().first_lasts = 0;
    sign_in(&home, &dashboard);
    assert!(std::fs::read_to_string(home.0.join("credentials.json")).unwrap().contains("ort_"));

    let running: Vec<_> = (0..6)
        .map(|_| {
            platform(&home, &dashboard)
                .args(["apps", "list", "--json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in running {
        let done = child.wait_with_output().unwrap();
        assert!(done.status.success(), "{}", text(&done.stderr));
        assert!(text(&done.stdout).contains("shop"));
    }
    let state = dashboard.state.lock().unwrap();
    assert_eq!(state.renewals, 1, "six runs at once renew once between them");
    assert!(!state.reused, "a renewal secret was never used twice");
    let current = format!("Bearer {}", state.access);
    assert!(state
        .seen
        .iter()
        .filter(|(_, path, _, _)| path == "/api/v1/apps")
        .all(|(_, _, authorization, _)| *authorization == current));
}

#[test]
fn a_sign_in_that_has_ended_says_to_sign_in_again() {
    let (home, dashboard) = (Home::new("ended"), dashboard());
    dashboard.state.lock().unwrap().first_lasts = 0;
    sign_in(&home, &dashboard);
    // Revoked on the tokens page: the renewal secret no longer works.
    dashboard.state.lock().unwrap().refresh = "ort_gone".to_owned();
    let (status, _, err) = run(platform(&home, &dashboard).args(["apps", "list"]));
    assert_eq!(status, 3);
    assert!(err.contains("platform auth login"), "{err}");
}

#[test]
fn deleting_asks_first_and_a_file_is_saved_as_it_came() {
    let (home, dashboard) = (Home::new("delete"), dashboard());
    let (status, _, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["apps", "delete", "shop"]));
    assert_eq!(status, 2);
    assert!(err.contains("--yes"));
    assert!(dashboard.seen("DELETE", "/api/v1/apps/shop").is_empty(), "nothing was deleted without being told to");
    let (status, _, _) =
        run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["apps", "delete", "shop", "--yes"]));
    assert_eq!(status, 0);
    assert_eq!(dashboard.seen("DELETE", "/api/v1/apps/shop").len(), 1);

    let saved = home.0.join("download.bin");
    let (status, _, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args([
        "sandboxes",
        "files",
        "sb_1",
        "--path",
        "/tmp/x",
        "--out",
        saved.to_str().unwrap(),
    ]));
    assert_eq!(status, 0, "{err}");
    assert_eq!(std::fs::read(&saved).unwrap(), b"\x00\x01file\xff");
    // Without a file to write to, the bytes go to standard output untouched.
    let printed =
        platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["sandboxes", "files", "sb_1"]).output().unwrap();
    assert_eq!(printed.stdout, b"\x00\x01file\xff");
}

#[test]
fn the_doctor_says_what_is_wrong_and_what_is_right() {
    let (home, dashboard) = (Home::new("doctor"), dashboard());
    let (status, out, _) = run(platform(&home, &dashboard).args(["doctor"]));
    assert_eq!(status, 1);
    assert!(out.contains("FAIL  credentials") && out.contains("platform auth login"));

    let (status, out, _) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["doctor"]));
    assert_eq!(status, 0, "{out}");
    assert!(out.contains("accepted: Acme (acme), 2 permissions, every app") && out.contains("Everything looks right."));
    assert!(!out.contains(PAT));

    let (status, out, _) =
        run(platform(&home, &dashboard).env("PLATFORM_TOKEN", "\"pat_quoted\"").args(["doctor", "auth", "--json"]));
    assert_eq!(status, 1);
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["ok"], json!(false));
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["check"] == "token" && check["state"] == "fail"));

    // Nothing listening: the first thing wrong is the connection, and the rest is not guessed at.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (status, out, _) = run(platform(&home, &dashboard)
        .env("PLATFORM_API_URL", format!("http://127.0.0.1:{closed}"))
        .env("PLATFORM_TOKEN", PAT)
        .args(["doctor"]));
    assert_eq!(status, 1);
    assert!(out.contains("FAIL  connection") && !out.contains("api description"));

    // A token is never sent over plain HTTP to another machine.
    let (status, _, err) = run(platform(&home, &dashboard)
        .env("PLATFORM_API_URL", "http://example.com")
        .env("PLATFORM_TOKEN", PAT)
        .args(["apps", "list"]));
    assert_eq!(status, 2);
    assert!(err.contains("plain HTTP"));
}

#[test]
fn updating_replaces_the_program_only_with_what_the_release_vouches_for() {
    let (home, releases) = (Home::new("update"), dashboard());
    releases.state.lock().unwrap().release = b"the next version of the program".to_vec();
    // A copy of the program of its own, since updating replaces the file it is run from.
    std::fs::create_dir_all(home.0.join("bin")).unwrap();
    let installed = home.0.join("bin").join(format!("platform{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_platform"), &installed).unwrap();
    let original = std::fs::read(&installed).unwrap();
    let update = |arguments: &[&str]| {
        let mut command = Command::new(&installed);
        command
            .env("PLATFORM_CONFIG_DIR", &home.0)
            .env("PLATFORM_UPDATE_TEST_ORIGIN", &releases.base)
            .env_remove("PLATFORM_TOKEN")
            .stdin(Stdio::null())
            .arg("update")
            .args(arguments);
        run(&mut command)
    };

    let (status, out, err) = update(&["--check"]);
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("A newer version is available: 9.9.9"));
    assert_eq!(std::fs::read(&installed).unwrap(), original, "looking changes nothing");

    // A download that is not the file the release's checksums are for is not installed.
    releases.state.lock().unwrap().release_tampered = true;
    let (status, _, err) = update(&[]);
    assert_eq!(status, 1);
    assert!(err.contains("nothing was installed"), "{err}");
    assert_eq!(std::fs::read(&installed).unwrap(), original);
    assert_eq!(std::fs::read_dir(home.0.join("bin")).unwrap().count(), 1, "nothing is left beside the program");

    releases.state.lock().unwrap().release_tampered = false;
    let (status, out, err) = update(&[]);
    assert_eq!(status, 0, "{err}");
    assert!(out.contains("Checked against the release's SHA-256 checksum") && out.contains("to 9.9.9"));
    assert_eq!(std::fs::read(&installed).unwrap(), b"the next version of the program");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o111,
            0o111,
            "what was put in place can be run"
        );
    }
    // Nothing of the person's went with any of it.
    assert!(releases.state.lock().unwrap().seen.iter().all(|(_, _, authorization, _)| authorization.is_empty()));
}

#[test]
fn app_commands_select_the_right_environment_and_never_guess() {
    let (home, dashboard) = (Home::new("apps"), dashboard());
    let call = |args: &[&str]| run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(args));
    assert_eq!(call(&["apps", "backups", "list", "shop"]).0, 2);
    assert_eq!(call(&["apps", "backups", "list", "shop", "--env", "prod"]).0, 2);
    assert_eq!(call(&["apps", "delete", "shop", "--env", "staging", "--yes"]).0, 2);
    assert!(dashboard.seen("DELETE", "/api/v1/apps/shop").is_empty());
    for args in [vec!["apps", "backups", "list", "shop", "--env", "staging"], vec!["apps", "staging", "create", "shop"]]
    {
        let (status, _, err) = call(&args);
        assert_eq!(status, 0, "{err}");
    }
    assert_eq!(dashboard.seen("GET", "/api/v1/apps/shop/environments/staging/backups").len(), 1);
    assert_eq!(dashboard.seen("PUT", "/api/v1/apps/shop/environments/staging").len(), 1);
}

#[test]
fn local_deploy_preview_never_reserves_or_uploads() {
    let (home, dashboard) = (Home::new("local-preview"), dashboard());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.php"), "hello").unwrap();
    std::fs::write(dir.path().join(".env"), "private").unwrap();
    let (code, out, err) = run(platform(&home, &dashboard).current_dir(dir.path()).args([
        "apps",
        "deploy",
        "shop",
        "--env",
        "staging",
        "--dry-run",
    ]));
    assert_eq!(code, 0, "{err}");
    let preview: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(preview["files"], json!(["index.php"]));
    assert_eq!(preview["originalBytes"], 5);
    assert!(dashboard.seen("POST", "/apps/shop/environments/staging/deployment-uploads").is_empty());
}

#[test]
fn bodyless_deployment_actions_send_the_api_content_type() {
    let (home, dashboard) = (Home::new("empty-json"), dashboard());
    for action in ["signature", "submit"] {
        let path = format!("/api/v1/apps/shop/environments/staging/deployment-uploads/dpl_test/{action}");
        let (status, _, err) = run(platform(&home, &dashboard).env("PLATFORM_TOKEN", PAT).args(["api", "post", &path]));
        assert_eq!(status, 0, "{err}");
        assert_eq!(dashboard.seen("POST", &path).len(), 1);
    }
}
