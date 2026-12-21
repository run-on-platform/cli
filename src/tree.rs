//! How an API route becomes a command.
//!
//! The rule is one a person can work out from a route's address, so a new
//! route's command can be guessed before it is looked up:
//!
//! 1. The words of the command are the fixed parts of the path, in order:
//!    `/apps/{appId}/dns/zones` is `apps dns zones`.
//! 2. Where those words have one route and nothing beneath them, they are
//!    the command: `POST /apps/{appId}/environments/{environment}/machine/restart` is `apps machine restart`.
//! 3. Otherwise a last word says what is done: `get` (GET), `create` (POST),
//!    `set` (PUT), `update` (PATCH), `delete` (DELETE).
//! 4. The values in the path follow, in the path's order. Two routes that
//!    come to the same command are told apart by how many values are given:
//!    `apps list` lists the apps and `apps get <appId>` is one of them.
//!
//! Every route always has a command: where two would still be the same, the
//! later is named for the values it takes rather than left out.

use std::collections::BTreeMap;

use crate::spec::Operation;

/// One command: the routes it stands for, each taking a different number of values.
#[derive(Debug, Clone, PartialEq)]
pub struct Leaf {
    pub name: String,
    pub aliases: Vec<String>,
    /// Indexes into the operations, fewest path values first.
    pub operations: Vec<usize>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    pub groups: Vec<Group>,
    pub leaves: Vec<Leaf>,
}

#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    operations: Vec<usize>,
}

fn words(path: &str) -> Vec<&str> {
    let mut parts: Vec<_> = path.split('/').filter(|part| !part.is_empty() && !part.starts_with('{')).collect();
    // Keep the environments collection, but avoid an extra word on every tool.
    if path.starts_with("/apps/{appId}/environments/") && parts.len() > 2 {
        parts.remove(1);
    }
    parts
}

fn verb(method: &str) -> &'static str {
    match method {
        "GET" => "get",
        "POST" => "create",
        "PUT" => "set",
        "PATCH" => "update",
        _ => "delete",
    }
}

fn arity(operations: &[Operation], index: usize) -> usize {
    operations[index].path_params.len()
}

fn group_of(name: &str, node: &Node, operations: &[Operation]) -> Group {
    let mut group = Group { name: name.to_owned(), ..Group::default() };
    let mut taken: Vec<String> = Vec::new();
    for (child_name, child) in &node.children {
        taken.push(child_name.clone());
        if child.children.is_empty()
            && child.operations.len() == 1
            && operations[child.operations[0]].path != "/apps/{appId}/environments/staging"
        {
            group.leaves.push(Leaf {
                name: child_name.clone(),
                aliases: Vec::new(),
                operations: child.operations.clone(),
            });
        } else {
            group.groups.push(group_of(child_name, child, operations));
        }
    }
    let mut verbs: Vec<Leaf> = Vec::new();
    for &index in &node.operations {
        let operation = &operations[index];
        let wanted = match (operation.method.as_str(), operation.path.as_str()) {
            ("PUT", "/apps/{appId}/environments/staging") => "create",
            ("GET", path)
                if path == "/apps"
                    || path.starts_with("/apps/")
                        && node.operations.iter().any(|&other| {
                            let item = &operations[other];
                            item.method == "GET"
                                && item.path.strip_prefix(path).is_some_and(|rest| rest.starts_with("/{"))
                        }) =>
            {
                "list"
            }
            _ => verb(&operation.method),
        };
        // A part of the path may itself be called `get` or `list`; it keeps its name.
        let base = if taken.iter().any(|name| name == wanted) { format!("{wanted}-this") } else { wanted.to_owned() };
        if let Some(leaf) = verbs.iter_mut().find(|leaf| leaf.name == base) {
            if leaf.operations.iter().all(|&other| arity(operations, other) != arity(operations, index)) {
                leaf.operations.push(index);
                continue;
            }
            // The same command and the same number of values: named for what it takes instead.
            let mut name = format!("{base}-by-{}", operation.path_params.join("-"));
            let mut attempt = 2;
            while verbs.iter().any(|leaf| leaf.name == name) || taken.contains(&name) {
                name = format!("{base}-{attempt}");
                attempt += 1;
            }
            verbs.push(Leaf { name, aliases: Vec::new(), operations: vec![index] });
            continue;
        }
        verbs.push(Leaf { name: base, aliases: Vec::new(), operations: vec![index] });
    }
    taken.extend(verbs.iter().map(|leaf| leaf.name.clone()));
    for leaf in &mut verbs {
        leaf.operations.sort_by_key(|&index| arity(operations, index));
        if leaf.name == "get" {
            leaf.aliases = ["list", "show"]
                .iter()
                .filter(|alias| !taken.iter().any(|name| name == *alias))
                .map(|alias| (*alias).to_owned())
                .collect();
        }
    }
    group.leaves.extend(verbs);
    group
}

/// The commands for these operations. A first word that is one of this
/// program's own commands (`reserved`) is given `-api` after it.
pub fn plan(operations: &[Operation], reserved: &[&str]) -> Group {
    let mut root = Node::default();
    for (index, operation) in operations.iter().enumerate() {
        let parts = words(&operation.path);
        if parts.is_empty() {
            continue;
        }
        let mut node = &mut root;
        for (depth, part) in parts.iter().enumerate() {
            let name = if depth == 0 && reserved.contains(part) { format!("{part}-api") } else { (*part).to_owned() };
            node = node.children.entry(name).or_default();
        }
        node.operations.push(index);
    }
    group_of("", &root, operations)
}

/// Every command line and the operations behind it, for listing and for tests.
pub fn lines(group: &Group, prefix: &[String], out: &mut Vec<(Vec<String>, Vec<usize>)>) {
    for leaf in &group.leaves {
        let mut path = prefix.to_vec();
        path.push(leaf.name.clone());
        out.push((path, leaf.operations.clone()));
    }
    for inner in &group.groups {
        let mut path = prefix.to_vec();
        path.push(inner.name.clone());
        lines(inner, &path, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation(method: &str, path: &str) -> Operation {
        Operation {
            method: method.to_owned(),
            path: path.to_owned(),
            tag: "T".to_owned(),
            summary: String::new(),
            description: String::new(),
            permissions: Vec::new(),
            path_params: path
                .split('/')
                .filter_map(|part| part.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')))
                .map(str::to_owned)
                .collect(),
            query: Vec::new(),
            body: None,
        }
    }

    fn commands(operations: &[Operation]) -> Vec<(String, Vec<String>)> {
        let mut out = Vec::new();
        lines(&plan(operations, &["auth", "doctor", "api"]), &[], &mut out);
        let mut named: Vec<(String, Vec<String>)> = out
            .into_iter()
            .map(|(path, indexes)| (path.join(" "), indexes.iter().map(|&index| operations[index].line()).collect()))
            .collect();
        named.sort();
        named
    }

    fn found<'a>(all: &'a [(String, Vec<String>)], command: &str) -> &'a [String] {
        all.iter()
            .find(|(name, _)| name == command)
            .map_or_else(|| panic!("no command `{command}` among {all:?}"), |(_, lines)| lines.as_slice())
    }

    #[test]
    fn a_route_alone_under_its_words_is_the_command() {
        let all = commands(&[
            operation("GET", "/token"),
            operation("POST", "/apps/{appId}/environments/{environment}/machine/restart"),
            operation("GET", "/apps/{appId}"),
            operation("DELETE", "/apps/{appId}"),
        ]);
        assert_eq!(found(&all, "token"), ["GET /token"]);
        assert_eq!(
            found(&all, "apps machine restart"),
            ["POST /apps/{appId}/environments/{environment}/machine/restart"]
        );
        assert_eq!(found(&all, "apps get"), ["GET /apps/{appId}"]);
        assert_eq!(found(&all, "apps delete"), ["DELETE /apps/{appId}"]);
    }

    #[test]
    fn app_collections_and_items_have_separate_commands() {
        let all = commands(&[
            operation("GET", "/apps/{appId}"),
            operation("GET", "/apps"),
            operation("POST", "/apps"),
            operation("PUT", "/apps/{appId}/environments/staging"),
        ]);
        assert_eq!(found(&all, "apps list"), ["GET /apps"]);
        assert_eq!(found(&all, "apps get"), ["GET /apps/{appId}"]);
        assert_eq!(found(&all, "apps create"), ["POST /apps"]);
        assert_eq!(found(&all, "apps staging create"), ["PUT /apps/{appId}/environments/staging"]);
    }

    #[test]
    fn routes_whose_values_sit_in_different_places_still_each_have_a_command() {
        let all = commands(&[
            operation("GET", "/sandboxes/ssh-keys"),
            operation("GET", "/sandboxes/{sandbox}/ssh-keys"),
            operation("DELETE", "/sandboxes/ssh-keys/{key}"),
            operation("DELETE", "/sandboxes/{sandbox}/ssh-keys/{key}"),
            operation("GET", "/a/{x}/b"),
            operation("GET", "/a/b/{y}"),
        ]);
        assert_eq!(
            found(&all, "sandboxes ssh-keys get"),
            ["GET /sandboxes/ssh-keys", "GET /sandboxes/{sandbox}/ssh-keys"]
        );
        assert_eq!(
            found(&all, "sandboxes ssh-keys delete"),
            ["DELETE /sandboxes/ssh-keys/{key}", "DELETE /sandboxes/{sandbox}/ssh-keys/{key}"]
        );
        // Same words, same method, same number of values: the second is named for what it takes.
        assert_eq!(found(&all, "a b get"), ["GET /a/{x}/b"]);
        assert_eq!(found(&all, "a b get-by-y"), ["GET /a/b/{y}"]);
    }

    #[test]
    fn a_part_of_the_path_keeps_its_name_over_a_verb_or_an_alias() {
        let operations = [
            operation("GET", "/sandboxes/{sandbox}/files"),
            operation("PUT", "/sandboxes/{sandbox}/files"),
            operation("GET", "/sandboxes/{sandbox}/files/list"),
            operation("GET", "/x"),
            operation("GET", "/x/get"),
        ];
        let all = commands(&operations);
        assert_eq!(found(&all, "sandboxes files list"), ["GET /sandboxes/{sandbox}/files/list"]);
        assert_eq!(found(&all, "sandboxes files get"), ["GET /sandboxes/{sandbox}/files"]);
        assert_eq!(found(&all, "x get"), ["GET /x/get"]);
        assert_eq!(found(&all, "x get-this"), ["GET /x"]);
        let planned = plan(&operations, &[]);
        let files = &planned.groups.iter().find(|group| group.name == "sandboxes").unwrap().groups[0];
        let get = files.leaves.iter().find(|leaf| leaf.name == "get").unwrap();
        assert_eq!(get.aliases, ["show"], "`list` is a route's own word here");
    }

    #[test]
    fn a_route_named_like_one_of_this_programs_commands_is_renamed_and_not_lost() {
        let all =
            commands(&[operation("GET", "/doctor"), operation("GET", "/auth/keys"), operation("POST", "/auth/keys")]);
        assert_eq!(found(&all, "doctor-api"), ["GET /doctor"]);
        assert_eq!(found(&all, "auth-api keys get"), ["GET /auth/keys"]);
    }

    #[test]
    fn every_route_has_exactly_one_command() {
        let operations: Vec<Operation> = [
            ("GET", "/a"),
            ("GET", "/a/{x}"),
            ("GET", "/a/{y}/b"),
            ("GET", "/a/b/{z}"),
            ("GET", "/a/{p}/b/{q}"),
            ("POST", "/a/{x}/b"),
            ("POST", "/a/b"),
            ("DELETE", "/a/b/{z}"),
            ("PATCH", "/a/b/{z}"),
            ("PUT", "/a/b/{z}"),
        ]
        .iter()
        .map(|(method, path)| operation(method, path))
        .collect();
        let mut out = Vec::new();
        lines(&plan(&operations, &[]), &[], &mut out);
        let mut seen: Vec<usize> = out.iter().flat_map(|(_, indexes)| indexes.clone()).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..operations.len()).collect::<Vec<_>>());
        for (path, indexes) in &out {
            let mut arities: Vec<usize> = indexes.iter().map(|&index| operations[index].path_params.len()).collect();
            arities.dedup();
            assert_eq!(arities.len(), indexes.len(), "`{}` cannot tell its routes apart", path.join(" "));
        }
    }
}
