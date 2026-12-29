//! Every request this program makes goes through here.
//!
//! A token is sent only to the address the program was told is the API, and
//! only over TLS, or plain HTTP to this machine itself (a dashboard under
//! development). What is printed with `--debug` never includes a token, a
//! body, or where a redirect leads: a backup's download link permits the
//! download by itself.

use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use reqwest::blocking::{Client, Response};
use reqwest::{Method, Url};

pub enum Body {
    None,
    Json(Vec<u8>),
    /// A file's bytes, sent as they are.
    Raw(Vec<u8>),
}

pub struct Prepared {
    pub method: Method,
    pub url: Url,
    pub body: Body,
}

pub struct Api {
    client: Client,
    base: Url,
    debug: bool,
}

fn is_loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// The dashboard's address, checked: `https`, or `http` on this machine.
pub fn parse_base(address: &str) -> Result<Url> {
    let url = Url::parse(address).with_context(|| format!("\"{address}\" is not a web address"))?;
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(anyhow!("the API's address is only where the dashboard is: no user, query or fragment"));
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback(&url) => Ok(url),
        "http" => Err(anyhow!("refusing to send a token over plain HTTP to {address}: use https (http is taken only for this machine, such as http://localhost:5173)")),
        other => Err(anyhow!("the API's address must be https, not {other}")),
    }
}

impl Api {
    pub fn new(address: &str, debug: bool) -> Result<Self> {
        let base = parse_base(address)?;
        let client = Client::builder()
            .user_agent(format!(
                "platform-cli/{} ({}; {})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
            .connect_timeout(Duration::from_secs(15))
            // A command in a sandbox may run for fifteen minutes before it is
            // answered, and a backup takes as long to download as it is large.
            .timeout(Duration::from_secs(60 * 60))
            .build()
            .context("could not set up the HTTP client")?;
        Ok(Self { client, base, debug })
    }

    pub fn base(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    /// An address under the dashboard's, from a path written by this program.
    pub fn under_base(&self, path: &str) -> Result<Url> {
        Url::parse(&format!("{}{path}", self.base())).with_context(|| format!("could not make an address from {path}"))
    }

    /// The address of an API route: each part of the path is a part of the
    /// address and nothing more, so a value given for one cannot change
    /// which route is asked.
    pub fn route(&self, segments: &[String], query: &[(String, String)]) -> Result<Url> {
        let mut url = self.under_base("/api/v1")?;
        {
            let mut parts =
                url.path_segments_mut().map_err(|()| anyhow!("the API's address cannot have a path added to it"))?;
            for segment in segments {
                if segment.is_empty() || segment == "." || segment == ".." {
                    return Err(crate::Failure::Usage(format!("\"{segment}\" cannot be part of an address")).into());
                }
                parts.push(segment);
            }
        }
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in query {
                pairs.append_pair(name, value);
            }
        }
        Ok(url)
    }

    /// The address that asks the API whether a request would be let through,
    /// without making it: the same address with `dry-run` before the route.
    /// An API that does not know of it finds nothing there and does nothing.
    pub fn dry_run_of(&self, url: &Url) -> Result<Url> {
        let prefix = format!("{}/api/v1", self.base.path().trim_end_matches('/'));
        let rest = url
            .path()
            .strip_prefix(&prefix)
            .filter(|rest| rest.starts_with('/'))
            .ok_or_else(|| anyhow!("{url} is not a route of the API"))?
            .to_owned();
        let mut asked = url.clone();
        asked.set_path(&format!("{prefix}/dry-run{rest}"));
        Ok(asked)
    }

    /// Whether an address is at the dashboard this program was pointed at.
    pub fn same_origin(&self, other: &Url) -> bool {
        other.scheme() == self.base.scheme()
            && other.host() == self.base.host()
            && other.port_or_known_default() == self.base.port_or_known_default()
    }

    fn trace(&self, line: &str) {
        if self.debug {
            eprintln!("debug: {line}");
        }
    }

    fn run(&self, request: reqwest::blocking::RequestBuilder, method: &Method, url: &Url) -> Result<Response> {
        // The query is left out: it may carry a path inside a sandbox, and the
        // platform records none either.
        let shown = format!(
            "{method} {}{}",
            self.base(),
            url.path().strip_prefix(self.base.path().trim_end_matches('/')).unwrap_or(url.path())
        );
        self.trace(&format!("> {shown}"));
        let started = Instant::now();
        let response = request.send().map_err(|cause| crate::Failure::Network(explain(&cause, self.base())))?;
        let request_id = response.headers().get("x-request-id").and_then(|value| value.to_str().ok()).unwrap_or("-");
        self.trace(&format!(
            "< {} in {} ms (request id {request_id})",
            response.status(),
            started.elapsed().as_millis()
        ));
        Ok(response)
    }

    /// A request that needs nobody signed in: the API's description, the
    /// sign-in endpoints' own description, the health check.
    pub fn get_public(&self, path: &str) -> Result<Response> {
        let url = self.under_base(path)?;
        self.run(self.client.get(url.clone()).header("accept", "application/json"), &Method::GET, &url)
    }

    pub fn post_form(&self, url: &Url, form: &[(&str, &str)]) -> Result<Response> {
        self.guard(url)?;
        self.run(self.client.post(url.clone()).form(form), &Method::POST, url)
    }

    pub fn post_json(&self, url: &Url, body: &serde_json::Value) -> Result<Response> {
        self.guard(url)?;
        self.run(self.client.post(url.clone()).json(body), &Method::POST, url)
    }

    fn guard(&self, url: &Url) -> Result<()> {
        if self.same_origin(url) {
            Ok(())
        } else {
            Err(anyhow!(
                "refusing to send anything to {}: it is not at {}",
                url.origin().ascii_serialization(),
                self.base()
            ))
        }
    }

    pub fn send(&self, prepared: &Prepared, bearer: Option<&str>) -> Result<Response> {
        self.guard(&prepared.url)?;
        let mut request = self.client.request(prepared.method.clone(), prepared.url.clone());
        if let Some(secret) = bearer {
            request = request.bearer_auth(secret);
        }
        request = match &prepared.body {
            // The dashboard treats a mutation without a content type as a browser form.
            // Keep bodyless actions (including upload signature and submit) empty.
            Body::None if !matches!(prepared.method, Method::GET | Method::HEAD | Method::OPTIONS) => {
                request.header("content-type", "application/json")
            }
            Body::None => request,
            Body::Json(bytes) => request.header("content-type", "application/json").body(bytes.clone()),
            Body::Raw(bytes) => request.header("content-type", "application/octet-stream").body(bytes.clone()),
        };
        self.run(request, &prepared.method, &prepared.url)
    }
}

/// A failure to reach the API, in words that say what to look at.
pub fn explain(cause: &reqwest::Error, base: &str) -> String {
    let mut chain = String::new();
    let mut source: Option<&dyn std::error::Error> = std::error::Error::source(cause);
    while let Some(inner) = source {
        chain = inner.to_string();
        source = inner.source();
    }
    let what = if cause.is_timeout() {
        "the request timed out"
    } else if cause.is_connect() {
        "could not connect"
    } else {
        "the request failed"
    };
    let detail = if chain.is_empty() { String::new() } else { format!(": {chain}") };
    format!("{what} ({base}){detail}. `platform doctor` looks at the connection step by step.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_goes_over_tls_or_to_this_machine_only() {
        assert!(parse_base("https://app.example.com").is_ok());
        assert!(parse_base("http://localhost:5173").is_ok());
        assert!(parse_base("http://127.0.0.1:5173").is_ok());
        assert!(parse_base("http://[::1]:5173").is_ok());
        assert!(parse_base("http://app.example.com").is_err());
        assert!(parse_base("http://localhost.example.com").is_err());
        assert!(parse_base("ftp://app.example.com").is_err());
        assert!(parse_base("https://user:secret@app.example.com").is_err());
        assert!(parse_base("not an address").is_err());
    }

    #[test]
    fn a_value_in_a_path_is_one_part_of_it_and_nothing_more() {
        let api = Api::new("https://app.example.com", false).unwrap();
        let url = api.route(&["apps".into(), "a/b?c#d".into()], &[("path".into(), "/home/user/a b".into())]).unwrap();
        assert_eq!(url.as_str(), "https://app.example.com/api/v1/apps/a%2Fb%3Fc%23d?path=%2Fhome%2Fuser%2Fa+b");
        assert!(api.route(&["apps".into(), "..".into()], &[]).is_err());
        assert!(api.route(&["apps".into(), String::new()], &[]).is_err());
    }

    #[test]
    fn a_dry_run_is_asked_at_the_same_route_with_one_part_before_it() {
        let api = Api::new("https://app.example.com", false).unwrap();
        let url = api.route(&["apps".into(), "a/b c".into()], &[("path".into(), "/x y".into())]).unwrap();
        assert_eq!(
            api.dry_run_of(&url).unwrap().as_str(),
            "https://app.example.com/api/v1/dry-run/apps/a%2Fb%20c?path=%2Fx+y"
        );
        assert!(api.dry_run_of(&Url::parse("https://app.example.com/oauth/token").unwrap()).is_err());
    }

    #[test]
    fn nothing_is_sent_to_another_address() {
        let api = Api::new("https://app.example.com/", false).unwrap();
        assert_eq!(api.base(), "https://app.example.com");
        assert!(api.same_origin(&Url::parse("https://app.example.com:443/oauth/token").unwrap()));
        assert!(!api.same_origin(&Url::parse("https://evil.example.com/oauth/token").unwrap()));
        assert!(!api.same_origin(&Url::parse("http://app.example.com/oauth/token").unwrap()));
        assert!(api.guard(&Url::parse("https://app.example.com.evil.test/x").unwrap()).is_err());
    }
}
