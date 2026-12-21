//! The API's own description of itself (`/api/v1/openapi.json`), which is
//! where this program's commands come from.
//!
//! Nothing about a route is written here: the dashboard generates the
//! description from its table of routes, and the commands are made from the
//! description each time the program runs. So a route added to the API is a
//! command with nothing rebuilt. A copy is kept for an hour so that most runs
//! ask for nothing, and is fetched again at once when someone asks for a
//! command the copy does not have.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Settings;
use crate::http::Api;

/// How long a copy is used without asking again.
const FRESH_SECONDS: u64 = 60 * 60;
const MAX_SPEC_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Bool,
    Integer,
    Number,
    Text,
    /// A list of text: the flag is given once for each.
    TextList,
    /// A list of anything else: each is read as JSON.
    List,
    /// Named values: `key=value` once for each, or one JSON object.
    Object,
    /// Read as JSON where it is JSON, and as text where it is not.
    Any,
}

#[derive(Clone, Debug)]
pub struct Field {
    /// The field's name in the request body, or the query parameter's name.
    pub name: String,
    pub kind: Kind,
    pub nullable: bool,
    pub description: String,
    pub choices: Vec<String>,
    pub required: bool,
}

#[derive(Clone, Debug)]
pub struct Operation {
    pub method: String,
    /// Under `/api/v1`, with `{name}` for each part that is a value.
    pub path: String,
    pub tag: String,
    pub summary: String,
    pub description: String,
    pub permissions: Vec<String>,
    pub path_params: Vec<String>,
    pub query: Vec<Field>,
    /// The body's fields, or `None` where the route declares no JSON body.
    pub body: Option<Vec<Field>>,
}

impl Operation {
    /// Environment names are required flags. Other path values remain positional.
    pub fn needs_env(&self) -> bool {
        self.path.starts_with("/apps/{appId}/environments/{environment}")
    }

    pub fn arguments(&self) -> String {
        let mut args: String = self.path_params.iter().map(|name| format!(" <{name}>")).collect();
        if self.needs_env() {
            args.push_str(" --env <production|staging>");
        }
        args
    }

    pub fn permission(&self) -> Option<String> {
        (!self.permissions.is_empty()).then(|| self.permissions.join(", "))
    }

    pub fn line(&self) -> String {
        format!("{} {}", self.method, self.path)
    }
}

pub struct Spec {
    pub operations: Vec<Operation>,
    /// Seconds since this copy was fetched; 0 when it was fetched just now.
    pub age_seconds: u64,
    pub fetched_now: bool,
    /// Why a newer copy could not be had, where an old one is being used.
    pub stale_because: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

pub fn cache_path(settings: &Settings) -> PathBuf {
    let digest = Sha256::digest(settings.api_url.as_bytes());
    let name: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    settings.dir.join(format!("api-apps-{name}.json"))
}

fn read_cache(settings: &Settings) -> Option<(u64, Value)> {
    let text = std::fs::read_to_string(cache_path(settings)).ok()?;
    let kept: Value = serde_json::from_str(&text).ok()?;
    // A copy made for another address is not this API's.
    if kept.get("apiUrl")?.as_str()? != settings.api_url {
        return None;
    }
    Some((kept.get("fetchedAt")?.as_u64()?, kept.get("document")?.clone()))
}

fn fetch(api: &Api) -> Result<Value> {
    let response = api.get_public("/api/v1/openapi.json")?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("{} answered {status} for /api/v1/openapi.json", api.base()));
    }
    let bytes = response.bytes().context("the API's description could not be read")?;
    if bytes.len() > MAX_SPEC_BYTES {
        return Err(anyhow!("the API's description is larger than expected"));
    }
    serde_json::from_slice(&bytes).with_context(|| {
        format!("{} did not answer /api/v1/openapi.json with JSON: is this the dashboard's address?", api.base())
    })
}

fn keep(settings: &Settings, document: &Value) {
    let kept = serde_json::json!({ "apiUrl": settings.api_url, "fetchedAt": now(), "document": document });
    // A copy that cannot be kept only means asking again next time.
    if std::fs::create_dir_all(&settings.dir).is_ok() {
        let _ = std::fs::write(cache_path(settings), kept.to_string());
    }
}

/// The API's operations: from the copy kept if it is recent, otherwise asked
/// for. With `refresh`, always asked for. A copy that has grown old is still
/// used where the API cannot be reached, and says so.
pub fn load(settings: &Settings, api: &Api, refresh: bool) -> Result<Spec> {
    let cached = read_cache(settings);
    if !refresh {
        if let Some((fetched_at, document)) = &cached {
            let age = now().saturating_sub(*fetched_at);
            if age < FRESH_SECONDS {
                if let Ok(operations) = parse(document) {
                    return Ok(Spec { operations, age_seconds: age, fetched_now: false, stale_because: None });
                }
            }
        }
    }
    match fetch(api).and_then(|document| parse(&document).map(|operations| (document, operations))) {
        Ok((document, operations)) => {
            keep(settings, &document);
            Ok(Spec { operations, age_seconds: 0, fetched_now: true, stale_because: None })
        }
        Err(cause) => {
            if let Some((fetched_at, document)) = cached {
                if let Ok(operations) = parse(&document) {
                    return Ok(Spec {
                        operations,
                        age_seconds: now().saturating_sub(fetched_at),
                        fetched_now: false,
                        stale_because: Some(format!("{cause:#}")),
                    });
                }
            }
            Err(cause)
        }
    }
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// What kind of value a JSON Schema describes, whether it may be null, and
/// the values it is limited to.
fn kind_of(schema: &Value) -> (Kind, bool, Vec<String>) {
    for key in ["anyOf", "oneOf"] {
        if let Some(options) = schema.get(key).and_then(Value::as_array) {
            let is_null = |option: &&Value| option.get("type").and_then(Value::as_str) == Some("null");
            let nullable = options.iter().any(|option| is_null(&option));
            let others: Vec<&Value> = options.iter().filter(|option| !is_null(option)).collect();
            return match others.as_slice() {
                [only] => {
                    let (kind, _, choices) = kind_of(only);
                    (kind, nullable, choices)
                }
                _ => (Kind::Any, nullable, Vec::new()),
            };
        }
    }
    let mut choices: Vec<String> = schema
        .get("enum")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(|value| value.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    if let Some(only) = schema.get("const").and_then(Value::as_str) {
        choices.push(only.to_owned());
    }
    let (name, nullable) = match schema.get("type") {
        Some(Value::String(name)) => (name.as_str(), false),
        Some(Value::Array(names)) => {
            let named: Vec<&str> = names.iter().filter_map(Value::as_str).filter(|name| *name != "null").collect();
            (if named.len() == 1 { named[0] } else { "" }, names.iter().any(|name| name.as_str() == Some("null")))
        }
        _ => ("", false),
    };
    let kind = match name {
        "boolean" => Kind::Bool,
        "integer" => Kind::Integer,
        "number" => Kind::Number,
        "string" => Kind::Text,
        "array" => match schema.get("items").map(kind_of) {
            Some((Kind::Text, _, _)) => Kind::TextList,
            _ => Kind::List,
        },
        "object" => Kind::Object,
        _ => Kind::Any,
    };
    (kind, nullable, choices)
}

/// A body's fields. Where the body is one of several shapes (an app of each
/// application is made with different fields), every shape's fields are
/// offered, and a field is required only if every shape requires it: which
/// shape was meant is the API's to check.
fn body_fields(schema: &Value) -> Vec<Field> {
    let shapes: Vec<&Value> = ["oneOf", "anyOf"]
        .iter()
        .find_map(|key| schema.get(key).and_then(Value::as_array))
        .map_or_else(|| vec![schema], |shapes| shapes.iter().collect());
    let mut fields: Vec<Field> = Vec::new();
    for shape in &shapes {
        let Some(properties) = shape.get("properties").and_then(Value::as_object) else { continue };
        for (name, property) in properties {
            let (kind, nullable, choices) = kind_of(property);
            if let Some(known) = fields.iter_mut().find(|field| &field.name == name) {
                for choice in choices {
                    if !known.choices.contains(&choice) {
                        known.choices.push(choice);
                    }
                }
                if known.description.is_empty() {
                    known.description = text(property, "description");
                }
                if known.kind != kind {
                    known.kind = Kind::Any;
                }
                continue;
            }
            fields.push(Field {
                name: name.clone(),
                kind,
                nullable,
                description: text(property, "description"),
                choices,
                required: false,
            });
        }
    }
    let required_by = |shape: &Value, name: &str| {
        shape
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|required| required.as_str() == Some(name)))
    };
    for field in &mut fields {
        field.required = shapes.iter().all(|shape| required_by(shape, &field.name));
    }
    fields
}

pub fn parse(document: &Value) -> Result<Vec<Operation>> {
    let paths = document
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("the API's description has no paths: is this the dashboard's address?"))?;
    let mut operations = Vec::new();
    for (path, methods) in paths {
        let Some(methods) = methods.as_object() else { continue };
        for (method, operation) in methods {
            let method = method.to_ascii_uppercase();
            if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
                continue;
            }
            // Values are taken in the order the path has them, whatever order the parameters are listed in.
            let path_params: Vec<String> = path
                .split('/')
                .filter_map(|part| part.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')))
                .filter(|name| *name != "environment" || !path.starts_with("/apps/{appId}/environments/{environment}"))
                .map(str::to_owned)
                .collect();
            let query = operation
                .get("parameters")
                .and_then(Value::as_array)
                .map(|parameters| {
                    parameters
                        .iter()
                        .filter(|parameter| parameter.get("in").and_then(Value::as_str) == Some("query"))
                        .map(|parameter| {
                            let (kind, nullable, choices) =
                                parameter.get("schema").map_or((Kind::Text, false, Vec::new()), kind_of);
                            Field {
                                name: text(parameter, "name"),
                                kind,
                                nullable,
                                description: text(parameter, "description"),
                                choices,
                                required: parameter.get("required").and_then(Value::as_bool).unwrap_or(false),
                            }
                        })
                        .filter(|field| !field.name.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let body = operation.pointer("/requestBody/content/application~1json/schema").map(body_fields);
            operations.push(Operation {
                method,
                path: path.clone(),
                tag: operation
                    .get("tags")
                    .and_then(Value::as_array)
                    .and_then(|tags| tags.first())
                    .and_then(Value::as_str)
                    .unwrap_or("API")
                    .to_owned(),
                summary: text(operation, "summary"),
                description: text(operation, "description"),
                permissions: operation
                    .get("x-permissions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect(),
                path_params,
                query,
                body,
            });
        }
    }
    if operations.is_empty() {
        return Err(anyhow!("the API's description lists no operations"));
    }
    Ok(operations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document() -> Value {
        json!({ "paths": {
            "/apps": { "post": {
                "tags": ["Apps"], "summary": "Create an app", "x-permissions": ["project.create"], "description": "Makes one.\n\nNeeds the permission `project.create`.", "parameters": [],
                "requestBody": { "content": { "application/json": { "schema": { "oneOf": [
                    { "type": "object", "properties": { "type": { "type": "string", "const": "wordpress" }, "name": { "type": "string" }, "valkey": { "type": "boolean" } }, "required": ["type", "name"] },
                    { "type": "object", "properties": { "type": { "type": "string", "const": "php" }, "name": { "type": "string" }, "repository": { "type": "string" } }, "required": ["type", "name", "repository"] }
                ] } } } }
            } },
            "/apps/{appId}/environments/{environment}/backups/{backupId}": { "get": { "tags": ["Backups"], "summary": "One backup", "description": "", "parameters": [
                { "name": "backupId", "in": "path" }, { "name": "appId", "in": "path" }, { "name": "page", "in": "query", "schema": { "type": "string" }, "description": "Which page." }
            ] } },
            "/things": { "put": { "tags": ["Things"], "summary": "Set", "description": "", "parameters": [], "requestBody": { "content": { "application/json": { "schema": {
                "type": "object", "properties": {
                    "limit": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
                    "names": { "type": "array", "items": { "type": "string" } },
                    "env": { "type": "object" },
                    "level": { "type": "string", "enum": ["low", "high"] }
                }, "required": ["level"] } } } } } }
        } })
    }

    #[test]
    fn reads_every_shape_of_a_body_and_requires_only_what_all_of_them_do() {
        let operations = parse(&document()).unwrap();
        let create = operations.iter().find(|operation| operation.path == "/apps").unwrap();
        assert_eq!(create.permission().as_deref(), Some("project.create"));
        let fields = create.body.as_ref().unwrap();
        let named = |name: &str| fields.iter().find(|field| field.name == name).unwrap();
        assert_eq!(named("type").choices, ["wordpress", "php"]);
        assert!(named("type").required && named("name").required);
        assert!(!named("repository").required, "one shape does not have it");
        assert_eq!(named("valkey").kind, Kind::Bool);
    }

    #[test]
    fn takes_path_values_in_the_paths_own_order() {
        let operations = parse(&document()).unwrap();
        let one = operations.iter().find(|operation| operation.method == "GET").unwrap();
        assert_eq!(one.path_params, ["appId", "backupId"]);
        assert_eq!(one.query.len(), 1);
        assert!(one.body.is_none());
        assert_eq!(one.permission(), None);
    }

    #[test]
    fn tells_the_kinds_of_field_apart() {
        let operations = parse(&document()).unwrap();
        let fields = operations.iter().find(|operation| operation.path == "/things").unwrap().body.clone().unwrap();
        let named = |name: &str| fields.iter().find(|field| field.name == name).unwrap().clone();
        assert!(named("limit").kind == Kind::Integer && named("limit").nullable);
        assert_eq!(named("names").kind, Kind::TextList);
        assert_eq!(named("env").kind, Kind::Object);
        assert_eq!(named("level").choices, ["low", "high"]);
    }

    #[test]
    fn refuses_what_is_not_the_apis_description() {
        assert!(parse(&json!({ "hello": "world" })).is_err());
        assert!(parse(&json!({ "paths": {} })).is_err());
    }
}
