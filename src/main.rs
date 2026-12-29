//! `platform`: the platform's API from a terminal.
//!
//! This program holds no list of what the API can do. Its commands are made
//! each run from the description the API gives of itself, so whatever the
//! dashboard can do through the API this can do, on the day it is added. It
//! sends tokens only to the API. Local deployments PUT files to signed storage URLs:
//! what it may do is decided there.

mod auth;
mod commands;
mod config;
mod deploy;
mod doctor;
mod http;
mod json;
mod output;
mod spec;
mod tree;
mod update;

use std::collections::HashMap;
use std::process::ExitCode;

use anyhow::Result;
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::http::Api;
use crate::spec::Operation;

/// A failure whose kind decides how the program ends.
#[derive(Debug)]
pub enum Failure {
    /// The command line is wrong. Exit status 2.
    Usage(String),
    /// Nobody is signed in, or the API no longer accepts who is. Exit status 3.
    SignIn(String),
    /// The API refused the request. Exit status 1.
    Api(String),
    /// The API could not be reached. Exit status 4.
    Network(String),
    /// Everything has been said already; only the exit status is left.
    Quiet(u8),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Usage(message) | Failure::SignIn(message) | Failure::Api(message) | Failure::Network(message) => {
                f.write_str(message)
            }
            Failure::Quiet(_) => Ok(()),
        }
    }
}
impl std::error::Error for Failure {}

pub struct Globals {
    pub json: bool,
    pub table: bool,
    pub dry_run: bool,
    pub debug: bool,
    pub yes: bool,
}

/// This program's own commands. A route of the API whose first word is one
/// of these is given `-api` after it.
const OWN_COMMANDS: &[&str] = &["auth", "doctor", "api", "operations", "update", "help"];

fn own_commands() -> Command {
    let global = |name: &'static str, help: &'static str| {
        Arg::new(name).long(name).global(true).help(help).help_heading("Everywhere")
    };
    Command::new("platform")
        .version(env!("CARGO_PKG_VERSION"))
        .about("The platform's API from a terminal")
        .long_about(
            "The platform's API from a terminal.\n\nMost commands come from the API. To upload the current directory use `platform apps deploy APP --env staging`. A command is the fixed words of a route's address, then what is done (get, create, set, update, delete), then the values in the address: `GET /apps/{appId}/environments/{environment}/backups` is `platform apps backups list shop --env production`. `platform operations` lists every one beside its route.\n\nSign in with `platform auth login` (through the browser) or `platform auth token` (an API token), or set PLATFORM_TOKEN.",
        )
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(global("api-url", "The dashboard's address, if not the platform's own [env: PLATFORM_API_URL]").value_name("URL"))
        .arg(global("profile", "Which saved sign-in to use [env: PLATFORM_PROFILE] [default: default]").value_name("NAME"))
        .arg(global("json", "Answer in JSON, as the API gave it (always so when the output is not a terminal)").action(ArgAction::SetTrue))
        .arg(global("table", "Lay the answer out for reading even when the output is not a terminal").action(ArgAction::SetTrue).conflicts_with("json"))
        .arg(global("dry-run", "Say what would be sent and ask the API whether it would let it through, without doing it").action(ArgAction::SetTrue))
        .arg(global("debug", "Say each request made and how it was answered, on standard error. Never a token or a body").action(ArgAction::SetTrue))
        .arg(global("yes", "Do not ask before deleting").short('y').action(ArgAction::SetTrue))
        .arg(global("refresh", "Ask the API again what it can do, instead of using the copy kept for an hour").action(ArgAction::SetTrue))
        .subcommand(
            Command::new("auth")
                .about("Sign in, sign out, and see who you are signed in as")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("login")
                        .about("Sign in through the browser")
                        .long_about("Sign in through the browser.\n\nYou choose the organization and what this program may do on the dashboard's own page; it starts at reading only. What is made is an API token of yours, listed and revoked on the API tokens page like any other. It is kept on this machine, in a file only you can read.")
                        .arg(Arg::new("no-browser").long("no-browser").action(ArgAction::SetTrue).help("Print the address to open instead of opening a browser: for a machine reached over SSH")),
                )
                .subcommand(Command::new("token").about("Use an API token made on the dashboard's API tokens page").long_about("Use an API token made on the dashboard's API tokens page.\n\nThe token is asked for without being shown, or read from standard input: `platform auth token < token.txt`. It is checked with the API before it is kept. To use a token without keeping it, set PLATFORM_TOKEN instead."))
                .subcommand(Command::new("logout").about("Forget the sign-in kept on this machine"))
                .subcommand(Command::new("status").about("Who this program would act as, and against which address")),
        )
        .subcommand(
            Command::new("doctor")
                .about("Find out why something is not working")
                .long_about("Find out why something is not working.\n\nLooks at each thing a command depends on, in the order a request meets them: this program's settings, finding and reaching the API's address, the API's description, and whether the API accepts who you are signed in as. Says which one is wrong and what to do. With no part named, all of them.")
                .subcommand(Command::new("config").about("This program's settings, and the proxy it would use"))
                .subcommand(Command::new("network").about("Whether the API's address can be found and reached"))
                .subcommand(Command::new("api").about("Whether the API's description can be had, which the commands are made from"))
                .subcommand(Command::new("auth").about("Whether the API accepts who you are signed in as, and what they may do")),
        )
        .subcommand(
            Command::new("api")
                .about("Ask a route of the API by its address")
                .long_about("Ask a route of the API by its address, whether or not this program knows of it.\n\n  platform api GET /apps\n  platform api POST /apps/shop/environments/production/backups --input '{\"note\":\"before upgrade\"}'\n\nA script that must not change when a command's name does can use this.")
                .arg(Arg::new("method").required(true).value_name("METHOD").help("GET, POST, PUT, PATCH or DELETE"))
                .arg(Arg::new("path").required(true).value_name("PATH").help("The route under /api/v1, such as /apps/shop"))
                .arg(Arg::new("query").long("query").short('q').action(ArgAction::Append).value_name("NAME=VALUE").help("A query parameter; give it once for each"))
                .arg(Arg::new("input").long("input").value_name("JSON|@FILE|-").help("The request body as JSON: written out, from a file (@body.json) or from standard input (-)"))
                .arg(Arg::new("upload").long("upload").value_name("FILE|-").conflicts_with("input").help("Send a file's bytes as the request body"))
                .arg(Arg::new("out").long("out").value_name("FILE").help("Write the answer to a file")),
        )
        .subcommand(
            Command::new("update")
                .about("Replace this program with the newest release")
                .long_about("Replace this program with the newest release.\n\nThe release for this machine is downloaded from the program's public repository and checked against the release's SHA-256 checksums before it replaces anything. A copy installed by Homebrew, Scoop or cargo is left to them, and you are told the command to use.\n\nOn a terminal, a line is shown at most once a day when a newer release exists. Set PLATFORM_NO_UPDATE_CHECK=1 to turn that off.")
                .arg(Arg::new("check").long("check").action(ArgAction::SetTrue).help("Only say whether a newer release exists"))
                .arg(Arg::new("force").long("force").action(ArgAction::SetTrue).help("Install the newest release even if this is already it")),
        )
        .subcommand(Command::new("operations").about("Every command the API gives, beside its route").arg(Arg::new("words").num_args(0..).value_name("WORDS").help("Show only those whose command, route or summary has every one of these words")))
}

/// What must be known before the commands can be built: which API to ask.
fn early(arguments: &[String]) -> (Option<String>, Option<String>, bool, bool) {
    let mut found = (None, None, false, false);
    let mut index = 1;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        let mut take = |name: &str| -> Option<String> {
            if let Some(value) = argument.strip_prefix(&format!("--{name}=")) {
                return Some(value.to_owned());
            }
            if argument == format!("--{name}") {
                index += 1;
                return arguments.get(index).cloned();
            }
            None
        };
        if let Some(url) = take("api-url") {
            found.0 = Some(url);
        } else if let Some(profile) = take("profile") {
            found.1 = Some(profile);
        } else if argument == "--refresh" {
            found.2 = true;
        } else if argument == "--debug" {
            found.3 = true;
        }
        index += 1;
    }
    found
}

fn words_of(matches: &ArgMatches) -> (Vec<String>, &ArgMatches) {
    let mut words = Vec::new();
    let mut current = matches;
    while let Some((name, inner)) = current.subcommand() {
        words.push(name.to_owned());
        current = inner;
    }
    (words, current)
}

fn list_operations(root: &tree::Group, operations: &[Operation], words: &[String], json: bool) {
    let mut lines = Vec::new();
    tree::lines(root, &[], &mut lines);
    let mut rows: Vec<(String, &Operation)> = Vec::new();
    for (path, indexes) in &lines {
        for &index in indexes {
            let operation = &operations[index];
            let values = operation.arguments();
            rows.push((format!("platform {}{values}", path.join(" ")), operation));
        }
    }
    rows.retain(|(command, operation)| {
        let text = format!("{command} {} {} {}", operation.line(), operation.tag, operation.summary).to_lowercase();
        words.iter().all(|word| text.contains(&word.to_lowercase()))
    });
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if json {
        let shown: Vec<serde_json::Value> = rows.iter().map(|(command, operation)| serde_json::json!({ "command": command, "method": operation.method, "path": operation.path, "group": operation.tag, "summary": operation.summary, "permissions": operation.permissions })).collect();
        println!("{}", serde_json::to_string_pretty(&shown).unwrap_or_default());
        return;
    }
    if rows.is_empty() {
        println!("Nothing matches.");
        return;
    }
    let width = rows.iter().map(|(command, _)| command.len()).max().unwrap_or(0);
    let route = rows.iter().map(|(_, operation)| operation.line().len()).max().unwrap_or(0);
    for (command, operation) in &rows {
        println!("{command:<width$}  {:<route$}  {}", operation.line(), operation.summary);
    }
}

fn raw_request(api: &Api, matches: &ArgMatches) -> Result<commands::Request> {
    let method = matches.get_one::<String>("method").map(|method| method.to_ascii_uppercase()).unwrap_or_default();
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return Err(
            Failure::Usage(format!("{method} is not a method the API takes: GET, POST, PUT, PATCH or DELETE")).into()
        );
    }
    let path = matches.get_one::<String>("path").cloned().unwrap_or_default();
    if !path.starts_with('/') || path.contains('?') || path.contains('#') {
        return Err(Failure::Usage(
            "the path is a route under /api/v1, such as /apps; give query parameters with --query name=value"
                .to_owned(),
        )
        .into());
    }
    let path = path.strip_prefix("/api/v1").filter(|rest| rest.starts_with('/')).unwrap_or(&path);
    let segments: Vec<String> = path.split('/').filter(|part| !part.is_empty()).map(str::to_owned).collect();
    let mut query = Vec::new();
    for pair in matches.get_many::<String>("query").into_iter().flatten() {
        let (name, value) =
            pair.split_once('=').ok_or_else(|| Failure::Usage("--query takes name=value".to_owned()))?;
        query.push((name.to_owned(), value.to_owned()));
    }
    let mut shown_body = None;
    let mut upload_bytes = None;
    let body = if let Some(source) = matches.get_one::<String>("upload") {
        let bytes = if source == "-" {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin().lock(), &mut bytes)?;
            bytes
        } else {
            std::fs::read(source).map_err(|cause| Failure::Usage(format!("could not read {source}: {cause}")))?
        };
        upload_bytes = Some(bytes.len());
        http::Body::Raw(bytes)
    } else if let Some(given) = matches.get_one::<String>("input") {
        let value = commands::read_input(given)?;
        let bytes = serde_json::to_vec(&value)?;
        shown_body = Some(value);
        http::Body::Json(bytes)
    } else {
        http::Body::None
    };
    let method = reqwest::Method::from_bytes(method.as_bytes())?;
    Ok(commands::Request {
        prepared: http::Prepared { method, url: api.route(&segments, &query)?, body },
        permission: None,
        problems: Vec::new(),
        shown_body,
        upload_bytes,
    })
}

fn run() -> Result<()> {
    let arguments: Vec<String> = std::env::args().collect();
    let (flag_url, flag_profile, refresh, debug) = early(&arguments);
    let settings = config::settings(flag_url.as_deref(), flag_profile.as_deref())?;
    let api = Api::new(&settings.api_url, debug).map_err(|cause| Failure::Usage(format!("{cause:#}")))?;

    // Signing in and finding out what is wrong must work when the API's
    // description cannot be had, so they do not wait on it.
    let first = arguments.iter().skip(1).find(|argument| !argument.starts_with('-')).map(String::as_str);
    let local = arguments.windows(2).any(|pair| pair[0] == "apps" && matches!(pair[1].as_str(), "deploy" | "link"));
    let needs_api = !local && !matches!(first, Some("auth" | "doctor" | "api" | "update"));

    let mut loaded = if needs_api { Some(spec::load(&settings, &api, refresh)) } else { None };
    loop {
        let mut index: HashMap<Vec<String>, Vec<usize>> = HashMap::new();
        let mut command = own_commands();
        let mut planned = None;
        let mut note = None;
        if let Some(Ok(found)) = &loaded {
            let root = tree::plan(&found.operations, OWN_COMMANDS);
            command = commands::add_children(command, &root, &[], &found.operations, &mut index);
            if let Some(why) = &found.stale_because {
                note = Some(format!("warning: using the copy of the API's commands kept {} minutes ago, since a new one could not be had: {why}", found.age_seconds / 60));
            }
            planned = Some(root);
        }
        if command.find_subcommand("apps").is_none() {
            command = command.subcommand(Command::new("apps").subcommand_required(true));
        }
        command = command.mut_subcommand("apps", deploy::commands);
        let matches = match command.try_get_matches_from(&arguments) {
            Ok(matches) => matches,
            Err(error) => {
                // A command this copy of the description does not have may
                // have been added since: ask again before saying no.
                let unknown = matches!(error.kind(), ErrorKind::InvalidSubcommand | ErrorKind::UnknownArgument);
                if unknown && matches!(&loaded, Some(Ok(found)) if !found.fetched_now) {
                    loaded = Some(spec::load(&settings, &api, true));
                    continue;
                }
                if unknown {
                    if let Some(Err(cause)) = &loaded {
                        let _ = error.print();
                        eprintln!("\nThe API's commands could not be loaded from {}: {cause:#}\nRun `platform doctor` to find out why.", settings.api_url);
                        return Err(Failure::Quiet(4).into());
                    }
                }
                error.exit();
            }
        };
        if let Some(note) = note {
            eprintln!("{note}");
        }
        let globals = Globals {
            json: matches.get_flag("json"),
            table: matches.get_flag("table"),
            dry_run: matches.get_flag("dry-run"),
            debug,
            yes: matches.get_flag("yes"),
        };
        let (words, last) = words_of(&matches);
        let named: Vec<&str> = words.iter().map(String::as_str).collect();
        return match named.as_slice() {
            ["apps", "deploy" | "link"] => deploy::run(&settings, &api, last, &globals, named[1] == "link"),
            ["auth", "login"] => auth::login(&settings, &api, last.get_flag("no-browser")),
            ["auth", "token"] => auth::save_token(&settings, &api),
            ["auth", "logout"] => auth::logout(&settings),
            ["auth", "status"] => auth::status(&settings, globals.json),
            ["update"] => update::run(last.get_flag("check"), last.get_flag("force")),
            ["doctor"] => doctor::run(&settings, &api, None, globals.json),
            ["doctor", part] => doctor::run(&settings, &api, Some(part), globals.json),
            ["api"] => commands::send(
                &settings,
                &api,
                &raw_request(&api, last)?,
                last.get_one::<String>("out").map(String::as_str),
                &globals,
            ),
            ["operations"] => match (&loaded, &planned) {
                (Some(Ok(found)), Some(root)) => {
                    let wanted: Vec<String> =
                        last.get_many::<String>("words").map(|words| words.cloned().collect()).unwrap_or_default();
                    list_operations(root, &found.operations, &wanted, globals.json);
                    Ok(())
                }
                (Some(Err(cause)), _) => Err(Failure::Network(format!(
                    "the API's commands could not be loaded from {}: {cause:#}\nRun `platform doctor` to find out why.",
                    settings.api_url
                ))
                .into()),
                _ => Ok(()),
            },
            _ => {
                let (Some(Ok(found)), Some(candidates)) = (&loaded, index.get(&words)) else {
                    return Err(Failure::Usage(format!("`platform {}` is not a command", words.join(" "))).into());
                };
                let request = commands::request(&api, &words, candidates, &found.operations, last)?;
                commands::send(
                    &settings,
                    &api,
                    &request,
                    last.try_get_one::<String>("out").ok().flatten().map(String::as_str),
                    &globals,
                )
            }
        };
    }
}

/// Whether this run was `platform update`, which says for itself what there is.
fn was_update() -> bool {
    std::env::args().skip(1).find(|argument| !argument.starts_with('-')).as_deref() == Some("update")
}

fn main() -> ExitCode {
    let outcome = run();
    if !was_update() {
        if let Some(line) = config::config_dir().ok().and_then(|dir| update::notice(&dir)) {
            eprint!("{line}");
        }
    }
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let (status, quiet) = match error.downcast_ref::<Failure>() {
                Some(Failure::Usage(_)) => (2, false),
                Some(Failure::SignIn(_)) => (3, false),
                Some(Failure::Network(_)) => (4, false),
                Some(Failure::Quiet(status)) => (*status, true),
                Some(Failure::Api(_)) | None => (1, false),
            };
            if !quiet {
                eprintln!("error: {error:#}");
            }
            ExitCode::from(status)
        }
    }
}
