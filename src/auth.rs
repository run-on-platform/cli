//! Who this program acts as.
//!
//! Either an API token made on the dashboard's tokens page, or a sign-in
//! through the browser: the same one an AI assistant makes (OAuth 2.1 with
//! PKCE), which gives an API token like any other, made by the person
//! agreeing, for the organization and with the access they pick there. This
//! program asks to be signed in and has no say in what it is given.

use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{self, Credential, Profile, Settings};
use crate::http::{Api, Body, Prepared};
use crate::Failure;

/// Renewed this long before it runs out, so a request is not sent with a
/// secret that ends on the way.
const RENEW_BEFORE_SECONDS: u64 = 60;
/// How long a person has to agree in the browser.
const SIGN_IN_WAIT: Duration = Duration::from_secs(5 * 60);

pub struct Bearer {
    pub secret: String,
    /// Where it came from, for `doctor`, `auth status` and a dry run to say.
    pub source: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

pub fn looks_like_token(secret: &str) -> bool {
    let Some((prefix, rest)) = secret.split_once('_') else { return false };
    matches!(prefix, "pat" | "oat") && rest.len() == 40 && rest.chars().all(|c| c.is_ascii_alphanumeric())
}

/// The profile's credentials, if they are for the API this run talks to.
/// Credentials kept for one address are never sent to another.
fn stored(settings: &Settings) -> Result<Option<Credential>> {
    let store = config::load(&settings.dir)?;
    Ok(store
        .profiles
        .get(&settings.profile)
        .filter(|profile| profile.api_url.as_deref() == Some(settings.api_url.as_str()))
        .and_then(|profile| profile.credential.clone()))
}

/// What to send as the token, renewing a browser sign-in that is about to
/// run out. `None` where nobody is signed in. With `renew` false nothing is
/// asked of the API: what is kept is reported as it is.
pub fn bearer(settings: &Settings, api: &Api, renew: bool) -> Result<Option<Bearer>> {
    if let Ok(token) = std::env::var(config::ENV_TOKEN) {
        let token = token.trim().to_owned();
        if !token.is_empty() {
            return Ok(Some(Bearer { secret: token, source: config::ENV_TOKEN.to_owned() }));
        }
    }
    let source = format!("profile \"{}\"", settings.profile);
    match stored(settings)? {
        None => Ok(None),
        Some(Credential::Token { token }) => Ok(Some(Bearer { secret: token, source })),
        Some(Credential::Oauth { access_token, expires_at, .. }) => {
            if !renew || expires_at > now() + RENEW_BEFORE_SECONDS {
                return Ok(Some(Bearer { secret: access_token, source }));
            }
            Ok(Some(Bearer { secret: renew_sign_in(settings, api, None)?, source }))
        }
    }
}

/// Renews a browser sign-in, under the lock. Whoever holds the lock reads
/// the file again first: if another run renewed in the meantime (the secret
/// kept is no longer `refused`, or is not about to run out), that secret is
/// used and nothing is asked. A renewal secret is used once; twice ends the
/// sign-in.
pub fn renew_sign_in(settings: &Settings, api: &Api, refused: Option<&str>) -> Result<String> {
    config::update(&settings.dir, |store| {
        let profile = store
            .profiles
            .get_mut(&settings.profile)
            .filter(|profile| profile.api_url.as_deref() == Some(settings.api_url.as_str()));
        let Some(profile) = profile else { return Err(Failure::SignIn("nobody is signed in".to_owned()).into()) };
        let Some(Credential::Oauth { access_token, refresh_token, expires_at, client_id }) = profile.credential.clone()
        else {
            return Err(Failure::SignIn("this profile holds an API token, which cannot be renewed".to_owned()).into());
        };
        let still_good = expires_at > now() + RENEW_BEFORE_SECONDS;
        let already_renewed = match refused {
            Some(refused) => refused != access_token,
            None => still_good,
        };
        if already_renewed {
            return Ok((access_token, false));
        }
        let url = api.under_base("/oauth/token")?;
        let response = api.post_form(
            &url,
            &[("grant_type", "refresh_token"), ("refresh_token", &refresh_token), ("client_id", &client_id)],
        )?;
        let status = response.status();
        let answer: Value = response.json().unwrap_or(Value::Null);
        if !status.is_success() {
            if answer.get("error").and_then(Value::as_str) == Some("invalid_grant") {
                return Err(Failure::SignIn("this sign-in has ended (it ran out, was revoked, or its maker left the organization). Run `platform auth login`.".to_owned()).into());
            }
            return Err(anyhow!("the sign-in could not be renewed: the API answered {status}"));
        }
        let (access, refresh, lasts) = issued(&answer)?;
        profile.credential = Some(Credential::Oauth {
            access_token: access.clone(),
            refresh_token: refresh,
            expires_at: now() + lasts,
            client_id,
        });
        Ok((access, true))
    })
}

fn issued(answer: &Value) -> Result<(String, String, u64)> {
    let field = |name: &str| answer.get(name).and_then(Value::as_str).map(str::to_owned);
    match (field("access_token"), field("refresh_token"), answer.get("expires_in").and_then(Value::as_u64)) {
        (Some(access), Some(refresh), Some(lasts)) => Ok((access, refresh, lasts)),
        _ => Err(anyhow!("the API's answer to the sign-in was not what was expected")),
    }
}

/// Asks the API what a token is, to say so and to remember the organization.
fn describe(api: &Api, secret: &str) -> Result<Value> {
    let prepared =
        Prepared { method: reqwest::Method::GET, url: api.route(&["token".to_owned()], &[])?, body: Body::None };
    let response = api.send(&prepared, Some(secret))?;
    let status = response.status();
    let answer: Value = response.json().unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(answer.get("data").cloned().unwrap_or(Value::Null));
    }
    let message = answer.pointer("/error/message").and_then(Value::as_str).unwrap_or("the API refused it");
    Err(Failure::SignIn(format!("{message} ({status})")).into())
}

fn organization_of(described: &Value) -> Option<String> {
    let name = described.pointer("/organization/name").and_then(Value::as_str)?;
    let slug = described.pointer("/organization/slug").and_then(Value::as_str).unwrap_or_default();
    Some(format!("{name} ({slug})"))
}

fn remember(settings: &Settings, credential: Credential, organization: Option<String>) -> Result<()> {
    config::update(&settings.dir, |store| {
        store.profiles.insert(
            settings.profile.clone(),
            Profile { api_url: Some(settings.api_url.clone()), credential: Some(credential), organization },
        );
        Ok(((), true))
    })
}

/// `auth token`: keeps an API token, read without being shown, after the
/// API has said it is good.
pub fn save_token(settings: &Settings, api: &Api) -> Result<()> {
    let token = if std::io::stdin().is_terminal() {
        rpassword::prompt_password("API token (not shown): ").context("could not read the token")?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).context("could not read the token")?;
        line
    };
    let token = token.trim().to_owned();
    if !looks_like_token(&token) {
        return Err(Failure::Usage("that is not an API token: one is `pat_` and forty letters and numbers, made on the dashboard's API tokens page".to_owned()).into());
    }
    let described = describe(api, &token)?;
    let organization = organization_of(&described);
    remember(settings, Credential::Token { token }, organization.clone())?;
    println!("Token saved for {} at {}.", organization.as_deref().unwrap_or("your organization"), settings.api_url);
    Ok(())
}

fn random(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::fill(&mut buffer[..]);
    URL_SAFE_NO_PAD.encode(buffer)
}

/// The S256 challenge a PKCE verifier stands for.
pub fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn open_browser(url: &str) -> bool {
    // The address is passed as one argument to a fixed program: never through a shell.
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    } else if cfg!(windows) {
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

const DONE_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Signed in</title><body style=\"font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem\"><h1>You can close this window</h1><p>Go back to your terminal to see whether the sign-in worked.</p></body>";

/// What the browser was sent back with: the parts of the address after `?`.
fn answer_of(target: &str) -> Option<Vec<(String, String)>> {
    let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    if url.path() != "/callback" {
        return None;
    }
    Some(url.query_pairs().map(|(name, value)| (name.into_owned(), value.into_owned())).collect())
}

fn serve_one(mut stream: TcpStream) -> Option<Vec<(String, String)>> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut line = String::new();
    BufReader::new(stream.try_clone().ok()?).take(16 * 1024).read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let found = match (parts.next(), parts.next()) {
        (Some("GET"), Some(target)) => answer_of(target),
        _ => None,
    };
    // The page says nothing that was received: it is the same whatever came.
    let (status, body) = if found.is_some() { ("200 OK", DONE_PAGE) } else { ("404 Not Found", "Not found.") };
    let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{body}", body.len());
    found
}

/// Text from outside, made safe to print: one line of ordinary characters.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// `auth login`: signs in through the browser.
pub fn login(settings: &Settings, api: &Api, no_browser: bool) -> Result<()> {
    // How to sign in is asked of the dashboard, and every address it names
    // must be the dashboard's own: nobody is sent, and nothing is posted,
    // anywhere else on its word.
    let response = api.get_public("/.well-known/oauth-authorization-server")?;
    if !response.status().is_success() {
        return Err(anyhow!("{} does not offer sign-in through the browser (it answered {}). Use an API token instead: `platform auth token`.", api.base(), response.status()));
    }
    let metadata: Value = response.json().context("the dashboard's description of how to sign in is not JSON")?;
    let endpoint = |name: &str| -> Result<Url> {
        let address = metadata
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("the dashboard's description of how to sign in has no {name}"))?;
        let url = Url::parse(address).with_context(|| format!("{name} is not an address"))?;
        if !api.same_origin(&url) {
            return Err(anyhow!("the dashboard at {} names a {name} somewhere else ({}); refusing to sign in there. Is APP_BASE_URL set to the address you reach it at?", api.base(), url.origin().ascii_serialization()));
        }
        Ok(url)
    };
    let (authorize, token_endpoint, registration) =
        (endpoint("authorization_endpoint")?, endpoint("token_endpoint")?, endpoint("registration_endpoint")?);
    let issuer = metadata.get("issuer").and_then(Value::as_str).unwrap_or_default().to_owned();

    // The browser is sent back to this machine, on a port taken for this one sign-in.
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("could not listen on this machine for the browser to come back to")?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", listener.local_addr()?.port());

    let response = api.post_json(&registration, &serde_json::json!({ "client_name": "Platform CLI", "redirect_uris": [redirect_uri], "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"], "token_endpoint_auth_method": "none" }))?;
    let status = response.status();
    let registered: Value = response.json().unwrap_or(Value::Null);
    let client_id = registered.get("client_id").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| {
        let why = registered.get("error_description").and_then(Value::as_str).map(plain).unwrap_or_default();
        anyhow!("the dashboard would not let this program introduce itself ({status}) {why}")
    })?;

    let verifier = random(48);
    let state = random(24);
    let mut go = authorize;
    go.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("code_challenge", &challenge_for(&verifier))
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state);

    let interactive = std::io::stdin().is_terminal();
    if no_browser || !open_browser(go.as_str()) {
        eprintln!("Open this address in a browser to sign in:\n\n  {go}\n");
    } else {
        eprintln!("Your browser has been opened to sign in. If it has not, open:\n\n  {go}\n");
    }
    if interactive {
        eprintln!("Waiting for you to agree there. If the browser is on another machine, it will end on a page that cannot be shown: paste that page's address here and press Enter.");
    } else {
        eprintln!("Waiting for you to agree there.");
    }

    let (sender, receiver) = mpsc::channel::<Vec<(String, String)>>();
    let from_browser = sender.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if let Some(answer) = serve_one(stream) {
                if from_browser.send(answer).is_err() {
                    break;
                }
            }
        }
    });
    if interactive {
        let begins = redirect_uri.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(std::result::Result::ok) {
                let pasted = line.trim();
                let target =
                    Url::parse(pasted).ok().map(|url| format!("{}?{}", url.path(), url.query().unwrap_or_default()));
                match target.as_deref().and_then(answer_of) {
                    Some(answer) => {
                        if sender.send(answer).is_err() {
                            break;
                        }
                    }
                    None if pasted.is_empty() => {}
                    None => eprintln!("That is not the address the browser ended on. It begins {begins}"),
                }
            }
        });
    }

    let deadline = std::time::Instant::now() + SIGN_IN_WAIT;
    let code = loop {
        let left = deadline
            .checked_duration_since(std::time::Instant::now())
            .ok_or_else(|| anyhow!("nobody agreed within five minutes; run `platform auth login` again"))?;
        let answer = receiver
            .recv_timeout(left)
            .map_err(|_| anyhow!("nobody agreed within five minutes; run `platform auth login` again"))?;
        let field = |name: &str| answer.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
        // Anything on this machine can ask the port; only what carries the
        // value this sign-in began with is the browser coming back from it.
        if field("state") != Some(state.as_str()) {
            continue;
        }
        if let Some(named) = field("iss") {
            if !issuer.is_empty() && named != issuer {
                return Err(anyhow!("the browser came back from somewhere other than {}", api.base()));
            }
        }
        if let Some(error) = field("error") {
            let why = field("error_description").map(plain).unwrap_or_default();
            return Err(Failure::SignIn(format!("not signed in: {} {why}", plain(error))).into());
        }
        match field("code") {
            Some(code) => break code.to_owned(),
            None => continue,
        }
    };

    let response = api.post_form(
        &token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
            ("redirect_uri", &redirect_uri),
        ],
    )?;
    let status = response.status();
    let answer: Value = response.json().unwrap_or(Value::Null);
    if !status.is_success() {
        let why = answer.get("error_description").and_then(Value::as_str).map(plain).unwrap_or_default();
        return Err(Failure::SignIn(format!("the sign-in was not completed ({status}) {why}")).into());
    }
    let (access, refresh, lasts) = issued(&answer)?;
    let described = describe(api, &access).ok();
    let organization = described.as_ref().and_then(organization_of);
    remember(
        settings,
        Credential::Oauth { access_token: access, refresh_token: refresh, expires_at: now() + lasts, client_id },
        organization.clone(),
    )?;
    println!("Signed in to {} at {}.", organization.as_deref().unwrap_or("your organization"), settings.api_url);
    if let Some(permissions) =
        described.as_ref().and_then(|described| described.get("permissions")).and_then(Value::as_array)
    {
        println!(
            "This sign-in was given {} permission{}. `platform token` lists them.",
            permissions.len(),
            if permissions.len() == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

/// `auth logout`: forgets what is kept on this machine.
pub fn logout(settings: &Settings) -> Result<()> {
    let had = config::update(&settings.dir, |store| {
        let had = store.profiles.get(&settings.profile).is_some_and(|profile| profile.credential.is_some());
        store.profiles.remove(&settings.profile);
        Ok((had, had))
    })?;
    if had {
        println!("Forgotten on this machine. The token itself still works until it is revoked on the dashboard's API tokens page.");
    } else {
        println!("Nobody was signed in as profile \"{}\".", settings.profile);
    }
    Ok(())
}

pub fn expiry_words(expires_at: u64) -> String {
    let now = now();
    if expires_at <= now {
        return "has run out and will be renewed at the next request".to_owned();
    }
    let minutes = (expires_at - now).div_ceil(60);
    format!("is renewed in {minutes} minute{}", if minutes == 1 { "" } else { "s" })
}

/// `auth status`: who this program would act as, without asking the API.
pub fn status(settings: &Settings, json: bool) -> Result<()> {
    let store = config::load(&settings.dir)?;
    let from_env =
        std::env::var(config::ENV_TOKEN).ok().map(|token| token.trim().to_owned()).filter(|token| !token.is_empty());
    let profile = store.profiles.get(&settings.profile);
    let matching = profile.filter(|profile| profile.api_url.as_deref() == Some(settings.api_url.as_str()));
    let (kind, shown, detail) = match (&from_env, matching.and_then(|profile| profile.credential.as_ref())) {
        (Some(token), _) => ("token", config::hint(token), format!("from {}", config::ENV_TOKEN)),
        (None, Some(Credential::Token { token })) => ("token", config::hint(token), "an API token".to_owned()),
        (None, Some(Credential::Oauth { access_token, expires_at, .. })) => (
            "browser",
            config::hint(access_token),
            format!("signed in through the browser; the secret in use {}", expiry_words(*expires_at)),
        ),
        (None, None) => ("none", String::new(), String::new()),
    };
    let organization =
        if from_env.is_some() { None } else { matching.and_then(|profile| profile.organization.clone()) };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({ "profile": settings.profile, "apiUrl": settings.api_url, "apiUrlFrom": settings.api_url_from, "signedIn": kind != "none", "kind": kind, "hint": shown, "organization": organization, "profiles": store.profiles.keys().collect::<Vec<_>>() })
            )?
        );
        return Ok(());
    }
    println!("API:      {} (from {})", settings.api_url, settings.api_url_from);
    println!("Profile:  {}", settings.profile);
    if kind == "none" {
        match profile.and_then(|profile| profile.api_url.as_deref()) {
            Some(other) if other != settings.api_url => println!(
                "Signed in: no. This profile's credentials are for {other} and are not sent to {}.",
                settings.api_url
            ),
            _ => println!("Signed in: no. Run `platform auth login`, or `platform auth token` to give an API token."),
        }
    } else {
        println!("Signed in: yes, {shown} ({detail})");
        if let Some(organization) = organization {
            println!("Organization: {organization}");
        }
    }
    let others: Vec<&String> = store.profiles.keys().filter(|name| **name != settings.profile).collect();
    if !others.is_empty() {
        println!("Other profiles: {}", others.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_the_one_the_standard_gives() {
        // RFC 7636, appendix B.
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_verifier_is_one_the_platform_takes() {
        let verifier = random(48);
        assert!((43..=128).contains(&verifier.len()));
        assert!(verifier.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)));
        assert_ne!(verifier, random(48));
        assert_eq!(challenge_for(&verifier).len(), 43);
    }

    #[test]
    fn only_the_callback_is_an_answer() {
        let answer = answer_of("/callback?code=ocd_x&state=s%20t&iss=http%3A%2F%2Flocalhost").unwrap();
        assert_eq!(answer[1], ("state".to_owned(), "s t".to_owned()));
        assert!(answer_of("/favicon.ico").is_none());
        assert!(answer_of("/callback/other?code=x").is_none());
    }

    #[test]
    fn tokens_are_told_from_other_text() {
        assert!(looks_like_token(&format!("pat_{}", "a1".repeat(20))));
        assert!(looks_like_token(&format!("oat_{}", "Zz".repeat(20))));
        assert!(!looks_like_token(&format!("ort_{}", "a1".repeat(20))));
        assert!(!looks_like_token("pat_short"));
        assert!(!looks_like_token("hello"));
    }

    #[test]
    fn what_came_from_outside_is_printed_as_one_plain_line() {
        assert_eq!(plain("no\u{1b}[31m\nway"), "no[31mway");
    }
}
