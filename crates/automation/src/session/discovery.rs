//! Schemas an LLM client can afford: `project.schema` (the `describe` verb)
//! gives the exact schema of one operation, query or command
//! on demand. Everything is derived from the generated catalog, so a command
//! added to the engine is listed and served without changing this module.
use super::{Request, SchemaDetail, SchemaParams};
use crate::{Error, Result};
use serde_json::{Map, Value, json};
use sparksmith_core::permission::EntryDecl;
use sparksmith_core::{Class, Operation, Query};
use std::collections::{BTreeSet, VecDeque};
use std::sync::OnceLock;

/// Definitions one `project.schema` entry carries; the rest are named in
/// `more_defs` and read with `def`.
const MAX_DEFS_BYTES: usize = 24 * 1024;
/// URI of a reply schema, resolved by passing it as `def` for the named entry.
const REPLY_URI: &str = "sparksmith:reply/";
/// Where an index row cuts a summary; the metadata tests keep every summary
/// within it ([`super::metadata::MAX_SUMMARY`]).
const MAX_SUMMARY: usize = super::metadata::MAX_SUMMARY;

/// One addressable schema: a command of the request catalog, or a variant of
/// `project.apply`'s operation or `project.query`'s query.
pub(super) struct Entry {
    reply: OnceLock<Value>,
    request: Option<super::RequestId>,
    /// `command`, `operation` or `query`: where in the catalog it is.
    pub(super) kind: &'static str,
    pub(super) name: String,
    /// Its title from the class listing beside its enum.
    pub(super) title: &'static str,
    /// The operation's editor group, for an operation.
    editor: Option<String>,
    /// The catalog schema whose `$defs` the variant refers to.
    pub(super) root: &'static Value,
    pub(super) schema: Value,
    /// What its `params` take ([`params_of`]): the one schema `describe`
    /// serves and `apply`, `query` and `act` check parameters against.
    pub(super) params: Value,
    /// How to send it, with `<params>` where the schema's value goes.
    pub(super) send: Option<Value>,
    /// Its permission class. A missing one reads as Never and fails the
    /// gate's tests.
    pub(super) class: Class,
    /// A command that can name a path, which makes it at least Ask.
    pub(super) takes_path: bool,
    /// Its declaration beside its enum.
    pub(super) decl: Option<&'static EntryDecl>,
}

impl Entry {
    /// Stand-alone successful result schema, shared by discovery and the lock.
    pub(super) fn reply_schema(&self) -> &Value {
        if let Some(key) = self.request {
            self.reply.get_or_init(|| {
                super::reply_schema::command(key, self.decl.map_or(&[], |decl| decl.reply_tags))
            })
        } else if let Some(decl) = self.decl {
            if self.kind == "operation" {
                super::reply_schema::operation(decl)
            } else {
                self.reply.get_or_init(|| super::reply_schema::query(decl))
            }
        } else {
            &Value::Bool(false)
        }
    }
}

/// The declaration of `name` in `entries`; none fails the metadata tests
/// and reads as Never.
fn declared(
    entries: impl IntoIterator<Item = &'static EntryDecl>,
    name: &str,
) -> Option<&'static EntryDecl> {
    sparksmith_core::permission::find(entries, name)
}

pub(super) fn entries() -> &'static [Entry] {
    static ENTRIES: OnceLock<Vec<Entry>> = OnceLock::new();
    ENTRIES.get_or_init(build_entries)
}

fn build_entries() -> Vec<Entry> {
    let mut entries = Vec::new();
    for info in Request::catalog_shared() {
        let mut schema = info.params.clone();
        strip_root(&mut schema);
        if let Some(object) = schema.as_object_mut() {
            object.remove("$defs");
        }
        entries.push(Entry {
            reply: OnceLock::new(),
            request: super::RequestId::named(info.id),
            kind: "command",
            name: info.id.to_owned(),
            title: info.title,
            editor: None,
            root: &info.params,
            params: schema.clone(),
            schema,
            send: None,
            class: info.class,
            takes_path: info.takes_path,
            decl: info.decl,
        });
        match info.id {
            "project.apply" => operation_entries(&info.params, &mut entries),
            "project.query" => query_entries(&info.params, &mut entries),
            _ => {}
        }
    }
    entries
}

fn operation_entries(root: &'static Value, entries: &mut Vec<Entry>) {
    let operation = resolve(&root["properties"]["operation"], root);
    let Some((_, editors)) = union_variants(operation) else {
        return;
    };
    for (editor, variant) in editors {
        let content = resolve(&variant["properties"]["operation"], root);
        match union_variants(content) {
            Some((_, commands)) => {
                for (command, schema) in commands {
                    let decl = declared(Operation::entries(), command);
                    entries.push(Entry {
            reply: OnceLock::new(),
            request: None,
                        kind: "operation",
                        send: Some(json!({
                            "expected_revision": "<revision>",
                            "operation": {"editor": editor, "operation": {"command": command, "params": "<params>"}},
                        })),
                        name: command.to_owned(),
                        title: decl.map_or("", |d| d.title),
                        editor: Some(editor.to_owned()),
                        root,
                        params: params_of(schema),
                        schema: schema.clone(),
                        class: decl.map_or(Class::Never, |d| d.class),
                        takes_path: false,
                        decl,
                    });
                }
            }
            // A variant that is not itself a command family, such as
            // `Update`: addressed by its editor's name in lower case only if
            // declared in `Operation::entries()` (undeclared internal variants
            // like the superseded `update` are omitted from the public surface).
            None => {
                let Some(decl) = declared(Operation::entries(), &editor.to_lowercase()) else {
                    continue;
                };
                entries.push(Entry {
                    reply: OnceLock::new(),
                    request: None,
                    kind: "operation",
                    send: Some(json!({
                        "expected_revision": "<revision>",
                        "operation": {"editor": editor, "operation": "<params>"},
                    })),
                    name: editor.to_lowercase(),
                    title: decl.title,
                    editor: Some(editor.to_owned()),
                    root,
                    params: content.clone(),
                    schema: content.clone(),
                    class: decl.class,
                    takes_path: false,
                    decl: Some(decl),
                });
            }
        }
    }
}

fn query_entries(root: &'static Value, entries: &mut Vec<Entry>) {
    let Some((_, queries)) = union_variants(root) else {
        return;
    };
    for (query, schema) in queries {
        let decl = declared(Query::ENTRIES, query);
        entries.push(Entry {
            reply: OnceLock::new(),
            request: None,
            kind: "query",
            name: query.to_owned(),
            title: decl.map_or("", |d| d.title),
            editor: None,
            root,
            params: params_of(schema),
            schema: schema.clone(),
            send: Some(json!({"query": query, "params": "<params>"})),
            class: decl.map_or(Class::Never, |d| d.class),
            takes_path: false,
            decl,
        });
    }
}

/// What a tagged variant's `params` take: its `params` schema without the
/// tag that names it, with the variant's own description; an operation
/// without parameters (`layout.sync`) takes `{}`.
fn params_of(variant: &Value) -> Value {
    let mut params = match variant["properties"].get("params") {
        Some(params) => params.clone(),
        None => json!({"type": "object", "additionalProperties": false}),
    };
    if let (Some(text), Some(object)) = (variant.get("description"), params.as_object_mut()) {
        object.insert("description".into(), text.clone());
    }
    params
}

/// The examples of its `params` an entry's description gives: each text in
/// backticks that reads as a JSON object. `describe` lists them, and a test
/// sends each through `apply`'s and `query`'s parser.
pub(crate) fn examples(name: &str) -> Vec<Value> {
    let Some(entry) = entries().iter().find(|e| e.name == name) else {
        return Vec::new();
    };
    let text = entry.params["description"].as_str().unwrap_or_default();
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.trim_start().starts_with('{'))
        .filter_map(|span| serde_json::from_str::<Value>(span).ok())
        .filter(Value::is_object)
        .collect()
}

/// How catalog entry `name` is sent, filled with `params`, from the same
/// table `project.schema`'s `send` comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// A request of its own: `{"command": name, "params": params}`.
    Command,
    /// One of `project.apply`'s operations, as the operation value.
    Operation(Value),
    /// One of `project.query`'s queries, as the query value.
    Query(Value),
}

/// [`Call`] for the entry named `name`, or `None` when no entry is.
pub fn call(name: &str, params: Value) -> Option<Call> {
    let entry = entries().iter().find(|e| e.name == name)?;
    // An operation without parameters (`layout.sync`) is a unit variant:
    // `{}` or nothing is sent without `params`.
    let none = entry.kind == "operation"
        && entry.schema["properties"].get("params").is_none()
        && params.as_object().is_some_and(Map::is_empty);
    let params = if none { Value::Null } else { params };
    let fill = |template: &Value| fill_params(template, &params);
    Some(match (entry.kind, &entry.send) {
        ("operation", Some(send)) => Call::Operation(fill(&send["operation"])),
        ("query", Some(send)) => Call::Query(fill(send)),
        _ => Call::Command,
    })
}

/// `template` with its `"<params>"` placeholder replaced by `params`.
fn fill_params(template: &Value, params: &Value) -> Value {
    match template {
        Value::String(text) if text == "<params>" => params.clone(),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(_, inner)| !(params.is_null() && inner.as_str() == Some("<params>")))
                .map(|(key, inner)| (key.clone(), fill_params(inner, params)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `project.schema`: the index without a name, the schema of `name`, or one
/// definition of that schema with `def`.
pub(super) fn schema_reply(params: SchemaParams) -> Result<Value> {
    let Some(name) = params.name else {
        if params.def.is_some() {
            return Err(invalid("def needs the name of the schema it belongs to"));
        }
        return Ok(index());
    };
    let found: Vec<&Entry> = entries().iter().filter(|e| e.name == name).collect();
    if found.is_empty() {
        return Err(not_found(format!(
            "no operation, query or command is named {name}; project.schema without a name lists them"
        )));
    }
    if let Some(def) = params.def {
        if let Some(reply_name) = def.strip_prefix(REPLY_URI) {
            let entry = found
                .first()
                .filter(|entry| entry.name == reply_name)
                .ok_or_else(|| not_found(format!("{name} has no definition {def}")))?;
            return Ok(json!({"name":name, "def":def, "schema":reply_page(entry)}));
        }
        let schema = found.iter().find_map(|entry| {
            let (root, key) = match def.strip_prefix("reply:") {
                Some(key) => (entry.reply_schema(), key),
                None => (entry.root, def.as_str()),
            };
            root["$defs"].get(key).map(|schema| (schema, root))
        });
        let Some((schema, root)) = schema else {
            return Err(not_found(format!("{name} has no definition {def}")));
        };
        let mut reply = json!({"name": name, "def": def, "schema": schema});
        add_defs(&mut reply, schema, root);
        if def.starts_with("reply:") {
            prefix_reply_defs(&mut reply);
        }
        return Ok(reply);
    }
    let matches: Vec<Value> = found
        .iter()
        .map(|entry| describe(entry, params.detail))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"name": name, "matches": matches}))
}

fn describe(entry: &Entry, detail: SchemaDetail) -> Result<Value> {
    let meta = || {
        super::metadata::find(&entry.name)
            .ok_or_else(|| not_found(format!("missing catalog metadata for {}", entry.name)))
    };
    if detail == SchemaDetail::Line {
        let meta = meta()?;
        if meta.kind.is_none() {
            return Err(not_found(format!(
                "no model-facing entry named {}",
                entry.name
            )));
        }
        let mut out = meta.line_card().map_err(|message| invalid(&message))?;
        out["kind"] = json!(entry.kind);
        out["input"] = json!({"name":entry.name,"detail":"input"});
        out["full"] = json!({"name":entry.name,"detail":"full"});
        return Ok(out);
    }
    let schema = inline_top_ref(&entry.params, entry.root);
    let mut out = json!({
        "kind": entry.kind,
        "name": entry.name,
        "class": entry.class,
        "schema": schema,
    });
    if detail == SchemaDetail::Full {
        out["reply"] = reply_page(entry);
    } else {
        let meta = meta()?;
        out["title"] = json!(meta.title);
        out["summary"] = json!(meta.summary);
        out["person"] = json!(meta.person);
        out["reach"] = json!(meta.reach.iter().collect::<Vec<_>>());
        // The raw project.schema contract promises a JSON Schema in
        // reply. Its URI can be fetched as def, including on JSON lines.
        out["reply"] = json!({"$ref": format!("{REPLY_URI}{}", entry.name)});
        out["full"] = json!({"name": entry.name, "detail": "full"});
    }
    let examples = examples(&entry.name);
    if !examples.is_empty() {
        out["examples"] = json!(examples);
    }
    if entry.takes_path {
        out["asks_with_path"] = json!(true);
    }
    if let Some(editor) = &entry.editor {
        out["editor"] = json!(editor);
    }
    if let Some(send) = &entry.send {
        out["send"] = send.clone();
    }
    let budget = if detail == SchemaDetail::Input {
        INPUT_PAGE_BYTES
    } else {
        MAX_DEFS_BYTES
    };
    add_defs_with_budget(&mut out, &schema, entry.root, budget);
    if detail == SchemaDetail::Input {
        fit_input_page(&mut out);
    }
    Ok(out)
}

fn reply_page(entry: &Entry) -> Value {
    let root = entry.reply_schema();
    let mut reply = root.as_object().map_or_else(
        || root.clone(),
        |fields| {
            Value::Object(
                fields
                    .iter()
                    .filter(|(key, _)| *key != "$defs")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            )
        },
    );
    let mut reply_defs = json!({});
    add_defs(&mut reply_defs, &reply, root);
    prefix_reply_defs(&mut reply_defs);
    if let (Some(obj), Some(defs)) = (reply.as_object_mut(), reply_defs.as_object()) {
        obj.extend(defs.clone());
    }
    reply
}

/// `schema` with a top-level `$ref` replaced by the definition it names, so
/// a caller reads the parameters' properties in `schema` itself rather than
/// a bare reference into `$defs`. The schema's own description wins over the
/// definition's; a chain of references is followed a few steps.
pub(super) fn inline_top_ref(schema: &Value, root: &Value) -> Value {
    let mut out = schema.clone();
    for _ in 0..4 {
        let Some(name) = out
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(def_name)
            .map(str::to_owned)
        else {
            break;
        };
        let Some(Value::Object(def)) = root["$defs"].get(&name) else {
            break;
        };
        let Some(object) = out.as_object_mut() else {
            break;
        };
        object.remove("$ref");
        for (key, value) in def {
            object.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    out
}

/// Add the definitions `schema` reaches, nearest first, up to the budget.
/// What did not fit is named in `more_defs`.
fn add_defs(out: &mut Value, schema: &Value, root: &Value) {
    add_defs_with_budget(out, schema, root, MAX_DEFS_BYTES);
}

// The initial input view targets one KiB (agent-harness, H1). A caller can
// read each deferred definition at the normal 24 KiB page size.
const INPUT_PAGE_BYTES: usize = 1024;

pub(crate) fn fit_input_page(out: &mut Value) {
    if out.get("$defs").is_none() || out.to_string().len() <= INPUT_PAGE_BYTES {
        return;
    }
    let mut direct = BTreeSet::new();
    super::schema_walk::visit_refs(&out["schema"], |name| {
        direct.insert(name.to_owned());
    });
    if let Some(object) = out.as_object_mut() {
        object.remove("$defs");
        object.insert("more_defs".into(), json!(direct));
    }
}

fn add_defs_with_budget(out: &mut Value, schema: &Value, root: &Value, budget: usize) {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    collect_refs(schema, &mut seen, &mut queue);
    let mut defs = Map::new();
    let mut more = Vec::new();
    let mut used = 0usize;
    while let Some(name) = queue.pop_front() {
        let Some(def) = root["$defs"].get(&name) else {
            continue;
        };
        let size = def.to_string().len();
        if used.saturating_add(size) > budget {
            more.push(name);
            continue;
        }
        used = used.saturating_add(size);
        collect_refs(def, &mut seen, &mut queue);
        defs.insert(name, def.clone());
    }
    if !defs.is_empty() {
        out["$defs"] = Value::Object(defs);
    }
    if !more.is_empty() {
        out["more_defs"] = json!(more);
    }
}

/// An omitted output definition is fetched by passing this exact key to
/// describe. Input and output types may legitimately share a schema name.
fn prefix_reply_defs(page: &mut Value) {
    if let Some(more) = page.get_mut("more_defs").and_then(Value::as_array_mut) {
        for item in more {
            if let Some(name) = item.as_str() {
                *item = Value::String(format!("reply:{name}"));
            }
        }
    }
}

/// Keep only dependencies of the selected output variant. QueryResult
/// and Outcome describe the whole engine; an entry locks its own report.
pub(super) fn reachable_defs(
    schema: &Value,
    definitions: &Map<String, Value>,
) -> Map<String, Value> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    collect_refs(schema, &mut seen, &mut queue);
    let mut result = Map::new();
    while let Some(name) = queue.pop_front() {
        if let Some(def) = definitions.get(&name) {
            collect_refs(def, &mut seen, &mut queue);
            result.insert(name, def.clone());
        }
    }
    result
}

fn collect_refs(schema: &Value, seen: &mut BTreeSet<String>, queue: &mut VecDeque<String>) {
    super::schema_walk::visit_refs(schema, |name| {
        if seen.insert(name.to_owned()) {
            queue.push_back(name.to_owned());
        }
    });
}

fn def_name(reference: &str) -> Option<&str> {
    reference.strip_prefix(super::schema_walk::DEFS)
}

/// Every operation, query and command with one line about it. To stay small
/// a row names its permission class only where `classes` does not cover it.
fn index() -> Value {
    let row = |entry: &Entry| {
        let mut row = json!({"name": entry.name, "summary": summary_of(entry)});
        let usual = match entry.kind {
            "operation" => Some(Class::Edit),
            "query" => Some(Class::Read),
            _ => None,
        };
        if usual != Some(entry.class) {
            row["class"] = json!(entry.class);
        }
        if entry.takes_path {
            row["asks_with_path"] = json!(true);
        }
        row
    };
    let mut operations = Map::new();
    let mut queries = Vec::new();
    let mut commands = Vec::new();
    for entry in entries() {
        match (entry.kind, &entry.editor) {
            ("operation", Some(editor)) => {
                if let Some(list) = operations
                    .entry(editor.clone())
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                {
                    list.push(row(entry));
                }
            }
            ("query", _) => queries.push(row(entry)),
            _ => commands.push(row(entry)),
        }
    }
    json!({
        "classes": {"operations": Class::Edit, "queries": Class::Read},
        "operations": operations,
        "queries": queries,
        "commands": commands,
    })
}

/// A command's summary, or the first sentence of an operation's or query's
/// doc comment.
pub(super) fn summary_of(entry: &Entry) -> String {
    let text = if entry.kind == "command" {
        Request::catalog_shared()
            .iter()
            .find(|c| c.id == entry.name)
            .map_or("", |c| c.summary)
    } else {
        entry.schema["description"].as_str().unwrap_or("")
    };
    first_sentence(text)
}

fn first_sentence(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = flat.find(". ").map_or(flat.len(), |i| i.saturating_add(1));
    let line = flat.get(..end).unwrap_or(&flat);
    if line.chars().count() <= MAX_SUMMARY {
        return line.to_owned();
    }
    let cut: String = line.chars().take(MAX_SUMMARY).collect();
    format!("{cut}…")
}

/// `(tag key, [(tag value, variant)])` when every `oneOf` variant is an object
/// that names itself by one shared `const` property.
fn union_variants(schema: &Value) -> Option<(&str, Vec<(&str, &Value)>)> {
    let variants = schema.get("oneOf")?.as_array()?;
    let first = variants.first()?;
    let tag = first["properties"]
        .as_object()?
        .iter()
        .find(|(_, property)| property.get("const").is_some())
        .map(|(key, _)| key.as_str())?;
    let mut out = Vec::with_capacity(variants.len());
    for variant in variants {
        out.push((variant["properties"][tag]["const"].as_str()?, variant));
    }
    Some((tag, out))
}

/// Follow a `$ref`, or the one reference of an optional (`anyOf` with null).
fn resolve<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    let reference = schema.get("$ref").or_else(|| {
        schema
            .get("anyOf")?
            .as_array()?
            .iter()
            .find_map(|option| option.get("$ref"))
    });
    reference
        .and_then(Value::as_str)
        .and_then(def_name)
        .and_then(|name| root["$defs"].get(name))
        .unwrap_or(schema)
}

fn strip_root(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
        object.remove("title");
    }
}

fn invalid(text: &str) -> Error {
    sparksmith_core::Error::Invalid(text.to_owned()).into()
}

fn not_found(text: String) -> Error {
    sparksmith_core::Error::NotFound(text).into()
}

/// The parameter schema of the entry `name` and the schema whose `$defs`
/// its references name, for a reader that walks a call's parameters.
pub fn params_schema(name: &str) -> Option<(&'static Value, &'static Value)> {
    let entry = named(name)?;
    Some((&entry.params, entry.root))
}

/// Stand-alone schema of a successful result for an addressable entry.
pub fn result_schema(name: &str) -> Option<&'static Value> {
    named(name).map(Entry::reply_schema)
}

pub(super) fn named(name: &str) -> Option<&'static Entry> {
    entries().iter().find(|entry| entry.name == name)
}
