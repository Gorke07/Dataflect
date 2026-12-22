//! The MongoDB console: what the query editor may run, read before any traffic.
//!
//! Two forms are read (`docs/design/2026-12-22-mongodb.md`):
//!
//! - A strict mini syntax shaped like the shell's: `db.<collection>.find(<filter>, <projection>)` with `.sort()`,
//!   `.limit()` and `.skip()`, `findOne`, `aggregate([...])`, `countDocuments`, `estimatedDocumentCount`, `distinct`,
//!   `getIndexes`, `stats`, and on the database `db.stats()` and `db.getCollectionNames()`, with
//!   `db.getSiblingDB("<name>")` and `db.getCollection("<name>")`. Arguments are Extended JSON, not JavaScript.
//! - A JSON command document whose first key is one of `find`, `aggregate`, `count`, `distinct`, `listCollections`,
//!   `listIndexes`, `collStats`, `dbStats` or `explain`, with an optional `"$db"`.
//!
//! Both become one [`Command`] whose fields were each checked, and the command sent to the server is rebuilt from them
//! ([`Command::build`]); the user's document is never forwarded. Every document in it is scanned at every depth: the
//! keys that run JavaScript, write, or read other sessions (`$where`, `$function`, `$accumulator`, `$out`, `$merge`,
//! `$currentOp`, …) and JavaScript values are refused wherever they hide, and an aggregation runs only the stages on
//! [`STAGES`], in nested pipelines too.

use ::mongodb::bson::{Bson, Document, doc};

use crate::mongo_bson;

/// Why a console text was not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Not one command in the console's syntax: a broken JSON text, JavaScript, a missing argument.
    Syntax,
    /// A command, method, stage, operator or field outside the read-only allowlist.
    NotAllowed,
}

/// The aggregation stages that only read the collection they run on (and, for `$lookup`, `$graphLookup` and
/// `$unionWith`, other collections of the same database). Every other stage is refused: `$out` and `$merge` write,
/// `$currentOp` and the session stages read other users' work, and unknown stages are not assumed safe.
pub(crate) const STAGES: [&str; 28] = [
    "$addFields",
    "$bucket",
    "$bucketAuto",
    "$collStats",
    "$count",
    "$densify",
    "$facet",
    "$fill",
    "$geoNear",
    "$graphLookup",
    "$group",
    "$indexStats",
    "$limit",
    "$lookup",
    "$match",
    "$project",
    "$redact",
    "$replaceRoot",
    "$replaceWith",
    "$sample",
    "$set",
    "$setWindowFields",
    "$skip",
    "$sort",
    "$sortByCount",
    "$unionWith",
    "$unset",
    "$unwind",
];

/// Keys refused at any depth of any document, even where the server would read them as a field name: they run
/// JavaScript on the server, write, or read other sessions and the server's own state.
const FORBIDDEN_KEYS: [&str; 16] = [
    "$where",
    "$function",
    "$accumulator",
    "$out",
    "$merge",
    "$currentOp",
    "$listSessions",
    "$listLocalSessions",
    "$planCacheStats",
    "$changeStream",
    "$changeStreamSplitLargeEvent",
    "$listSampledQueries",
    "$queryStats",
    "$querySettings",
    "$shardedDataDistribution",
    "$listClusterCatalog",
];

/// The command names a command document may start with.
pub(crate) const COMMANDS: [&str; 9] = ["find", "aggregate", "count", "distinct", "listCollections", "listIndexes", "collStats", "dbStats", "explain"];

/// One console command, every part checked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Console {
    /// `db.getSiblingDB("…")` or a command document's `"$db"`; otherwise the profile's database.
    pub(crate) database: Option<String>,
    pub(crate) command: Command,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Command {
    Find(Find),
    Aggregate {
        collection: String,
        pipeline: Vec<Document>,
        extra: Extra,
    },
    /// `count`, `countDocuments` (with a query) and `estimatedDocumentCount` (without one).
    Count {
        collection: String,
        query: Option<Document>,
        skip: Option<i64>,
        limit: Option<i64>,
        extra: Extra,
    },
    Distinct {
        collection: String,
        key: String,
        query: Document,
        extra: Extra,
    },
    ListCollections {
        filter: Option<Document>,
        name_only: bool,
    },
    ListIndexes {
        collection: String,
    },
    CollStats {
        collection: String,
        scale: Option<i64>,
    },
    DbStats {
        scale: Option<i64>,
    },
    /// A query plan of a find, aggregate, count or distinct, at `queryPlanner` verbosity: the plan, never a run.
    Explain(Box<Command>),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Find {
    pub(crate) collection: String,
    pub(crate) filter: Document,
    pub(crate) projection: Option<Document>,
    pub(crate) sort: Option<Document>,
    pub(crate) skip: Option<i64>,
    pub(crate) limit: Option<i64>,
    /// `findOne`: one document.
    pub(crate) single: bool,
    pub(crate) extra: Extra,
}

/// Options a command document may carry besides its own fields.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Extra {
    pub(crate) hint: Option<Bson>,
    pub(crate) collation: Option<Document>,
    pub(crate) comment: Option<String>,
    /// The user's own `maxTimeMS`, kept only when it is shorter than the driver's.
    pub(crate) max_time_ms: Option<i64>,
}

/// How a command's reply is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    /// A cursor of documents.
    Cursor,
    /// One reply document (stats, a count, distinct values, a plan).
    Single,
}

impl Command {
    pub(crate) fn reply(&self) -> Reply {
        match self {
            Self::Find(_) | Self::Aggregate { .. } | Self::ListCollections { .. } | Self::ListIndexes { .. } => Reply::Cursor,
            _ => Reply::Single,
        }
    }

    /// Whether the command has a plan to show: what the editor's Explain button runs.
    pub(crate) fn explainable(&self) -> bool {
        matches!(self, Self::Find(_) | Self::Aggregate { .. } | Self::Count { .. } | Self::Distinct { .. })
    }

    /// The command document the server receives, rebuilt from the checked fields: `readConcern: local` where the
    /// command takes one, the driver's time limit, and the batch size of a cursor command.
    pub(crate) fn build(&self, max_time_ms: i64, batch: i64) -> Document {
        let max_time = |extra: &Extra| extra.max_time_ms.map_or(max_time_ms, |own| own.min(max_time_ms));
        let mut command = self.build_inner(batch);
        match self {
            Self::Find(find) => {
                command.insert("maxTimeMS", max_time(&find.extra));
                command.insert("readConcern", doc! {"level": "local"});
            }
            Self::Aggregate { extra, .. } | Self::Count { extra, .. } | Self::Distinct { extra, .. } => {
                command.insert("maxTimeMS", max_time(extra));
                command.insert("readConcern", doc! {"level": "local"});
            }
            Self::Explain(_) => {
                command.insert("maxTimeMS", max_time_ms);
            }
            Self::ListCollections { .. } | Self::ListIndexes { .. } | Self::CollStats { .. } | Self::DbStats { .. } => {}
        }
        command
    }

    /// The command without the session settings: also the inner command of an explain, which takes none of them.
    fn build_inner(&self, batch: i64) -> Document {
        let extra_into = |command: &mut Document, extra: &Extra| {
            if let Some(hint) = &extra.hint {
                command.insert("hint", hint.clone());
            }
            if let Some(collation) = &extra.collation {
                command.insert("collation", collation.clone());
            }
            if let Some(comment) = &extra.comment {
                command.insert("comment", comment.clone());
            }
        };
        match self {
            Self::Find(find) => {
                let mut command = doc! {"find": &find.collection, "filter": find.filter.clone()};
                if let Some(projection) = &find.projection {
                    command.insert("projection", projection.clone());
                }
                if let Some(sort) = &find.sort {
                    command.insert("sort", sort.clone());
                }
                if let Some(skip) = find.skip {
                    command.insert("skip", skip);
                }
                let limit = if find.single { Some(1) } else { find.limit };
                if let Some(limit) = limit {
                    command.insert("limit", limit);
                }
                if find.single {
                    command.insert("singleBatch", true);
                }
                command.insert("batchSize", limit.filter(|limit| *limit > 0).map_or(batch, |limit| limit.min(batch)));
                extra_into(&mut command, &find.extra);
                command
            }
            Self::Aggregate { collection, pipeline, extra } => {
                let pipeline: Vec<Bson> = pipeline.iter().cloned().map(Bson::Document).collect();
                let mut command = doc! {"aggregate": collection, "pipeline": pipeline, "cursor": {"batchSize": batch}};
                extra_into(&mut command, extra);
                command
            }
            Self::Count { collection, query, skip, limit, extra } => {
                let mut command = doc! {"count": collection};
                if let Some(query) = query {
                    command.insert("query", query.clone());
                }
                if let Some(skip) = skip {
                    command.insert("skip", *skip);
                }
                if let Some(limit) = limit {
                    command.insert("limit", *limit);
                }
                extra_into(&mut command, extra);
                command
            }
            Self::Distinct { collection, key, query, extra } => {
                let mut command = doc! {"distinct": collection, "key": key, "query": query.clone()};
                extra_into(&mut command, extra);
                command
            }
            Self::ListCollections { filter, name_only } => {
                let mut command = doc! {"listCollections": 1};
                if let Some(filter) = filter {
                    command.insert("filter", filter.clone());
                }
                command.insert("nameOnly", *name_only);
                command.insert("authorizedCollections", true);
                command.insert("cursor", doc! {"batchSize": batch});
                command
            }
            Self::ListIndexes { collection } => doc! {"listIndexes": collection, "cursor": {"batchSize": batch}},
            Self::CollStats { collection, scale } => {
                let mut command = doc! {"collStats": collection};
                if let Some(scale) = scale {
                    command.insert("scale", *scale);
                }
                command
            }
            Self::DbStats { scale } => {
                let mut command = doc! {"dbStats": 1};
                if let Some(scale) = scale {
                    command.insert("scale", *scale);
                }
                command
            }
            Self::Explain(inner) => doc! {"explain": inner.build_inner(batch), "verbosity": "queryPlanner"},
        }
    }
}

/// A database name the server accepts (`db.getSiblingDB`, `"$db"`, an object's schema).
pub(crate) fn valid_database(name: &str) -> bool {
    !name.is_empty() && name.len() <= 63 && !name.contains(['/', '\\', '.', ' ', '"', '$', '*', '<', '>', ':', '|', '?', '\0'])
}

/// A collection name the server accepts: no NUL, no `$`, not empty, within the namespace limit.
pub(crate) fn valid_collection(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(['\0', '$']) && !name.starts_with('.') && !name.chars().any(char::is_control)
}

/// Refuse forbidden keys and JavaScript values anywhere in `value`.
pub(crate) fn scan(value: &Bson) -> Result<(), Refusal> {
    match value {
        Bson::Document(document) => scan_document(document),
        Bson::Array(items) => items.iter().try_for_each(scan),
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => Err(Refusal::NotAllowed),
        _ => Ok(()),
    }
}

pub(crate) fn scan_document(document: &Document) -> Result<(), Refusal> {
    for (key, value) in document {
        // `$_internal…` stages and operators are the server's own.
        if FORBIDDEN_KEYS.contains(&key.as_str()) || key.starts_with("$_") {
            return Err(Refusal::NotAllowed);
        }
        scan(value)?;
    }
    Ok(())
}

/// A pipeline of allowlisted stages, nested pipelines included.
pub(crate) fn pipeline(stages: &[Bson]) -> Result<Vec<Document>, Refusal> {
    stages
        .iter()
        .map(|stage| {
            let Bson::Document(stage) = stage else { return Err(Refusal::Syntax) };
            scan_document(stage)?;
            let mut keys = stage.keys();
            let (Some(name), None) = (keys.next(), keys.next()) else { return Err(Refusal::Syntax) };
            if !STAGES.contains(&name.as_str()) {
                return Err(if name.starts_with('$') { Refusal::NotAllowed } else { Refusal::Syntax });
            }
            let body = stage.get(name).ok_or(Refusal::Syntax)?;
            match (name.as_str(), body) {
                ("$lookup", Bson::Document(lookup)) => {
                    if let Some(inner) = lookup.get("pipeline") {
                        nested(inner)?;
                    }
                }
                ("$unionWith", Bson::Document(union)) => {
                    if let Some(inner) = union.get("pipeline") {
                        nested(inner)?;
                    }
                }
                ("$facet", Bson::Document(facets)) => {
                    for inner in facets.values() {
                        nested(inner)?;
                    }
                }
                _ => {}
            }
            Ok(stage.clone())
        })
        .collect()
}

fn nested(inner: &Bson) -> Result<(), Refusal> {
    let Bson::Array(stages) = inner else { return Err(Refusal::Syntax) };
    pipeline(stages).map(|_| ())
}

/// Read one console text.
pub(crate) fn parse(text: &str) -> Result<Console, Refusal> {
    let text = text.trim();
    if text.starts_with('{') {
        return command_document(text);
    }
    shell(text)
}

fn document(value: &Bson) -> Result<Document, Refusal> {
    match value {
        Bson::Document(document) => {
            scan_document(document)?;
            Ok(document.clone())
        }
        _ => Err(Refusal::Syntax),
    }
}

fn integer(value: &Bson) -> Result<i64, Refusal> {
    match value {
        Bson::Int32(number) => Ok(i64::from(*number)),
        Bson::Int64(number) => Ok(*number),
        // The shell writes `10` as a double; a whole one is accepted.
        Bson::Double(number) if number.fract() == 0.0 && number.abs() < 9.0e15 => Ok(*number as i64),
        _ => Err(Refusal::Syntax),
    }
}

fn non_negative(value: &Bson) -> Result<i64, Refusal> {
    integer(value).and_then(|number| if number >= 0 { Ok(number) } else { Err(Refusal::Syntax) })
}

fn collection(value: &Bson) -> Result<String, Refusal> {
    match value {
        Bson::String(name) if valid_collection(name) => Ok(name.clone()),
        _ => Err(Refusal::Syntax),
    }
}

fn hint(value: &Bson) -> Result<Bson, Refusal> {
    match value {
        Bson::String(name) if !name.is_empty() => Ok(value.clone()),
        Bson::Document(_) => document(value).map(Bson::Document),
        _ => Err(Refusal::Syntax),
    }
}

/// A command document, with each field the command allows and nothing else.
fn command_document(text: &str) -> Result<Console, Refusal> {
    let mut document = mongo_bson::parse_document(text).map_err(|_| Refusal::Syntax)?;
    scan_document(&document)?;
    let database = match document.remove("$db") {
        Some(Bson::String(name)) if valid_database(&name) => Some(name),
        Some(_) => return Err(Refusal::Syntax),
        None => None,
    };
    Ok(Console { database, command: command(&document, true)? })
}

fn command(document: &Document, outer: bool) -> Result<Command, Refusal> {
    let mut entries = document.iter();
    let Some((name, target)) = entries.next() else { return Err(Refusal::Syntax) };
    if !COMMANDS.contains(&name.as_str()) || name == "explain" && !outer {
        return Err(Refusal::NotAllowed);
    }
    let rest: Vec<(&String, &Bson)> = entries.collect();
    let mut extra = Extra::default();
    // Options every read command takes; a field not named here or by the command is refused.
    let common = |key: &str, value: &Bson, extra: &mut Extra| -> Result<bool, Refusal> {
        match key {
            "hint" => extra.hint = Some(hint(value)?),
            "collation" => extra.collation = Some(document_value(value)?),
            "comment" => match value {
                Bson::String(comment) => extra.comment = Some(comment.clone()),
                _ => return Err(Refusal::Syntax),
            },
            "maxTimeMS" => extra.max_time_ms = Some(non_negative(value)?).filter(|limit| *limit > 0),
            _ => return Ok(false),
        }
        Ok(true)
    };
    Ok(match name.as_str() {
        "find" => {
            let mut find = Find { collection: collection(target)?, ..Find::default() };
            for (key, value) in rest {
                match key.as_str() {
                    "filter" => find.filter = document_value(value)?,
                    "projection" => find.projection = Some(document_value(value)?),
                    "sort" => find.sort = Some(document_value(value)?),
                    "skip" => find.skip = Some(non_negative(value)?),
                    "limit" => find.limit = Some(non_negative(value)?),
                    // The driver sets its own batch size.
                    "batchSize" => {
                        non_negative(value)?;
                    }
                    "singleBatch" => match value {
                        Bson::Boolean(single) => find.single = *single && find.limit == Some(1),
                        _ => return Err(Refusal::Syntax),
                    },
                    key if common(key, value, &mut find.extra)? => {}
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            find.extra = std::mem::take(&mut find.extra);
            Command::Find(find)
        }
        "aggregate" => {
            // `aggregate: 1` runs on the database: `$currentOp`, `$listLocalSessions`, `$documents`.
            let collection = collection(target).map_err(|_| Refusal::NotAllowed)?;
            let mut stages = None;
            for (key, value) in rest {
                match key.as_str() {
                    "pipeline" => match value {
                        Bson::Array(items) => stages = Some(pipeline(items)?),
                        _ => return Err(Refusal::Syntax),
                    },
                    "cursor" => {
                        document_value(value)?;
                    }
                    key if common(key, value, &mut extra)? => {}
                    // `explain: true`, `allowDiskUse`, `let`, `readConcern`, `writeConcern`, `bypassDocumentValidation`…
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::Aggregate { collection, pipeline: stages.ok_or(Refusal::Syntax)?, extra }
        }
        "count" => {
            let collection = collection(target)?;
            let (mut query, mut skip, mut limit) = (None, None, None);
            for (key, value) in rest {
                match key.as_str() {
                    "query" => query = Some(document_value(value)?),
                    "skip" => skip = Some(non_negative(value)?),
                    "limit" => limit = Some(integer(value)?),
                    key if common(key, value, &mut extra)? => {}
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::Count { collection, query, skip, limit, extra }
        }
        "distinct" => {
            let collection = collection(target)?;
            let (mut key_name, mut query) = (None, Document::new());
            for (key, value) in rest {
                match key.as_str() {
                    "key" => match value {
                        Bson::String(field) if !field.is_empty() && !field.contains('\0') => key_name = Some(field.clone()),
                        _ => return Err(Refusal::Syntax),
                    },
                    "query" => query = document_value(value)?,
                    key if common(key, value, &mut extra)? => {}
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::Distinct { collection, key: key_name.ok_or(Refusal::Syntax)?, query, extra }
        }
        "listCollections" => {
            one(target)?;
            let (mut filter, mut name_only) = (None, false);
            for (key, value) in rest {
                match (key.as_str(), value) {
                    ("filter", _) => filter = Some(document_value(value)?),
                    ("nameOnly", Bson::Boolean(only)) => name_only = *only,
                    // Always sent as true: a login sees the collections it may read.
                    ("authorizedCollections", Bson::Boolean(_)) => {}
                    ("cursor", _) => {
                        document_value(value)?;
                    }
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::ListCollections { filter, name_only }
        }
        "listIndexes" => {
            let collection = collection(target)?;
            for (key, value) in rest {
                match key.as_str() {
                    "cursor" => {
                        document_value(value)?;
                    }
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::ListIndexes { collection }
        }
        "collStats" => {
            let collection = collection(target)?;
            let mut scale = None;
            for (key, value) in rest {
                match key.as_str() {
                    "scale" => scale = Some(non_negative(value)?).filter(|scale| *scale > 0),
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::CollStats { collection, scale }
        }
        "dbStats" => {
            one(target)?;
            let mut scale = None;
            for (key, value) in rest {
                match key.as_str() {
                    "scale" => scale = Some(non_negative(value)?).filter(|scale| *scale > 0),
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::DbStats { scale }
        }
        _ => {
            // `explain`: only a plan (`queryPlanner`), only of a read that has one.
            let inner = command(&document_value(target)?, false)?;
            if !inner.explainable() {
                return Err(Refusal::NotAllowed);
            }
            for (key, value) in rest {
                match (key.as_str(), value) {
                    ("verbosity", Bson::String(verbosity)) if verbosity == "queryPlanner" => {}
                    _ => return Err(Refusal::NotAllowed),
                }
            }
            Command::Explain(Box::new(inner))
        }
    })
}

fn document_value(value: &Bson) -> Result<Document, Refusal> {
    document(value)
}

/// `1` or `true`, as `listCollections: 1` and `dbStats: 1` take it.
fn one(value: &Bson) -> Result<(), Refusal> {
    match value {
        Bson::Boolean(true) => Ok(()),
        value if integer(value) == Ok(1) => Ok(()),
        _ => Err(Refusal::Syntax),
    }
}

/// The text up to the parenthesis that closes the one before `text` (already consumed), skipping JSON strings and
/// nested brackets; and the text after it.
fn arguments(text: &str) -> Result<(&str, &str), Refusal> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, char) in text.char_indices() {
        if in_string {
            match char {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match char {
            '"' => in_string = true,
            '(' | '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.checked_sub(1).ok_or(Refusal::Syntax)?,
            ')' if depth == 0 => return Ok((&text[..index], &text[index + 1..])),
            ')' => depth -= 1,
            _ => {}
        }
    }
    Err(Refusal::Syntax)
}

/// A method call at the start of `text`: its name, its arguments as Extended JSON and what follows.
fn call(text: &str) -> Result<(&str, Vec<Bson>, &str), Refusal> {
    let open = text.find('(').ok_or(Refusal::Syntax)?;
    let name = text[..open].trim();
    if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
        return Err(Refusal::Syntax);
    }
    let (inside, rest) = arguments(&text[open + 1..])?;
    let arguments = if inside.trim().is_empty() { Vec::new() } else { mongo_bson::parse_array(&format!("[{inside}]")).map_err(|_| Refusal::Syntax)? };
    for argument in &arguments {
        scan(argument)?;
    }
    Ok((name, arguments, rest.trim_start()))
}

/// A bare collection name in `db.<name>.method(...)`: letters, digits, `_`, `-` and inner dots.
fn bare_collection(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        && valid_collection(name)
}

fn string_argument(arguments: &[Bson]) -> Result<String, Refusal> {
    match arguments {
        [Bson::String(text)] => Ok(text.clone()),
        _ => Err(Refusal::Syntax),
    }
}

/// The mini syntax.
fn shell(text: &str) -> Result<Console, Refusal> {
    let text = text.strip_suffix(';').unwrap_or(text).trim_end();
    let mut rest = text.strip_prefix("db.").ok_or(Refusal::Syntax)?;
    let mut database = None;
    if rest.starts_with("getSiblingDB(") {
        let (_, arguments, after) = call(rest)?;
        let name = string_argument(&arguments)?;
        if !valid_database(&name) {
            return Err(Refusal::Syntax);
        }
        database = Some(name);
        rest = after.strip_prefix('.').ok_or(Refusal::Syntax)?;
    }
    // Methods of the database itself.
    for method in ["stats(", "getCollectionNames("] {
        if rest.starts_with(method) {
            let (name, arguments, after) = call(rest)?;
            if !after.is_empty() {
                return Err(Refusal::NotAllowed);
            }
            let command = match (name, arguments.as_slice()) {
                ("stats", []) => Command::DbStats { scale: None },
                ("stats", [scale]) => Command::DbStats { scale: Some(non_negative(scale)?).filter(|scale| *scale > 0) },
                ("getCollectionNames", []) => Command::ListCollections { filter: None, name_only: true },
                _ => return Err(Refusal::Syntax),
            };
            return Ok(Console { database, command });
        }
    }
    let collection_name = if rest.starts_with("getCollection(") {
        let (_, arguments, after) = call(rest)?;
        let name = string_argument(&arguments)?;
        if !valid_collection(&name) {
            return Err(Refusal::Syntax);
        }
        rest = after.strip_prefix('.').ok_or(Refusal::Syntax)?;
        name
    } else {
        // `db.<name>.<method>(`: the name is everything before the last dot ahead of the first parenthesis. A call on
        // `db` itself other than the ones above (`dropDatabase`, `createCollection`, `runCommand`, …) is refused.
        let open = rest.find('(').ok_or(Refusal::Syntax)?;
        let Some(dot) = rest[..open].rfind('.') else {
            return Err(if rest[..open].bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') { Refusal::NotAllowed } else { Refusal::Syntax });
        };
        let name = &rest[..dot];
        if !bare_collection(name) {
            return Err(Refusal::Syntax);
        }
        rest = &rest[dot + 1..];
        name.to_owned()
    };
    let (method, arguments, mut after) = call(rest)?;
    let documents = |arguments: &[Bson], most: usize| -> Result<Vec<Document>, Refusal> {
        if arguments.len() > most {
            return Err(Refusal::Syntax);
        }
        arguments.iter().map(document).collect()
    };
    let mut command = match method {
        "find" | "findOne" => {
            let mut parts = documents(&arguments, 2)?.into_iter();
            Command::Find(Find {
                collection: collection_name,
                filter: parts.next().unwrap_or_default(),
                projection: parts.next(),
                single: method == "findOne",
                ..Find::default()
            })
        }
        "aggregate" => match arguments.as_slice() {
            [Bson::Array(stages)] => Command::Aggregate { collection: collection_name, pipeline: pipeline(stages)?, extra: Extra::default() },
            // Options such as `allowDiskUse` or `let` are not read; an empty options document is.
            [Bson::Array(stages), Bson::Document(options)] if options.is_empty() => {
                Command::Aggregate { collection: collection_name, pipeline: pipeline(stages)?, extra: Extra::default() }
            }
            [Bson::Array(_), Bson::Document(_)] => return Err(Refusal::NotAllowed),
            _ => return Err(Refusal::Syntax),
        },
        "countDocuments" => {
            let query = documents(&arguments, 1)?.into_iter().next().unwrap_or_default();
            Command::Count { collection: collection_name, query: Some(query), skip: None, limit: None, extra: Extra::default() }
        }
        "estimatedDocumentCount" if arguments.is_empty() => {
            Command::Count { collection: collection_name, query: None, skip: None, limit: None, extra: Extra::default() }
        }
        "distinct" => match arguments.as_slice() {
            [Bson::String(key)] if !key.is_empty() => {
                Command::Distinct { collection: collection_name, key: key.clone(), query: Document::new(), extra: Extra::default() }
            }
            [Bson::String(key), filter] if !key.is_empty() => {
                Command::Distinct { collection: collection_name, key: key.clone(), query: document(filter)?, extra: Extra::default() }
            }
            _ => return Err(Refusal::Syntax),
        },
        "getIndexes" if arguments.is_empty() => Command::ListIndexes { collection: collection_name },
        "stats" if arguments.is_empty() => Command::CollStats { collection: collection_name, scale: None },
        "estimatedDocumentCount" | "getIndexes" | "stats" => return Err(Refusal::Syntax),
        // Writes (`insertOne`, `updateMany`, `drop`, …) and anything else.
        _ => return Err(Refusal::NotAllowed),
    };
    // `.sort()`, `.limit()` and `.skip()` after `find`, each once; `.explain()` last, after any read with a plan.
    let mut seen: Vec<&str> = Vec::new();
    while !after.is_empty() {
        let next = after.strip_prefix('.').ok_or(Refusal::Syntax)?;
        let (name, arguments, rest) = call(next)?;
        if seen.contains(&name) {
            return Err(Refusal::Syntax);
        }
        seen.push(name);
        match (&mut command, name, arguments.as_slice()) {
            (Command::Find(find), "sort", [sort]) if !find.single => find.sort = Some(document(sort)?),
            (Command::Find(find), "limit", [limit]) if !find.single => find.limit = Some(non_negative(limit)?),
            (Command::Find(find), "skip", [skip]) if !find.single => find.skip = Some(non_negative(skip)?),
            (inner, "explain", explain) if inner.explainable() && rest.is_empty() => {
                match explain {
                    [] => {}
                    [Bson::String(verbosity)] if verbosity == "queryPlanner" => {}
                    _ => return Err(Refusal::NotAllowed),
                }
                command = Command::Explain(Box::new(command.clone()));
            }
            (_, "sort" | "limit" | "skip" | "explain", _) => return Err(Refusal::Syntax),
            // `forEach`, `toArray`, `map` and other JavaScript have no place here.
            _ => return Err(Refusal::NotAllowed),
        }
        after = rest;
    }
    Ok(Console { database, command })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(text: &str) -> Command {
        parse(text).unwrap_or_else(|refusal| panic!("{text}: {refusal:?}")).command
    }

    fn refused(text: &str) -> Refusal {
        parse(text).err().unwrap_or_else(|| panic!("{text} was accepted"))
    }

    #[test]
    fn shell_reads_become_checked_commands() {
        let Command::Find(find) = command(r#"db.users.find({"age": {"$gt": 30}}, {"name": 1}).sort({"age": -1}).limit(10).skip(5);"#) else { panic!() };
        assert_eq!(find.collection, "users");
        assert_eq!(find.filter, doc! {"age": {"$gt": 30}});
        assert_eq!(find.projection, Some(doc! {"name": 1}));
        assert_eq!(find.sort, Some(doc! {"age": -1}));
        assert_eq!((find.limit, find.skip), (Some(10), Some(5)));
        assert!(matches!(command("db.users.find()"), Command::Find(Find { single: false, .. })));
        assert!(matches!(command(r#"db.users.findOne({"_id": {"$oid": "56e1fc72e0c917e9c4714161"}})"#), Command::Find(Find { single: true, .. })));
        // Dotted collection names, and names given as strings.
        assert!(matches!(command("db.app.logs.find({})"), Command::Find(Find { collection, .. }) if collection == "app.logs"));
        assert!(matches!(command(r#"db.getCollection("with space").countDocuments({})"#), Command::Count { collection, .. } if collection == "with space"));
        let console = parse(r#"db.getSiblingDB("other").events.aggregate([{"$match": {"a": 1}}, {"$group": {"_id": "$k", "n": {"$sum": 1}}}])"#).unwrap();
        assert_eq!(console.database.as_deref(), Some("other"));
        assert!(matches!(console.command, Command::Aggregate { pipeline, .. } if pipeline.len() == 2));
        assert!(matches!(command(r#"db.c.distinct("tags", {"a": 1})"#), Command::Distinct { key, .. } if key == "tags"));
        assert!(matches!(command("db.c.estimatedDocumentCount()"), Command::Count { query: None, .. }));
        assert!(matches!(command("db.c.getIndexes()"), Command::ListIndexes { .. }));
        assert!(matches!(command("db.c.stats()"), Command::CollStats { .. }));
        assert!(matches!(command("db.stats()"), Command::DbStats { .. }));
        assert!(matches!(command("db.getCollectionNames()"), Command::ListCollections { name_only: true, .. }));
        assert!(matches!(command(r#"db.c.find({"a": 1}).explain()"#), Command::Explain(inner) if matches!(*inner, Command::Find(_))));
        assert!(matches!(command(r#"db.c.aggregate([]).explain("queryPlanner")"#), Command::Explain(_)));
        // A string holding parentheses and brackets does not end the arguments.
        assert!(matches!(command(r#"db.c.find({"a": "x)]}"})"#), Command::Find(Find { filter, .. }) if filter == doc! {"a": "x)]}"}));
    }

    #[test]
    fn command_documents_are_rebuilt_from_their_fields() {
        let console = parse(r#"{"find": "users", "filter": {"a": 1}, "limit": 2, "batchSize": 999, "$db": "app"}"#).unwrap();
        assert_eq!(console.database.as_deref(), Some("app"));
        let built = console.command.build(5000, 101);
        assert_eq!(
            built,
            doc! {"find": "users", "filter": {"a": 1}, "limit": 2_i64, "batchSize": 2_i64, "maxTimeMS": 5000_i64, "readConcern": {"level": "local"}}
        );
        let built = command(r#"{"aggregate": "c", "pipeline": [{"$count": "n"}], "cursor": {}, "maxTimeMS": 100}"#).build(5000, 101);
        assert_eq!(
            built,
            doc! {"aggregate": "c", "pipeline": [{"$count": "n"}], "cursor": {"batchSize": 101_i64}, "maxTimeMS": 100_i64, "readConcern": {"level": "local"}}
        );
        let explain = command(r#"{"explain": {"count": "c", "query": {"a": 1}}, "verbosity": "queryPlanner"}"#).build(5000, 101);
        assert_eq!(explain, doc! {"explain": {"count": "c", "query": {"a": 1}}, "verbosity": "queryPlanner", "maxTimeMS": 5000_i64});
        for text in [
            r#"{"count": "c"}"#,
            r#"{"distinct": "c", "key": "k"}"#,
            r#"{"listCollections": 1, "nameOnly": true}"#,
            r#"{"listIndexes": "c"}"#,
            r#"{"collStats": "c", "scale": 1024}"#,
            r#"{"dbStats": 1}"#,
        ] {
            command(text);
        }
        assert_eq!(command(r#"{"listCollections": 1}"#).reply(), Reply::Cursor);
        assert_eq!(command(r#"{"dbStats": 1}"#).reply(), Reply::Single);
    }

    #[test]
    fn writes_scripts_and_unknown_commands_are_refused() {
        for text in [
            // Writes and administration, in both forms.
            r#"{"insert": "c", "documents": [{}]}"#,
            r#"{"update": "c", "updates": []}"#,
            r#"{"delete": "c", "deletes": []}"#,
            r#"{"findAndModify": "c", "remove": true}"#,
            r#"{"drop": "c"}"#,
            r#"{"create": "c"}"#,
            r#"{"mapReduce": "c"}"#,
            r#"{"eval": "1"}"#,
            r#"{"currentOp": 1}"#,
            r#"{"killOp": 1}"#,
            r#"{"shutdown": 1}"#,
            r#"{"hello": 1}"#,
            "db.c.insertOne({})",
            "db.c.deleteMany({})",
            "db.c.updateOne({}, {})",
            "db.c.drop()",
            "db.c.find().forEach({})",
            "db.dropDatabase()",
            r#"db.runCommand({"insert": "c"})"#,
            r#"db.adminCommand({"shutdown": 1})"#,
            "db.find({})",
            // Stages and operators that write or run JavaScript, at any depth.
            r#"db.c.aggregate([{"$out": "x"}])"#,
            r#"db.c.aggregate([{"$merge": {"into": "x"}}])"#,
            r#"db.c.aggregate([{"$currentOp": {}}])"#,
            r#"db.c.aggregate([{"$listSessions": {}}])"#,
            r#"db.c.aggregate([{"$changeStream": {}}])"#,
            r#"db.c.aggregate([{"$documents": [{}]}])"#,
            r#"db.c.aggregate([{"$search": {}}])"#,
            r#"db.c.aggregate([{"$_internalInhibitOptimization": {}}])"#,
            r#"db.c.find({"$where": "sleep(1)"})"#,
            r#"db.c.find({"a": {"$expr": {"$function": {"body": "x", "args": [], "lang": "js"}}}})"#,
            r#"db.c.aggregate([{"$group": {"_id": 1, "x": {"$accumulator": {}}}}])"#,
            r#"db.c.aggregate([{"$lookup": {"from": "o", "pipeline": [{"$out": "x"}], "as": "y"}}])"#,
            r#"db.c.aggregate([{"$unionWith": {"coll": "o", "pipeline": [{"$merge": {"into": "x"}}]}}])"#,
            r#"db.c.aggregate([{"$facet": {"a": [{"$match": {}}], "b": [{"$out": "x"}]}}])"#,
            r#"db.c.aggregate([{"$match": {"$expr": {"$eq": [{"$function": {"body": "1"}}, 1]}}}])"#,
            r#"db.c.find({"a": {"$code": "function(){}"}})"#,
            r#"db.c.find({}, {"x": {"$function": {}}})"#,
            r#"db.c.find({}).sort({"$where": 1})"#,
            r#"{"find": "c", "filter": {"deep": [{"deeper": {"$where": "1"}}]}}"#,
            r#"{"explain": {"aggregate": "c", "pipeline": [{"$out": "x"}], "cursor": {}}}"#,
            r#"{"explain": {"insert": "c", "documents": []}}"#,
            r#"{"explain": {"find": "c"}, "verbosity": "executionStats"}"#,
            r#"{"explain": {"explain": {"find": "c"}}}"#,
            r#"{"aggregate": 1, "pipeline": [{"$currentOp": {}}], "cursor": {}}"#,
            r#"{"aggregate": "c", "pipeline": [], "explain": true}"#,
            r#"{"aggregate": "c", "pipeline": [], "cursor": {}, "writeConcern": {"w": 1}}"#,
            r#"{"find": "c", "readConcern": {"level": "majority"}}"#,
            r#"{"find": "c", "$readPreference": {"mode": "secondary"}}"#,
            r#"{"listCollections": 1, "filter": {"$where": "1"}}"#,
            r#"db.c.aggregate([], {"allowDiskUse": true})"#,
        ] {
            assert_eq!(refused(text), Refusal::NotAllowed, "{text}");
        }
    }

    #[test]
    fn malformed_text_is_a_syntax_error() {
        for text in [
            "",
            "show collections",
            "use app",
            "db.c.find({a: 1})",
            r#"db.c.find({"_id": ObjectId("56e1fc72e0c917e9c4714161")})"#,
            "db.c.find(",
            "db.c.find({}))",
            "db.c.find({}) db.d.find({})",
            "db.c.find({}).limit(-1)",
            "db.c.find({}).limit(1).limit(2)",
            "db..find({})",
            "db.c$.find({})",
            r#"db.c.find("x")"#,
            r#"db.c.find({}, {}, {})"#,
            r#"db.getSiblingDB("a.b").c.find({})"#,
            r#"db.getSiblingDB(1).c.find({})"#,
            "db.c.aggregate({})",
            r#"db.c.aggregate([{"$match": {}, "$limit": 1}])"#,
            r#"db.c.aggregate([{"match": {}}])"#,
            r#"db.c.distinct()"#,
            r#"{"find": 1}"#,
            r#"{"find": "c", "filter": 1}"#,
            r#"{"find": "c", "$db": "a.b"}"#,
            r#"{"distinct": "c"}"#,
            r#"{"aggregate": "c"}"#,
            r#"{}"#,
            r#"{"find": "c"} trailing"#,
        ] {
            assert_eq!(refused(text), Refusal::Syntax, "{text}");
        }
    }

    #[test]
    fn names_follow_the_server_rules() {
        for name in ["app", "my-db_1", "Ünicode"] {
            assert!(valid_database(name), "{name}");
        }
        for name in ["", "a.b", "a b", "a/b", "a$b", &"x".repeat(64)] {
            assert!(!valid_database(name), "{name:?}");
        }
        for name in ["users", "app.logs", "with space", "system.views"] {
            assert!(valid_collection(name), "{name}");
        }
        for name in ["", "a$b", "a\0b", ".a", "tab\t"] {
            assert!(!valid_collection(name), "{name:?}");
        }
    }
}
