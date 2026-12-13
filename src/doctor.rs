//! `platform doctor`: looks at each thing a command depends on, in the order
//! a request meets them, and says which one is wrong and what to do.
//!
//! It changes nothing but a browser sign-in's secret, which it renews as any
//! command would, and it never prints a token.

use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use serde_json::Value;

use crate::auth;
use crate::config::{self, Credential, Settings};
use crate::http::{Api, Body, Prepared};
use crate::spec;
use crate::Failure;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Ok,
    Warn,
    Fail,
}

struct Check {
    state: State,
    name: &'static str,
    detail: String,
    hint: Option<String>,
}

fn ok(name: &'static str, detail: impl Into<String>) -> Check {
    Check { state: State::Ok, name, detail: detail.into(), hint: None }
}
fn warn(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Check {
    Check { state: State::Warn, name, detail: detail.into(), hint: Some(hint.into()) }
}
fn fail(name: &'static str, detail: impl Into<String>, hint: impl Into<String>) -> Check {
    Check { state: State::Fail, name, detail: detail.into(), hint: Some(hint.into()) }
}

/// This program, and where it keeps things.
fn environment(settings: &Settings) -> Vec<Check> {
    let mut checks = vec![ok(
        "version",
        format!("platform {} on {} {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH),
    )];
    checks.push(ok("api address", format!("{} (from {})", settings.api_url, settings.api_url_from)));
    let path = config::credentials_path(&settings.dir);
    match std::fs::metadata(&path) {
        Err(_) => checks.push(ok("settings", format!("{} (no credentials kept yet)", settings.dir.display()))),
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    checks.push(fail(
                        "settings",
                        format!("{} can be read by other accounts on this machine (mode {mode:o})", path.display()),
                        format!("chmod 600 \"{}\"", path.display()),
                    ));
                } else {
                    checks.push(ok("settings", format!("{} (yours alone)", path.display())));
                }
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                checks.push(ok("settings", format!("{}", path.display())));
            }
        }
    }
    if let Err(cause) = config::load(&settings.dir) {
        checks.push(fail("credentials file", format!("{cause:#}"), "Move the file aside and sign in again."));
    }
    let proxies: Vec<String> = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .filter(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()))
        .map(|name| (*name).to_owned())
        .collect();
    if !proxies.is_empty() {
        // The value may hold a proxy's password, so only the name is said.
        checks.push(warn(
            "proxy",
            format!("requests go through the proxy set in {}", proxies.join(", ")),
            "If the connection fails below, try without it, or set NO_PROXY for the API's address.",
        ));
    }
    checks
}

/// Whether the API's address can be found and reached, a step at a time.
fn network(settings: &Settings, api: &Api) -> Vec<Check> {
    let mut checks = Vec::new();
    let Ok(url) = reqwest::Url::parse(&settings.api_url) else { return checks };
    let host = url.host_str().unwrap_or_default().to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let started = Instant::now();
    let addresses: Vec<std::net::SocketAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(found) => found.collect(),
        Err(cause) => {
            checks.push(fail(
                "name lookup",
                format!("{host} could not be found: {cause}"),
                "Check the address for a typing mistake, and that this machine has a network connection and DNS.",
            ));
            return checks;
        }
    };
    checks.push(ok(
        "name lookup",
        format!(
            "{host} is {} ({} ms)",
            addresses.iter().map(|address| address.ip().to_string()).collect::<Vec<_>>().join(", "),
            started.elapsed().as_millis()
        ),
    ));
    let started = Instant::now();
    let reached = addresses
        .iter()
        .find_map(|address| TcpStream::connect_timeout(address, Duration::from_secs(8)).ok().map(|_| *address));
    match reached {
        Some(address) => {
            checks.push(ok("connection", format!("{address} answers ({} ms)", started.elapsed().as_millis())))
        }
        None => {
            checks.push(fail(
                "connection",
                format!("nothing answers at {host}:{port}"),
                "A firewall or proxy may be in the way, or the dashboard is not running at that address.",
            ));
            return checks;
        }
    }
    let started = Instant::now();
    match api.get_public("/healthz") {
        Ok(response) => {
            let took = started.elapsed().as_millis();
            let status = response.status();
            if let Some(skew) = response.headers().get("date").and_then(|value| value.to_str().ok()).and_then(|value| httpdate::parse_http_date(value).ok()).map(|theirs| {
                let ours = SystemTime::now();
                ours.duration_since(theirs).or_else(|_| theirs.duration_since(ours)).map_or(0, |apart| apart.as_secs())
            }) {
                if skew > 120 {
                    checks.push(warn("clock", format!("this machine's clock and the API's are {skew} seconds apart"), "Set this machine's clock: a browser sign-in is renewed by it."));
                } else {
                    checks.push(ok("clock", "agrees with the API's"));
                }
            }
            if status.is_success() {
                checks.push(ok(if url.scheme() == "https" { "tls and http" } else { "http" }, format!("the dashboard answers ({took} ms)")));
            } else {
                checks.push(warn("http", format!("the address answers, but its health check says {status}"), "The dashboard may be starting or unwell; try again shortly."));
            }
        }
        Err(cause) => checks.push(fail(
            "tls and http",
            format!("{cause:#}"),
            "If this names a certificate, the machine does not trust the one the address presents: a company proxy or a development certificate authority must be trusted by the system.",
        )),
    }
    checks
}

/// Whether the API's description can be had, and how old the copy in use is.
fn description(settings: &Settings, api: &Api) -> Vec<Check> {
    match spec::load(settings, api, true) {
        Ok(found) if found.stale_because.is_none() => {
            vec![ok("api description", format!("{} operations, fetched just now", found.operations.len()))]
        }
        Ok(found) => vec![warn(
            "api description",
            format!(
                "using a copy {} minutes old ({} operations), since a new one could not be had: {}",
                found.age_seconds / 60,
                found.operations.len(),
                found.stale_because.unwrap_or_default()
            ),
            "Commands added to the API since then are missing until it can be reached.",
        )],
        Err(cause) => vec![fail(
            "api description",
            format!("{cause:#}"),
            format!("Is {} the dashboard's address? It is where /api/v1/openapi.json is asked for.", settings.api_url),
        )],
    }
}

/// Who this program acts as, and whether the API agrees.
fn sign_in(settings: &Settings, api: &Api) -> Vec<Check> {
    let mut checks = Vec::new();
    let store = config::load(&settings.dir).unwrap_or_default();
    let profile = store.profiles.get(&settings.profile);
    let from_env = std::env::var(config::ENV_TOKEN).is_ok_and(|token| !token.trim().is_empty());
    if !from_env {
        if let Some(other) =
            profile.and_then(|profile| profile.api_url.as_deref()).filter(|url| *url != settings.api_url)
        {
            checks.push(fail(
                "credentials",
                format!("profile \"{}\" is signed in to {other}, not {}", settings.profile, settings.api_url),
                "Credentials are sent only to the address they were made for. Sign in to this one, or drop --api-url.",
            ));
            return checks;
        }
        if let Some(Credential::Oauth { expires_at, .. }) = profile.and_then(|profile| profile.credential.as_ref()) {
            checks.push(ok(
                "credentials",
                format!("signed in through the browser; the secret in use {}", auth::expiry_words(*expires_at)),
            ));
        }
    }
    let bearer = match auth::bearer(settings, api, true) {
        Ok(Some(bearer)) => bearer,
        Ok(None) => {
            checks.push(fail(
                "credentials",
                "nobody is signed in",
                format!(
                    "Run `platform auth login`, or `platform auth token` to give an API token, or set {}.",
                    config::ENV_TOKEN
                ),
            ));
            return checks;
        }
        Err(cause) => {
            let hint = if cause.downcast_ref::<Failure>().is_some_and(|failure| matches!(failure, Failure::SignIn(_))) {
                "Run `platform auth login`."
            } else {
                "See the connection checks above."
            };
            checks.push(fail("credentials", format!("{cause:#}"), hint));
            return checks;
        }
    };
    if !auth::looks_like_token(&bearer.secret) {
        checks.push(fail(
            "token",
            format!("what {} holds is not an API token", bearer.source),
            "A token is `pat_` and forty letters and numbers. Check for a stray quote, space or line break.",
        ));
        return checks;
    }
    checks.push(ok("token", format!("{} from {}", config::hint(&bearer.secret), bearer.source)));
    let Ok(url) = api.route(&["token".to_owned()], &[]) else { return checks };
    let response =
        match api.send(&Prepared { method: reqwest::Method::GET, url, body: Body::None }, Some(&bearer.secret)) {
            Ok(response) => response,
            Err(cause) => {
                checks.push(fail("api", format!("{cause:#}"), "See the connection checks above."));
                return checks;
            }
        };
    let status = response.status();
    let limit_wait = response.headers().get("retry-after").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let answer: Value = response.json().unwrap_or(Value::Null);
    let said = answer.pointer("/error/message").and_then(Value::as_str).unwrap_or("no explanation").to_owned();
    match status.as_u16() {
        200 => {
            let data = answer.get("data").cloned().unwrap_or(Value::Null);
            let organization = data.pointer("/organization/name").and_then(Value::as_str).unwrap_or("?");
            let slug = data.pointer("/organization/slug").and_then(Value::as_str).unwrap_or("?");
            let permissions = data.get("permissions").and_then(Value::as_array).map_or(0, Vec::len);
            let reach = if data.get("allSites").and_then(Value::as_bool) == Some(true) { "every site".to_owned() } else { format!("{} chosen site(s)", data.get("siteIds").and_then(Value::as_array).map_or(0, Vec::len)) };
            checks.push(ok("api", format!("accepted: {organization} ({slug}), {permissions} permissions, {reach}")));
            if permissions == 0 {
                checks.push(warn("permissions", "this token can do nothing at the moment", "Its maker may have lost the access it was given. `platform token` shows what it holds."));
            }
            if let Some(address) = data.get("address").and_then(Value::as_str) {
                checks.push(ok("seen from", format!("{address} (what a token made for particular addresses is checked against)")));
            }
        }
        401 => checks.push(fail("api", format!("refused: {said}"), "The token was revoked, ran out, or its maker left the organization. Run `platform auth login`, or make a new token in the dashboard.")),
        403 => checks.push(fail("api", format!("refused: {said}"), "A token made for particular addresses works only from them: make one that allows the address named, or use it from where it was made for.")),
        429 => checks.push(warn("api", format!("too many requests: {said}"), format!("Wait {} seconds. A token may make 300 requests a minute.", limit_wait.unwrap_or_else(|| "a few".to_owned())))),
        _ => checks.push(fail("api", format!("answered {status}: {said}"), "If this goes on, the request id in a failing command's message says which request to ask support about.")),
    }
    checks
}

pub fn run(settings: &Settings, api: &Api, part: Option<&str>, json: bool) -> Result<()> {
    let mut checks = Vec::new();
    let wanted = |name: &str| part.is_none_or(|part| part == name);
    if wanted("config") {
        checks.extend(environment(settings));
    }
    let mut reachable = true;
    if wanted("network") {
        let found = network(settings, api);
        reachable = found.iter().all(|check| check.state != State::Fail);
        checks.extend(found);
    }
    // With no connection the rest would only say so again.
    if reachable && wanted("api") {
        checks.extend(description(settings, api));
    }
    if reachable && wanted("auth") {
        checks.extend(sign_in(settings, api));
    }
    let failed = checks.iter().filter(|check| check.state == State::Fail).count();
    let warned = checks.iter().filter(|check| check.state == State::Warn).count();
    if json {
        let shown: Vec<Value> = checks.iter().map(|check| serde_json::json!({ "check": check.name, "state": match check.state { State::Ok => "ok", State::Warn => "warn", State::Fail => "fail" }, "detail": check.detail, "hint": check.hint })).collect();
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "ok": failed == 0, "checks": shown }))?);
    } else {
        for check in &checks {
            let mark = match check.state {
                State::Ok => "ok  ",
                State::Warn => "warn",
                State::Fail => "FAIL",
            };
            println!("{mark}  {:<16} {}", check.name, check.detail);
            if let Some(hint) = &check.hint {
                println!("      {:<16} -> {hint}", "");
            }
        }
        println!();
        match (failed, warned) {
            (0, 0) => println!("Everything looks right."),
            (0, _) => println!("Working, with {warned} thing{} to look at.", if warned == 1 { "" } else { "s" }),
            _ => println!(
                "{failed} problem{} found. The first one listed is the one to fix first.",
                if failed == 1 { "" } else { "s" }
            ),
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(Failure::Quiet(1).into())
    }
}
