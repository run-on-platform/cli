//! The API's operations as commands: built from the description each run,
//! and turned back into requests.

use std::collections::HashMap;
use std::io::{IsTerminal, Read, Write};

use anyhow::{anyhow, Context, Result};
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command};
use reqwest::Method;
use serde_json::{Map, Value};

use crate::auth::{self, Bearer};
use crate::config::{self, Settings};
use crate::http::{Api, Body, Prepared};
use crate::json::Json;
use crate::spec::{Field, Kind, Operation};
use crate::tree::{Group, Leaf};
use crate::{output, Failure, Globals};

/// The flags every command has. A field of the API's with one of these
/// names is given as `--field-<name>`.
pub const OWN_FLAGS: &[&str] = &[
    "api-url", "profile", "json", "table", "dry-run", "debug", "yes", "refresh", "input", "upload", "out", "help",
    "version",
];

/// `regionId` and `region_id` are both `region-id`.
pub fn kebab(name: &str) -> String {
    let mut out = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if index > 0 && !out.ends_with('-') {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    Body,
    Query,
}

/// The flag a field is given with, and the name clap knows it by.
fn flag_of(field: &Field, place: Place, operation: &Operation) -> (String, String) {
    let mut flag = kebab(&field.name);
    let clashes_with_body = place == Place::Query
        && operation.body.as_ref().is_some_and(|fields| fields.iter().any(|other| kebab(&other.name) == flag));
    if flag == "env" && operation.needs_env() {
        flag = "field-env".to_owned();
    } else if clashes_with_body {
        flag = format!("query-{flag}");
    } else if flag.is_empty() || OWN_FLAGS.contains(&flag.as_str()) {
        flag = format!("field-{flag}");
    }
    let id = format!("{}:{flag}", if place == Place::Body { "body" } else { "query" });
    (flag, id)
}

fn fields_of(operation: &Operation) -> Vec<(&Field, Place)> {
    operation
        .body
        .iter()
        .flatten()
        .map(|field| (field, Place::Body))
        .chain(operation.query.iter().map(|field| (field, Place::Query)))
        .collect()
}

fn help_of(field: &Field) -> String {
    let mut help = field.description.clone();
    let mut notes: Vec<String> = Vec::new();
    if !field.choices.is_empty() {
        notes.push(format!("one of: {}", field.choices.join(", ")));
    }
    match field.kind {
        Kind::TextList | Kind::List => notes.push("give it once for each".to_owned()),
        Kind::Object => notes.push("key=value, once for each, or one JSON object".to_owned()),
        _ => {}
    }
    if field.nullable {
        notes.push("`null` for none".to_owned());
    }
    if field.required {
        notes.push("required".to_owned());
    }
    if !notes.is_empty() {
        help = format!(
            "{}[{}]",
            if help.is_empty() { String::new() } else { format!("{} ", help.trim_end()) },
            notes.join("; ")
        );
    }
    help
}

fn arg_of(field: &Field, flag: &str, id: &str) -> Arg {
    let arg = Arg::new(id.to_owned()).long(flag.to_owned()).help(help_of(field)).help_heading("Fields");
    match field.kind {
        // `--flag` alone is true; `--flag=false` says no. The value must be
        // joined with `=` so that the flag never takes the next word.
        Kind::Bool => arg
            .action(ArgAction::Set)
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("true")
            .value_name("true|false"),
        Kind::TextList | Kind::List | Kind::Object => arg.action(ArgAction::Append).value_name("VALUE"),
        _ => arg.action(ArgAction::Set).value_name("VALUE"),
    }
}

fn usage_of(words: &[String], operation: &Operation) -> String {
    let values = operation.arguments();
    format!("platform {}{values} [OPTIONS]", words.join(" "))
}

fn leaf_command(leaf: &Leaf, words: &[String], operations: &[Operation]) -> Command {
    let chosen: Vec<&Operation> = leaf.operations.iter().map(|&index| &operations[index]).collect();
    let first = chosen[0];
    let mut about = first.summary.clone();
    let mut long = String::new();
    for operation in &chosen {
        if chosen.len() > 1 {
            long.push_str(&format!("{}\n  {}\n\n", usage_of(words, operation), operation.summary));
        } else {
            long.push_str(&format!("{}\n\n", operation.summary));
        }
        if !operation.description.is_empty() {
            long.push_str(&format!("{}\n\n", operation.description));
        }
        long.push_str(&format!("{}\n\n", operation.line()));
    }
    if chosen.len() > 1 {
        about = chosen.iter().map(|operation| operation.summary.as_str()).collect::<Vec<_>>().join("; or: ");
    }
    let (fewest, most) = (
        chosen.iter().map(|operation| operation.path_params.len()).min().unwrap_or(0),
        chosen.iter().map(|operation| operation.path_params.len()).max().unwrap_or(0),
    );
    let mut command = Command::new(leaf.name.clone())
        .about(about)
        .long_about(long.trim_end().to_owned())
        .override_usage(chosen.iter().map(|operation| usage_of(words, operation)).collect::<Vec<_>>().join("\n       "))
        .visible_aliases(leaf.aliases.clone());
    if chosen.iter().any(|operation| operation.needs_env()) {
        command = command.arg(
            Arg::new("environment-name")
                .long("env")
                .required(true)
                .value_parser(["production", "staging"])
                .help("Target environment. There is no default."),
        );
    }
    if most > 0 {
        let names: Vec<String> = chosen
            .iter()
            .max_by_key(|operation| operation.path_params.len())
            .map(|operation| operation.path_params.clone())
            .unwrap_or_default();
        command = command.arg(
            Arg::new("values")
                .num_args(fewest..=most)
                .required(fewest > 0)
                .value_name("VALUE")
                .help(format!("The values in the address, in order: {}", names.join(", "))),
        );
    }
    let mut seen: Vec<String> = Vec::new();
    for operation in &chosen {
        for (field, place) in fields_of(operation) {
            let (flag, id) = flag_of(field, place, operation);
            if !seen.contains(&id) {
                seen.push(id.clone());
                command = command.arg(arg_of(field, &flag, &id));
            }
        }
    }
    let takes_body = chosen.iter().any(|operation| operation.method != "GET" && operation.method != "DELETE");
    if takes_body {
        command = command
            .arg(Arg::new("input").long("input").value_name("JSON|@FILE|-").help("The whole request body as JSON: written out, read from a file (@body.json) or from standard input (-). Fields given as flags are set over it").help_heading("Request"))
            .arg(Arg::new("upload").long("upload").value_name("FILE|-").help("Send a file's bytes as the request body, for the routes that take a file and not JSON").conflicts_with("input").help_heading("Request"));
    }
    command.arg(
        Arg::new("out")
            .long("out")
            .value_name("FILE")
            .help("Write the answer to a file instead of the terminal: for a download")
            .help_heading("Request"),
    )
}

fn group_command(
    group: &Group,
    words: &[String],
    operations: &[Operation],
    index: &mut HashMap<Vec<String>, Vec<usize>>,
) -> Command {
    let mut tags: Vec<&str> = Vec::new();
    let mut collect = |leaf: &Leaf| {
        for &operation in &leaf.operations {
            let tag = operations[operation].tag.as_str();
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    };
    fn each<'a>(group: &'a Group, visit: &mut dyn FnMut(&'a Leaf)) {
        group.leaves.iter().for_each(&mut *visit);
        group.groups.iter().for_each(|inner| each(inner, visit));
    }
    each(group, &mut collect);
    let about = if tags.len() > 4 { format!("{}, and more", tags[..4].join(", ")) } else { tags.join(", ") };
    let mut command =
        Command::new(group.name.clone()).about(about).subcommand_required(true).arg_required_else_help(true);
    command = add_children(command, group, words, operations, index);
    command
}

/// Adds a group's commands and the groups inside it to `command`, and
/// records which operations each command line stands for.
pub fn add_children(
    mut command: Command,
    group: &Group,
    words: &[String],
    operations: &[Operation],
    index: &mut HashMap<Vec<String>, Vec<usize>>,
) -> Command {
    for leaf in &group.leaves {
        let mut path = words.to_vec();
        path.push(leaf.name.clone());
        command = command.subcommand(leaf_command(leaf, &path, operations));
        index.insert(path, leaf.operations.clone());
    }
    for inner in &group.groups {
        let mut path = words.to_vec();
        path.push(inner.name.clone());
        command = command.subcommand(group_command(inner, &path, operations, index));
    }
    command
}

fn given(matches: &ArgMatches, id: &str) -> bool {
    matches.try_contains_id(id).unwrap_or(false) && matches.value_source(id) == Some(ValueSource::CommandLine)
}

fn usage(message: impl Into<String>) -> anyhow::Error {
    Failure::Usage(message.into()).into()
}

fn one(field: &Field, flag: &str, text: &str) -> Result<Value> {
    if field.nullable && text == "null" {
        return Ok(Value::Null);
    }
    match field.kind {
        Kind::Bool => match text {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(usage(format!("--{flag} is true or false: write --{flag} or --{flag}=false"))),
        },
        Kind::Integer => text
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| usage(format!("--{flag} takes a whole number, not \"{text}\""))),
        Kind::Number => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| usage(format!("--{flag} takes a number, not \"{text}\""))),
        Kind::Text | Kind::TextList => Ok(Value::String(text.to_owned())),
        Kind::List | Kind::Any | Kind::Object => {
            Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned())))
        }
    }
}

/// What was given for a field, as the value the API takes.
fn value_of(field: &Field, flag: &str, given: &[String]) -> Result<Value> {
    match field.kind {
        Kind::TextList | Kind::List => {
            if field.nullable && given == ["null"] {
                return Ok(Value::Null);
            }
            given.iter().map(|text| one(field, flag, text)).collect::<Result<Vec<_>>>().map(Value::Array)
        }
        Kind::Object => {
            let mut object = Map::new();
            for text in given {
                if text.trim_start().starts_with('{') {
                    let parsed: Value = serde_json::from_str(text)
                        .map_err(|cause| usage(format!("--{flag} was given JSON that does not parse: {cause}")))?;
                    object.extend(parsed.as_object().cloned().unwrap_or_default());
                } else {
                    let (key, value) = text
                        .split_once('=')
                        .ok_or_else(|| usage(format!("--{flag} takes key=value, or one JSON object")))?;
                    object.insert(key.to_owned(), Value::String(value.to_owned()));
                }
            }
            Ok(Value::Object(object))
        }
        _ => one(field, flag, given.last().map_or("", String::as_str)),
    }
}

fn read_source(source: &str, what: &str) -> Result<Vec<u8>> {
    if source == "-" {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut bytes)
            .with_context(|| format!("could not read {what} from standard input"))?;
        return Ok(bytes);
    }
    std::fs::read(source).with_context(|| format!("could not read {what} from {source}"))
}

/// `--input`: JSON written out, `@file`, or `-` for standard input.
pub fn read_input(given: &str) -> Result<Value> {
    let text = if given == "-" {
        String::from_utf8(read_source("-", "the request body")?)
            .map_err(|_| usage("the request body on standard input is not text"))?
    } else if let Some(path) = given.strip_prefix('@') {
        String::from_utf8(read_source(path, "the request body")?).map_err(|_| usage(format!("{path} is not text")))?
    } else {
        given.to_owned()
    };
    serde_json::from_str(&text).map_err(|cause| usage(format!("--input is not JSON: {cause}")))
}

pub struct Request {
    pub prepared: Prepared,
    pub permission: Option<String>,
    /// What a dry run can tell is wrong before anything is sent.
    pub problems: Vec<String>,
    /// The body as JSON, to show in a dry run; `None` where there is none or it is a file.
    pub shown_body: Option<Value>,
    pub upload_bytes: Option<usize>,
}

/// The request a command line stands for.
pub fn request(
    api: &Api,
    words: &[String],
    candidates: &[usize],
    operations: &[Operation],
    matches: &ArgMatches,
) -> Result<Request> {
    let values: Vec<String> = matches
        .try_get_many::<String>("values")
        .ok()
        .flatten()
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    let operation = candidates
        .iter()
        .map(|&index| &operations[index])
        .find(|operation| operation.path_params.len() == values.len())
        .ok_or_else(|| {
            let ways: Vec<String> = candidates.iter().map(|&index| usage_of(words, &operations[index])).collect();
            usage(format!(
                "{} value{} given, which fits none of:\n  {}",
                values.len(),
                if values.len() == 1 { " was" } else { "s were" },
                ways.join("\n  ")
            ))
        })?;

    // A flag of this command that belongs to another of its routes is a mistake worth saying.
    for &index in candidates {
        for (field, place) in fields_of(&operations[index]) {
            let (flag, id) = flag_of(field, place, &operations[index]);
            let here =
                fields_of(operation).iter().any(|(other, other_place)| flag_of(other, *other_place, operation).1 == id);
            if !here && given(matches, &id) {
                return Err(usage(format!(
                    "--{flag} does not apply to {} (it is for {})",
                    operation.line(),
                    operations[index].line()
                )));
            }
        }
    }

    let mut values = values.into_iter();
    let segments: Vec<String> = operation
        .path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| match part {
            "{environment}" if operation.needs_env() => {
                matches.get_one::<String>("environment-name").expect("required by clap").clone()
            }
            _ if part.starts_with('{') => values.next().unwrap_or_default(),
            _ => part.to_owned(),
        })
        .collect();

    let collect = |field: &Field, place: Place| -> Result<Option<Value>> {
        let (flag, id) = flag_of(field, place, operation);
        if !given(matches, &id) {
            return Ok(None);
        }
        let texts: Vec<String> =
            matches.get_many::<String>(&id).map(|values| values.cloned().collect()).unwrap_or_default();
        value_of(field, &flag, &texts).map(Some)
    };

    let mut query: Vec<(String, String)> = Vec::new();
    for field in &operation.query {
        if let Some(value) = collect(field, Place::Query)? {
            query.push((field.name.clone(), value.as_str().map_or_else(|| value.to_string(), str::to_owned)));
        }
    }

    let input = matches.try_get_one::<String>("input").ok().flatten();
    let upload = matches.try_get_one::<String>("upload").ok().flatten();
    let mut problems: Vec<String> = Vec::new();
    let mut shown_body = None;
    let mut upload_bytes = None;
    let body = if let Some(source) = upload {
        if operation.body.is_some() {
            return Err(usage(format!(
                "{} takes JSON, not a file: give its fields as flags or with --input",
                operation.line()
            )));
        }
        let bytes = read_source(source, "the file")?;
        upload_bytes = Some(bytes.len());
        Body::Raw(bytes)
    } else if let Some(fields) = &operation.body {
        let mut object = match input {
            Some(given) => match read_input(given)? {
                Value::Object(object) => object,
                _ => return Err(usage("--input must be a JSON object")),
            },
            None => Map::new(),
        };
        for field in fields {
            if let Some(value) = collect(field, Place::Body)? {
                object.insert(field.name.clone(), value);
            }
        }
        let missing: Vec<String> = fields
            .iter()
            .filter(|field| field.required && !object.contains_key(&field.name))
            .map(|field| format!("--{}", flag_of(field, Place::Body, operation).0))
            .collect();
        if !missing.is_empty() {
            problems.push(format!(
                "the API requires {} and {} not given",
                missing.join(", "),
                if missing.len() == 1 { "it was" } else { "they were" }
            ));
        }
        let value = Value::Object(object);
        let bytes = serde_json::to_vec(&value)?;
        shown_body = Some(value);
        Body::Json(bytes)
    } else if let Some(given) = input {
        // A route that declares no body may still be sent one.
        let value = read_input(given)?;
        let bytes = serde_json::to_vec(&value)?;
        shown_body = Some(value);
        Body::Json(bytes)
    } else {
        Body::None
    };

    let method = Method::from_bytes(operation.method.as_bytes())
        .map_err(|_| anyhow!("the API's description names a method this program does not know"))?;
    Ok(Request {
        prepared: Prepared { method, url: api.route(&segments, &query)?, body },
        permission: operation.permission(),
        problems,
        shown_body,
        upload_bytes,
    })
}

/// What the API said of a request it was asked to check and not carry out.
pub enum Checked {
    /// Nobody is signed in, so there was nobody to ask as.
    NotAsked,
    /// This API has no dry run: it found nothing at the address and did nothing.
    Unsupported,
    Accepted,
    Refused(Failure),
}

/// Asks the API whether it would let a request through. The body is sent
/// where it is JSON, since its fields are checked; a file is not, since a
/// dry run reads none.
fn check(settings: &Settings, api: &Api, request: &Request, bearer: Option<&Bearer>) -> Result<Checked> {
    let Some(bearer) = bearer else { return Ok(Checked::NotAsked) };
    let body = match &request.prepared.body {
        Body::Json(bytes) => Body::Json(bytes.clone()),
        Body::None | Body::Raw(_) => Body::None,
    };
    let asked = Prepared { method: request.prepared.method.clone(), url: api.dry_run_of(&request.prepared.url)?, body };
    let response = send_as(settings, api, &asked, bearer)?;
    // Only an API that checked says so. One that does not know of dry runs
    // answers "nothing here" unmarked, which is not a word about the request.
    if response.headers().get("x-dry-run").and_then(|value| value.to_str().ok()) != Some("true") {
        return Ok(Checked::Unsupported);
    }
    let status = response.status();
    if status.is_success() {
        return Ok(Checked::Accepted);
    }
    let body = response.bytes().map(|bytes| bytes.to_vec()).unwrap_or_default();
    Ok(Checked::Refused(api_failure(status, &body)))
}

/// `--dry-run`: says what would be sent, asks the API whether it would let
/// it through, and carries nothing out.
pub fn dry_run(
    settings: &Settings,
    api: &Api,
    request: &Request,
    bearer: Option<&Bearer>,
    globals: &Globals,
) -> Result<()> {
    let token = bearer.map_or_else(
        || "none: nobody is signed in, so the API would refuse this".to_owned(),
        |bearer| format!("{} (from {})", config::hint(&bearer.secret), bearer.source),
    );
    // What is known to be wrong here is not worth asking about.
    let checked = if request.problems.is_empty() { check(settings, api, request, bearer)? } else { Checked::NotAsked };
    let (verdict, said) = match &checked {
        Checked::NotAsked => ("not_asked", None),
        Checked::Unsupported => ("unsupported", None),
        Checked::Accepted => ("accepted", None),
        Checked::Refused(failure) => ("refused", Some(failure.to_string())),
    };
    if globals.json {
        let shown = serde_json::json!({
            "dryRun": true,
            "method": request.prepared.method.as_str(),
            "url": request.prepared.url.as_str(),
            "token": bearer.map(|bearer| config::hint(&bearer.secret)),
            "permission": request.permission,
            "body": request.shown_body,
            "uploadBytes": request.upload_bytes,
            "problems": request.problems,
            "api": { "verdict": verdict, "message": said },
        });
        println!("{}", serde_json::to_string_pretty(&shown)?);
    } else {
        println!("Dry run: nothing was done, and nothing has changed.\n");
        println!("{} {}", request.prepared.method, request.prepared.url);
        println!("Authorization: Bearer {token}");
        if let Some(permission) = &request.permission {
            println!("Needs the permission: {permission}");
        }
        if let Some(body) = &request.shown_body {
            println!("Content-Type: application/json\n\n{}", serde_json::to_string_pretty(body)?);
        }
        if let Some(bytes) = request.upload_bytes {
            println!("Content-Type: application/octet-stream\n\n({bytes} bytes of the file)");
        }
        println!();
        for problem in &request.problems {
            println!("Would be refused: {problem}.");
        }
        match &checked {
            Checked::Accepted => println!("The API checked this and would let it through: the token, what it reaches, the permission and the fields are all in order.\nWhat only carrying it out finds (a name already taken, something that does not exist, a limit reached) was not checked."),
            Checked::Refused(failure) => println!("The API checked this and would refuse it:\n{failure}"),
            Checked::Unsupported => println!("This API cannot check a request without carrying it out, so it was not asked: only what would be sent is shown."),
            Checked::NotAsked if request.problems.is_empty() => println!("The API was not asked, since nobody is signed in."),
            Checked::NotAsked => {}
        }
    }
    match checked {
        _ if !request.problems.is_empty() => Err(Failure::Quiet(2).into()),
        Checked::Refused(Failure::SignIn(_)) => Err(Failure::Quiet(3).into()),
        Checked::Refused(_) => Err(Failure::Quiet(1).into()),
        _ => Ok(()),
    }
}

/// Sends a request as whoever is signed in. A browser sign-in's secret may
/// have been replaced by another run since it was read: where the API
/// refuses it, the one that is there now is tried once.
pub(crate) fn send_as(
    settings: &Settings,
    api: &Api,
    prepared: &Prepared,
    bearer: &Bearer,
) -> Result<reqwest::blocking::Response> {
    let response = api.send(prepared, Some(&bearer.secret))?;
    if response.status().as_u16() == 401 && bearer.source != config::ENV_TOKEN && bearer.secret.starts_with("oat_") {
        if let Ok(renewed) = auth::renew_sign_in(settings, api, Some(&bearer.secret)) {
            return api.send(prepared, Some(&renewed));
        }
    }
    Ok(response)
}

fn confirm(request: &Request, globals: &Globals) -> Result<()> {
    if request.prepared.method != Method::DELETE || globals.yes {
        return Ok(());
    }
    let what = format!("DELETE {}", request.prepared.url.path());
    if !std::io::stdin().is_terminal() {
        return Err(usage(format!("{what} deletes something. Add --yes to do it without being asked.")));
    }
    eprint!("{what} deletes something and cannot be undone here. Type yes to go on: ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).context("could not read your answer")?;
    if answer.trim().eq_ignore_ascii_case("yes") {
        Ok(())
    } else {
        Err(usage("Nothing was deleted."))
    }
}

/// What the API said went wrong, as it words it.
pub fn api_failure(status: reqwest::StatusCode, body: &[u8]) -> Failure {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let text = |name: &str| error.and_then(|error| error.get(name)).and_then(Value::as_str).map(str::to_owned);
    let mut message = text("message").unwrap_or_else(|| format!("the API answered {status} with no explanation"));
    if let Some(fields) = error.and_then(|error| error.get("fields")).and_then(Value::as_object) {
        for (name, problem) in fields {
            message.push_str(&format!("\n  {name}: {}", problem.as_str().unwrap_or_default()));
        }
    }
    let code = text("code").unwrap_or_default();
    if let Some(id) = text("requestId") {
        message.push_str(&format!(
            "\n({}{status}; request id {id})",
            if code.is_empty() { String::new() } else { format!("{code}, ") }
        ));
    }
    match status.as_u16() {
        401 => Failure::SignIn(format!(
            "{message}\nRun `platform auth login`, or `platform auth status` to see who you are signed in as."
        )),
        _ => Failure::Api(message),
    }
}

/// Sends a request and shows its answer.
pub fn send(settings: &Settings, api: &Api, request: &Request, out: Option<&str>, globals: &Globals) -> Result<()> {
    let bearer = auth::bearer(settings, api, true)?;
    if globals.dry_run {
        return dry_run(settings, api, request, bearer.as_ref(), globals);
    }
    let Some(bearer) = bearer else {
        return Err(Failure::SignIn(format!("nobody is signed in to {}. Run `platform auth login`, or `platform auth token` to give an API token, or set {}.", settings.api_url, config::ENV_TOKEN)).into());
    };
    confirm(request, globals)?;
    let mut response = send_as(settings, api, &request.prepared, &bearer)?;
    let status = response.status();
    let is_json = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("application/json"));
    if !status.is_success() {
        let body = response.bytes().map(|bytes| bytes.to_vec()).unwrap_or_default();
        return Err(api_failure(status, &body).into());
    }
    if is_json && out.is_none() {
        let bytes = response.bytes().context("the answer could not be read")?;
        let answer: Json = serde_json::from_slice(&bytes).context("the API's answer is not JSON")?;
        let data = answer.get("data").cloned().unwrap_or(answer);
        output::print(&data, globals.json || (!globals.table && !std::io::stdout().is_terminal()));
        return Ok(());
    }
    // Anything else is a file or a stream: passed on as it arrives, never held whole.
    match out {
        Some(path) => {
            let mut file = std::fs::File::create(path).with_context(|| format!("could not create {path}"))?;
            let written = response.copy_to(&mut file).with_context(|| format!("could not write {path}"))?;
            eprintln!("Wrote {written} bytes to {path}.");
        }
        None => {
            let mut stdout = std::io::stdout().lock();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                let read = response.read(&mut buffer).context("the answer stopped arriving")?;
                if read == 0 || stdout.write_all(&buffer[..read]).and_then(|()| stdout.flush()).is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec;
    use crate::tree;
    use serde_json::json;

    fn document() -> Value {
        json!({ "paths": {
            "/apps": {
                "get": { "tags": ["Apps"], "summary": "The apps", "description": "Needs the permission `environment.read`.", "parameters": [{ "name": "page", "in": "query", "schema": { "type": "string" } }] },
                "post": { "tags": ["Apps"], "summary": "Create an app", "x-permissions": ["project.create"], "description": "Needs the permission `project.create`.", "parameters": [], "requestBody": { "content": { "application/json": { "schema": {
                    "type": "object", "properties": {
                        "name": { "type": "string" }, "regionId": { "type": "string" }, "valkey": { "type": "boolean" }, "replicas": { "type": "integer" },
                        "tags": { "type": "array", "items": { "type": "string" } }, "env": { "type": "object" }, "limit": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
                        "json": { "type": "string" }
                    }, "required": ["name", "regionId"] } } } } }
            },
            "/apps/{appId}": {
                "get": { "tags": ["Apps"], "summary": "One app", "description": "", "parameters": [] },
                "delete": { "tags": ["Apps"], "summary": "Delete an app", "description": "", "parameters": [] }
            },
            "/apps/{appId}/environments": { "get": {} },
            "/apps/{appId}/environments/{environment}": { "get": {}, "delete": {} },
            "/apps/{appId}/environments/{environment}/backups": { "get": {}, "post": {} },
            "/apps/{appId}/environments/{environment}/backups/{backupId}/restore": { "post": {} },
            "/apps/{appId}/environments/staging": { "put": {} },
            "/apps/{appId}/environments/staging/wake": { "post": {} },
            "/sandboxes/{sandbox}/files": { "put": { "tags": ["Sandboxes"], "summary": "Write a file", "description": "", "parameters": [{ "name": "path", "in": "query", "schema": { "type": "string" } }] } }
        } })
    }

    fn build(arguments: &[&str]) -> Result<Request> {
        let operations = spec::parse(&document()).unwrap();
        let mut index = HashMap::new();
        let command = add_children(
            Command::new("platform").no_binary_name(true),
            &tree::plan(&operations, &[]),
            &[],
            &operations,
            &mut index,
        );
        let matches = command.try_get_matches_from(arguments).map_err(|cause| anyhow!("{cause}"))?;
        let mut words = Vec::new();
        let mut current = &matches;
        while let Some((name, inner)) = current.subcommand() {
            words.push(name.to_owned());
            current = inner;
        }
        let api = Api::new("https://app.example.com", false).unwrap();
        request(&api, &words, &index[&words], &operations, current)
    }

    fn body(request: &Request) -> Value {
        request.shown_body.clone().unwrap()
    }

    #[test]
    fn apps_have_one_id_and_an_explicit_target_for_environment_work() {
        for (args, path) in [
            (vec!["apps", "backups", "list", "shop", "--env", "staging"], "staging/backups"),
            (
                vec!["apps", "backups", "restore", "shop", "bak_1", "--env", "production"],
                "production/backups/bak_1/restore",
            ),
            (vec!["apps", "environments", "get", "shop", "--env", "staging"], "staging"),
            (vec!["apps", "staging", "create", "shop"], "staging"),
            (vec!["apps", "staging", "wake", "shop"], "staging/wake"),
        ] {
            assert_eq!(build(&args).unwrap().prepared.url.path(), format!("/api/v1/apps/shop/environments/{path}"));
        }
        assert!(build(&["apps", "backups", "create", "shop"]).is_err());
        assert!(build(&["apps", "backups", "create", "shop", "--env", "other"]).is_err());
        assert!(build(&["apps", "staging", "wake", "shop", "--env", "production"]).is_err());
    }

    #[test]
    fn names_become_flags() {
        assert_eq!(kebab("regionId"), "region-id");
        assert_eq!(kebab("timeout_seconds"), "timeout-seconds");
        assert_eq!(kebab("adminEmail"), "admin-email");
        assert_eq!(kebab("URL"), "u-r-l");
        assert_eq!(kebab("php"), "php");
    }

    #[test]
    fn flags_become_the_body_each_as_its_own_kind() {
        let made = build(&[
            "apps",
            "create",
            "--name",
            "Shop",
            "--region-id",
            "syd",
            "--valkey",
            "--replicas",
            "2",
            "--tags",
            "a",
            "--tags",
            "b,c",
            "--env",
            "A=1",
            "--env",
            "B=x=y",
            "--limit",
            "null",
        ])
        .unwrap();
        assert_eq!(made.prepared.method, Method::POST);
        assert_eq!(made.prepared.url.as_str(), "https://app.example.com/api/v1/apps");
        assert_eq!(
            body(&made),
            json!({ "name": "Shop", "regionId": "syd", "valkey": true, "replicas": 2, "tags": ["a", "b,c"], "env": { "A": "1", "B": "x=y" }, "limit": null })
        );
        assert_eq!(made.permission.as_deref(), Some("project.create"));
        assert!(made.problems.is_empty());
        assert_eq!(
            body(&build(&["apps", "create", "--name", "x", "--region-id", "y", "--valkey=false"]).unwrap())["valkey"],
            json!(false)
        );
    }

    #[test]
    fn a_whole_body_can_be_given_and_flags_are_set_over_it() {
        let made = build(&[
            "apps",
            "create",
            "--input",
            r#"{"name":"From input","regionId":"syd","extra":[1]}"#,
            "--name",
            "From flag",
        ])
        .unwrap();
        assert_eq!(body(&made), json!({ "name": "From flag", "regionId": "syd", "extra": [1] }));
        assert!(build(&["apps", "create", "--input", "[1]"]).is_err());
        assert!(build(&["apps", "create", "--input", "{nope"]).is_err());
    }

    #[test]
    fn what_is_required_and_missing_is_a_problem_a_dry_run_can_name() {
        let made = build(&["apps", "create", "--name", "Shop"]).unwrap();
        assert_eq!(made.problems, ["the API requires --region-id and it was not given"]);
    }

    #[test]
    fn a_value_of_the_wrong_kind_is_refused_here() {
        assert!(build(&["apps", "create", "--replicas", "two"]).is_err());
        assert!(build(&["apps", "create", "--valkey=maybe"]).is_err());
    }

    #[test]
    fn lists_and_individual_apps_have_distinct_arguments() {
        let list = build(&["apps", "list", "--page", "2"]).unwrap();
        assert_eq!(list.prepared.url.as_str(), "https://app.example.com/api/v1/apps?page=2");
        assert!(matches!(list.prepared.body, Body::None));
        let item = build(&["apps", "get", "my shop"]).unwrap();
        assert_eq!(item.prepared.url.as_str(), "https://app.example.com/api/v1/apps/my%20shop");
        // A flag of the list's is not taken for one app.
        assert!(build(&["apps", "get", "shop", "--page", "2"]).is_err());
        assert!(build(&["apps", "get", "a", "b"]).is_err());
        assert!(build(&["apps", "delete"]).is_err());
    }

    #[test]
    fn a_field_named_like_one_of_this_programs_flags_is_still_reachable() {
        let made = build(&["apps", "create", "--name", "x", "--region-id", "y", "--field-json", "v"]).unwrap();
        assert_eq!(body(&made)["json"], json!("v"));
    }

    #[test]
    fn a_route_with_no_json_body_sends_none_and_takes_a_file() {
        let made = build(&["sandboxes", "files", "sb_1", "--path", "/tmp/a b"]).unwrap();
        assert!(matches!(made.prepared.body, Body::None));
        assert_eq!(made.prepared.url.query(), Some("path=%2Ftmp%2Fa+b"));
        assert!(build(&["apps", "create", "--upload", "/nonexistent"]).is_err(), "a JSON route does not take a file");
    }

    #[test]
    fn the_apis_own_words_are_what_a_failure_says() {
        let failure = api_failure(reqwest::StatusCode::UNPROCESSABLE_ENTITY, br#"{"error":{"code":"validation","message":"Check the fields named.","fields":{"slug":"Taken."},"requestId":"req_1"}}"#);
        let Failure::Api(message) = failure else { panic!("not an API failure") };
        assert_eq!(
            message,
            "Check the fields named.\n  slug: Taken.\n(validation, 422 Unprocessable Entity; request id req_1)"
        );
        assert!(matches!(api_failure(reqwest::StatusCode::UNAUTHORIZED, b"{}"), Failure::SignIn(_)));
        assert!(matches!(api_failure(reqwest::StatusCode::BAD_GATEWAY, b"<html>"), Failure::Api(_)));
    }
}
