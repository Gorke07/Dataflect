//! The fixed native protocol surface for MongoDB: reads only.
//!
//! The companion reads MongoDB through the official driver (`mongo.rs`). MongoDB has no read-only session it could ask
//! for: only the companion's fixed reads and its console allowlist (`mongo_console.rs`) keep it read-only, and every
//! command it sends is one it rebuilt from checked parts. It admits exactly the operations below (`native_mongodb` in
//! the companion's `request.rs`), over a read-only, direct, password connection with verified TLS. Every other request
//! for MongoDB, including every write, is refused here before the companion starts, so no path the companion would
//! refuse is ever half-offered.
//!
//! MongoDB is not relational (`docs/design/2026-12-22-mongodb.md`): an object's schema is a database, its name a
//! collection's, and its kind `collection`, `view` or `time series`. Its grids are pages of documents whose columns
//! are the page's top-level fields; the search box holds a JSON filter document; columns sort but do not filter. Its
//! queries are one console command, without parameters or an editor cursor; a plan is the command's `queryPlanner`.

use super::*;

/// The operations the companion answers for MongoDB.
pub(super) const OPERATIONS: [&str; 10] = [
    "verify-profile",
    "objects",
    "lookup-object",
    "search-objects",
    "open-object",
    "query",
    "explain",
    "relation-structure",
    "native-export-csv",
    "native-export-jsonl",
];

/// The namespaces the companion lists, as object kinds.
pub(in crate::workbench::database_glue) const KINDS: [&str; 3] = ["collection", "view", "time series"];

/// The last page the companion skips to (10,000 documents): a sorted grid, a view, a time series collection, or a
/// collection page without its `_id` cursor.
pub(in crate::workbench::database_glue) const SKIP_LAST_PAGE: usize = 200;

/// The longest filter document the companion reads from the search box.
pub(in crate::workbench::database_glue) const FILTER_BYTES: usize = 16 * 1024;

/// The longest search text the companion accepts.
const SEARCH_BYTES: usize = 1024;

/// The longest `_id` cursor the companion sends.
const CURSOR_BYTES: usize = 2048;

/// The sorts a grid sends, as the companion's `browse::SORT_LIMIT`.
const SORT_LIMIT: usize = 5;

/// The console's methods (`db.<collection>.<method>(…)`, `db.<method>(…)` and what follows `find`), as the
/// companion's `mongo_console.rs` reads them: the names the editor completes after a dot. The companion decides what
/// runs; these lists only offer names.
pub(in crate::workbench::database_glue) const METHODS: [&str; 15] = [
    "aggregate",
    "countDocuments",
    "distinct",
    "estimatedDocumentCount",
    "explain",
    "find",
    "findOne",
    "getCollection",
    "getCollectionNames",
    "getIndexes",
    "getSiblingDB",
    "limit",
    "skip",
    "sort",
    "stats",
];

/// The command documents the console reads (the companion's `mongo_console::COMMANDS`); a test pins them.
pub(in crate::workbench::database_glue) const COMMANDS: [&str; 9] =
    ["find", "aggregate", "count", "distinct", "listCollections", "listIndexes", "collStats", "dbStats", "explain"];

/// The aggregation stages the console runs (the companion's `mongo_console::STAGES`), then the common query,
/// expression and accumulator operators, for completing a word that starts with `$`.
pub(in crate::workbench::database_glue) const OPERATORS: [&str; 81] = [
    // Stages; a test pins these to the companion's allowlist.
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
    // Query operators.
    "$all",
    "$and",
    "$elemMatch",
    "$eq",
    "$exists",
    "$expr",
    "$gt",
    "$gte",
    "$in",
    "$lt",
    "$lte",
    "$mod",
    "$ne",
    "$nin",
    "$nor",
    "$not",
    "$options",
    "$or",
    "$regex",
    "$size",
    "$type",
    // Expressions and accumulators.
    "$addToSet",
    "$arrayElemAt",
    "$avg",
    "$concat",
    "$cond",
    "$dateToString",
    "$divide",
    "$filter",
    "$first",
    "$ifNull",
    "$last",
    "$map",
    "$max",
    "$mergeObjects",
    "$min",
    "$multiply",
    "$push",
    "$split",
    "$strLenCP",
    "$substrCP",
    "$subtract",
    "$sum",
    "$switch",
    "$toLower",
    "$toString",
    "$toUpper",
    // Extended JSON wrappers for typed values.
    "$binary",
    "$date",
    "$numberDecimal",
    "$numberLong",
    "$oid",
    "$timestamp",
];

/// The names the console completes.
pub(in crate::workbench::database_glue) fn completion_names() -> crate::database_sql_completion::MongoNames {
    crate::database_sql_completion::MongoNames { methods: &METHODS, commands: &COMMANDS, operators: &OPERATORS }
}

/// A database name the server accepts, as the companion's `mongo_console::valid_database` checks it.
pub(in crate::workbench::database_glue) fn valid_database(name: &str) -> bool {
    !name.is_empty() && name.len() <= 63 && !name.contains(['/', '\\', '.', ' ', '"', '$', '*', '<', '>', ':', '|', '?', '\0'])
}

/// A collection name the companion opens: not empty, no `$` or NUL, no control character, not a `system.` namespace.
pub(in crate::workbench::database_glue) fn valid_collection(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['\0', '$'])
        && !name.starts_with('.')
        && !name.starts_with("system.")
        && !name.chars().any(char::is_control)
}

/// A collection, view or time series collection as an object the companion reads.
pub(super) fn valid_namespace(relation: &RemoteRelation) -> bool {
    KINDS.contains(&relation.kind.as_str()) && valid_database(&relation.schema) && valid_collection(&relation.name)
}

/// A top-level field a grid may sort by: no path (`.`) and no operator (`$`).
fn sortable(field: &str) -> bool {
    !field.is_empty() && field.len() <= 512 && !field.contains(['.', '\0']) && !field.starts_with('$')
}

/// Why the search box's text cannot be a MongoDB filter, so the picker can say so. The companion reads it as Extended
/// JSON and refuses operators that do more than read; the app checks that it is one JSON object.
pub(in crate::workbench::database_glue) fn rejected_filter_document(value: &str) -> Option<String> {
    use crate::i18n::{t, tf};
    if value.is_empty() {
        None
    } else if value.contains('\0') {
        Some(t("Remove the NUL character: a filter document cannot contain one.").to_owned())
    } else if value.len() > FILTER_BYTES {
        Some(tf("Shorten the filter to {} bytes or fewer; it is {} bytes now.", &[&FILTER_BYTES, &value.len()]))
    } else if !serde_json::from_str::<serde_json::Value>(value).is_ok_and(|document| document.is_object()) {
        Some(t("Enter one JSON object with quoted keys, such as {\"name\": \"Ada\"}.").to_owned())
    } else {
        None
    }
}

impl BrowseRequest {
    /// The settings the companion accepts for a collection: sorts by top-level fields, a filter document in the
    /// search box, and a page reached by its `_id` cursor or by skipping at most [`SKIP_LAST_PAGE`] pages. Column
    /// filters have no meaning for documents and the interface does not offer them.
    fn valid_mongodb(&self) -> bool {
        let sorts = self.sorts.len() <= SORT_LIMIT
            && self
                .sorts
                .iter()
                .enumerate()
                .all(|(index, sort)| sortable(&sort.column) && !self.sorts[..index].iter().any(|other| other.column == sort.column));
        let search = self.search.as_deref().is_none_or(|filter| !filter.trim().is_empty() && rejected_filter_document(filter.trim()).is_none());
        let page = match self.after() {
            Some(cursor) => self.sorts.is_empty() && cursor.skip == 0 && !cursor.time.is_empty() && cursor.time.len() <= CURSOR_BYTES,
            None => self.page <= SKIP_LAST_PAGE,
        };
        self.filters.is_empty() && sorts && search && page
    }
}

impl Request<'_> {
    /// Admit a MongoDB request only when it is one of [`OPERATIONS`] in the shape the companion answers.
    pub(super) fn validate_mongodb_wire(&self) -> Result<(), ProbeError> {
        let source = &self.source;
        // A read-only, direct password connection to one server and its authentication database: no SSH route, no
        // client certificate, nothing to write with.
        if source.engine != "mongodb"
            || !source.read_only
            || source.ssh_bastion.is_some()
            || !source.ssh_jumps.is_empty()
            || !source.ssh_auth.is_empty()
            || source.ssh_master.is_some()
            || source.client_identity_required
            || source.client_certificate_pem.is_some()
            || source.client_private_key_pem.is_some()
            || source.mysql_session_time_zone.is_some()
            || source.port == 0
            || !super::super::valid_endpoint_host(source.host)
            || !valid_database(source.database)
            || source.user.is_empty()
            || source.ca_certificate_pem.is_some_and(|ca| ca.trim().is_empty() || ca.len() > MAX_CA_BYTES)
        {
            return Err(ProbeError::Rejected);
        }
        // No write, script, comparison, import, transfer, migration or edit input, no parameters and no editor cursor:
        // the app sends the one console command it read itself.
        if !OPERATIONS.contains(&self.operation)
            || self.parameters.is_some()
            || self.sql_cursor.is_some()
            || self.sql_span.is_some()
            || self.sql_script.is_some()
            || self.changes.is_some()
            || self.reviewed_change_digest.is_some()
            || self.native_review.is_some()
            || self.write_environment.is_some()
            || self.schema_name.is_some()
            || self.native_import.is_some()
            || self.native_data_transfer.is_some()
            || self.native_data_scan.is_some()
            || self.native_data_probe.is_some()
            || self.native_sql_write.is_some()
            || self.native_migration.is_some()
            || self.native_sqlserver_edit.is_some()
            || self.object_search.is_some() != (self.operation == "search-objects")
        {
            return Err(ProbeError::Rejected);
        }
        let export = matches!(self.operation, "native-export-csv" | "native-export-jsonl");
        if self.sql.is_some() && !(matches!(self.operation, "query" | "explain") || export) {
            return Err(ProbeError::Rejected);
        }
        let text = self.sql.is_some_and(|text| text.len() <= MAX_SQL_BYTES && !text.trim().is_empty() && !text.contains('\0'));
        let allowed = match self.operation {
            "verify-profile" | "objects" => self.object.is_none() && self.browse.is_none(),
            "search-objects" => {
                self.object.is_none()
                    && self.browse.is_none()
                    && self
                        .object_search
                        .as_ref()
                        .is_some_and(|search| !search.query.is_empty() && search.query.len() <= SEARCH_BYTES && !search.query.contains('\0'))
            }
            "lookup-object" => {
                self.object.is_some_and(|object| object.kind.is_empty() && valid_database(&object.schema) && valid_collection(&object.name))
                    && self.browse.is_none()
            }
            "open-object" => self.object.is_some_and(valid_namespace) && self.browse.is_none_or(BrowseRequest::valid_mongodb),
            "relation-structure" => self.object.is_some_and(valid_namespace) && self.browse.is_none(),
            "query" | "explain" => self.object.is_none() && self.browse.is_none() && text,
            _ if self.sql.is_some() => self.object.is_none() && self.browse.is_none() && text,
            // An export of a collection starts at its first document, with the grid's filter and sorts.
            _ => self.object.is_some_and(valid_namespace) && self.browse.is_none_or(|browse| browse.page == 0 && browse.valid_mongodb()),
        };
        if allowed { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// Replies of the real companion against MongoDB 8 (the `mongo:8` image), captured from the fixture of
/// `crates/driver/tests/live_mongodb.rs` and kept unedited, so the app's checks are tested against what it really
/// receives.
#[cfg(test)]
pub(in super::super::super) mod captured {
    pub(in super::super::super) const OBJECTS: &str = r#"{"objects":[{"schema":"app","name":"adults","kind":"view"},{"schema":"app","name":"big","kind":"collection"},{"schema":"app","name":"log","kind":"collection"},{"schema":"app","name":"metrics","kind":"time series"},{"schema":"app","name":"mixed","kind":"collection"},{"schema":"app","name":"people","kind":"collection"},{"schema":"app","name":"types","kind":"collection"},{"schema":"app","name":"validated","kind":"collection"},{"schema":"other","name":"things","kind":"collection"},{"schema":"public","name":"notes","kind":"collection"}]}"#;
    pub(in super::super::super) const SEARCH: &str = r#"{"objects":[{"schema":"app","name":"people","kind":"collection"}]}"#;
    pub(in super::super::super) const LOOKUP: &str = r#"{"objects":[{"schema":"app","name":"people","kind":"collection"}]}"#;
    pub(in super::super::super) const OPEN_PEOPLE: &str = r#"{"grid":{"columns":["_id","name","age","tags","address","email","active"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"\"Ada\""},{"kind":"text","text":"36"},{"kind":"text","text":"[\"math\", \"code\"]"},{"kind":"text","text":"{\"city\": \"London\"}"},{"kind":"null","text":""},{"kind":"null","text":""}],[{"kind":"text","text":"2"},{"kind":"text","text":"\"Grace\""},{"kind":"text","text":"85"},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""}],[{"kind":"text","text":"3"},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"text","text":"\"x@example.com\""},{"kind":"text","text":"true"}],[{"kind":"text","text":"4"},{"kind":"text","text":"\"=1+2\""},{"kind":"text","text":"null"},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""}]],"more_rows":false,"hidden_columns":0},"time_order":{"column":"_id"}}"#;
    pub(in super::super::super) const OPEN_TYPES: &str = r#"{"grid":{"columns":["_id","oid","long_max","long_min","long_unsafe","int_min","double","big_double","dec","dec_max","dec_tiny","dec_nan","moon","leap","ts","uuid","bin","bin_user","regex","min","max","nothing","nested","flag","text","code"],"rows":[[{"kind":"text","text":"\"all\""},{"kind":"text","text":"{\"$oid\": \"56e1fc72e0c917e9c4714161\"}"},{"kind":"text","text":"9223372036854775807"},{"kind":"text","text":"-9223372036854775808"},{"kind":"text","text":"9007199254740993"},{"kind":"text","text":"-2147483648"},{"kind":"text","text":"1.5"},{"kind":"text","text":"1.0E+300"},{"kind":"text","text":"{\"$numberDecimal\": \"1.10\"}"},{"kind":"text","text":"{\"$numberDecimal\": \"9.999999999999999999999999999999999E+6144\"}"},{"kind":"text","text":"{\"$numberDecimal\": \"-1E-6176\"}"},{"kind":"text","text":"{\"$numberDecimal\": \"NaN\"}"},{"kind":"text","text":"{\"$date\": {\"$numberLong\":\"-14182940000\"}}"},{"kind":"text","text":"{\"$date\": \"2024-02-29T12:00:00.123Z\"}"},{"kind":"text","text":"{\"$timestamp\": {\"t\":1700000000,\"i\":7}}"},{"kind":"text","text":"{\"$binary\": {\"base64\":\"c//SZESzTGmQ6OfR38A11A==\",\"subType\":\"04\"}}"},{"kind":"text","text":"{\"$binary\": {\"base64\":\"AQID\",\"subType\":\"00\"}}"},{"kind":"text","text":"{\"$binary\": {\"base64\":\"/w==\",\"subType\":\"80\"}}"},{"kind":"text","text":"{\"$regularExpression\": {\"pattern\":\"a+b\",\"options\":\"i\"}}"},{"kind":"text","text":"{\"$minKey\":1}"},{"kind":"text","text":"{\"$maxKey\":1}"},{"kind":"text","text":"null"},{"kind":"text","text":"{\"a\": [1, {\"b\": \"c\"}]}"},{"kind":"text","text":"false"},{"kind":"text","text":"\"merhaba dünya\""},{"kind":"text","text":"{\"$code\": \"function () { return 1; }\"}"}]],"more_rows":false,"hidden_columns":0},"time_order":{"column":"_id"}}"#;
    pub(in super::super::super) const OPEN_BIG_0: &str = r#"{"grid":{"columns":["_id","n","even"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"1"},{"kind":"text","text":"false"}],[{"kind":"text","text":"2"},{"kind":"text","text":"2"},{"kind":"text","text":"true"}],[{"kind":"text","text":"3"},{"kind":"text","text":"3"},{"kind":"text","text":"false"}],[{"kind":"text","text":"4"},{"kind":"text","text":"4"},{"kind":"text","text":"true"}],[{"kind":"text","text":"5"},{"kind":"text","text":"5"},{"kind":"text","text":"false"}],[{"kind":"text","text":"6"},{"kind":"text","text":"6"},{"kind":"text","text":"true"}],[{"kind":"text","text":"7"},{"kind":"text","text":"7"},{"kind":"text","text":"false"}],[{"kind":"text","text":"8"},{"kind":"text","text":"8"},{"kind":"text","text":"true"}],[{"kind":"text","text":"9"},{"kind":"text","text":"9"},{"kind":"text","text":"false"}],[{"kind":"text","text":"10"},{"kind":"text","text":"10"},{"kind":"text","text":"true"}],[{"kind":"text","text":"11"},{"kind":"text","text":"11"},{"kind":"text","text":"false"}],[{"kind":"text","text":"12"},{"kind":"text","text":"12"},{"kind":"text","text":"true"}],[{"kind":"text","text":"13"},{"kind":"text","text":"13"},{"kind":"text","text":"false"}],[{"kind":"text","text":"14"},{"kind":"text","text":"14"},{"kind":"text","text":"true"}],[{"kind":"text","text":"15"},{"kind":"text","text":"15"},{"kind":"text","text":"false"}],[{"kind":"text","text":"16"},{"kind":"text","text":"16"},{"kind":"text","text":"true"}],[{"kind":"text","text":"17"},{"kind":"text","text":"17"},{"kind":"text","text":"false"}],[{"kind":"text","text":"18"},{"kind":"text","text":"18"},{"kind":"text","text":"true"}],[{"kind":"text","text":"19"},{"kind":"text","text":"19"},{"kind":"text","text":"false"}],[{"kind":"text","text":"20"},{"kind":"text","text":"20"},{"kind":"text","text":"true"}],[{"kind":"text","text":"21"},{"kind":"text","text":"21"},{"kind":"text","text":"false"}],[{"kind":"text","text":"22"},{"kind":"text","text":"22"},{"kind":"text","text":"true"}],[{"kind":"text","text":"23"},{"kind":"text","text":"23"},{"kind":"text","text":"false"}],[{"kind":"text","text":"24"},{"kind":"text","text":"24"},{"kind":"text","text":"true"}],[{"kind":"text","text":"25"},{"kind":"text","text":"25"},{"kind":"text","text":"false"}],[{"kind":"text","text":"26"},{"kind":"text","text":"26"},{"kind":"text","text":"true"}],[{"kind":"text","text":"27"},{"kind":"text","text":"27"},{"kind":"text","text":"false"}],[{"kind":"text","text":"28"},{"kind":"text","text":"28"},{"kind":"text","text":"true"}],[{"kind":"text","text":"29"},{"kind":"text","text":"29"},{"kind":"text","text":"false"}],[{"kind":"text","text":"30"},{"kind":"text","text":"30"},{"kind":"text","text":"true"}],[{"kind":"text","text":"31"},{"kind":"text","text":"31"},{"kind":"text","text":"false"}],[{"kind":"text","text":"32"},{"kind":"text","text":"32"},{"kind":"text","text":"true"}],[{"kind":"text","text":"33"},{"kind":"text","text":"33"},{"kind":"text","text":"false"}],[{"kind":"text","text":"34"},{"kind":"text","text":"34"},{"kind":"text","text":"true"}],[{"kind":"text","text":"35"},{"kind":"text","text":"35"},{"kind":"text","text":"false"}],[{"kind":"text","text":"36"},{"kind":"text","text":"36"},{"kind":"text","text":"true"}],[{"kind":"text","text":"37"},{"kind":"text","text":"37"},{"kind":"text","text":"false"}],[{"kind":"text","text":"38"},{"kind":"text","text":"38"},{"kind":"text","text":"true"}],[{"kind":"text","text":"39"},{"kind":"text","text":"39"},{"kind":"text","text":"false"}],[{"kind":"text","text":"40"},{"kind":"text","text":"40"},{"kind":"text","text":"true"}],[{"kind":"text","text":"41"},{"kind":"text","text":"41"},{"kind":"text","text":"false"}],[{"kind":"text","text":"42"},{"kind":"text","text":"42"},{"kind":"text","text":"true"}],[{"kind":"text","text":"43"},{"kind":"text","text":"43"},{"kind":"text","text":"false"}],[{"kind":"text","text":"44"},{"kind":"text","text":"44"},{"kind":"text","text":"true"}],[{"kind":"text","text":"45"},{"kind":"text","text":"45"},{"kind":"text","text":"false"}],[{"kind":"text","text":"46"},{"kind":"text","text":"46"},{"kind":"text","text":"true"}],[{"kind":"text","text":"47"},{"kind":"text","text":"47"},{"kind":"text","text":"false"}],[{"kind":"text","text":"48"},{"kind":"text","text":"48"},{"kind":"text","text":"true"}],[{"kind":"text","text":"49"},{"kind":"text","text":"49"},{"kind":"text","text":"false"}],[{"kind":"text","text":"50"},{"kind":"text","text":"50"},{"kind":"text","text":"true"}]],"more_rows":true,"hidden_columns":0},"time_order":{"column":"_id","next":{"time":"{\"$numberInt\":\"50\"}","skip":0}}}"#;
    pub(in super::super::super) const OPEN_BIG_1: &str = r#"{"grid":{"columns":["_id","n","even"],"rows":[[{"kind":"text","text":"51"},{"kind":"text","text":"51"},{"kind":"text","text":"false"}],[{"kind":"text","text":"52"},{"kind":"text","text":"52"},{"kind":"text","text":"true"}],[{"kind":"text","text":"53"},{"kind":"text","text":"53"},{"kind":"text","text":"false"}],[{"kind":"text","text":"54"},{"kind":"text","text":"54"},{"kind":"text","text":"true"}],[{"kind":"text","text":"55"},{"kind":"text","text":"55"},{"kind":"text","text":"false"}],[{"kind":"text","text":"56"},{"kind":"text","text":"56"},{"kind":"text","text":"true"}],[{"kind":"text","text":"57"},{"kind":"text","text":"57"},{"kind":"text","text":"false"}],[{"kind":"text","text":"58"},{"kind":"text","text":"58"},{"kind":"text","text":"true"}],[{"kind":"text","text":"59"},{"kind":"text","text":"59"},{"kind":"text","text":"false"}],[{"kind":"text","text":"60"},{"kind":"text","text":"60"},{"kind":"text","text":"true"}],[{"kind":"text","text":"61"},{"kind":"text","text":"61"},{"kind":"text","text":"false"}],[{"kind":"text","text":"62"},{"kind":"text","text":"62"},{"kind":"text","text":"true"}],[{"kind":"text","text":"63"},{"kind":"text","text":"63"},{"kind":"text","text":"false"}],[{"kind":"text","text":"64"},{"kind":"text","text":"64"},{"kind":"text","text":"true"}],[{"kind":"text","text":"65"},{"kind":"text","text":"65"},{"kind":"text","text":"false"}],[{"kind":"text","text":"66"},{"kind":"text","text":"66"},{"kind":"text","text":"true"}],[{"kind":"text","text":"67"},{"kind":"text","text":"67"},{"kind":"text","text":"false"}],[{"kind":"text","text":"68"},{"kind":"text","text":"68"},{"kind":"text","text":"true"}],[{"kind":"text","text":"69"},{"kind":"text","text":"69"},{"kind":"text","text":"false"}],[{"kind":"text","text":"70"},{"kind":"text","text":"70"},{"kind":"text","text":"true"}],[{"kind":"text","text":"71"},{"kind":"text","text":"71"},{"kind":"text","text":"false"}],[{"kind":"text","text":"72"},{"kind":"text","text":"72"},{"kind":"text","text":"true"}],[{"kind":"text","text":"73"},{"kind":"text","text":"73"},{"kind":"text","text":"false"}],[{"kind":"text","text":"74"},{"kind":"text","text":"74"},{"kind":"text","text":"true"}],[{"kind":"text","text":"75"},{"kind":"text","text":"75"},{"kind":"text","text":"false"}],[{"kind":"text","text":"76"},{"kind":"text","text":"76"},{"kind":"text","text":"true"}],[{"kind":"text","text":"77"},{"kind":"text","text":"77"},{"kind":"text","text":"false"}],[{"kind":"text","text":"78"},{"kind":"text","text":"78"},{"kind":"text","text":"true"}],[{"kind":"text","text":"79"},{"kind":"text","text":"79"},{"kind":"text","text":"false"}],[{"kind":"text","text":"80"},{"kind":"text","text":"80"},{"kind":"text","text":"true"}],[{"kind":"text","text":"81"},{"kind":"text","text":"81"},{"kind":"text","text":"false"}],[{"kind":"text","text":"82"},{"kind":"text","text":"82"},{"kind":"text","text":"true"}],[{"kind":"text","text":"83"},{"kind":"text","text":"83"},{"kind":"text","text":"false"}],[{"kind":"text","text":"84"},{"kind":"text","text":"84"},{"kind":"text","text":"true"}],[{"kind":"text","text":"85"},{"kind":"text","text":"85"},{"kind":"text","text":"false"}],[{"kind":"text","text":"86"},{"kind":"text","text":"86"},{"kind":"text","text":"true"}],[{"kind":"text","text":"87"},{"kind":"text","text":"87"},{"kind":"text","text":"false"}],[{"kind":"text","text":"88"},{"kind":"text","text":"88"},{"kind":"text","text":"true"}],[{"kind":"text","text":"89"},{"kind":"text","text":"89"},{"kind":"text","text":"false"}],[{"kind":"text","text":"90"},{"kind":"text","text":"90"},{"kind":"text","text":"true"}],[{"kind":"text","text":"91"},{"kind":"text","text":"91"},{"kind":"text","text":"false"}],[{"kind":"text","text":"92"},{"kind":"text","text":"92"},{"kind":"text","text":"true"}],[{"kind":"text","text":"93"},{"kind":"text","text":"93"},{"kind":"text","text":"false"}],[{"kind":"text","text":"94"},{"kind":"text","text":"94"},{"kind":"text","text":"true"}],[{"kind":"text","text":"95"},{"kind":"text","text":"95"},{"kind":"text","text":"false"}],[{"kind":"text","text":"96"},{"kind":"text","text":"96"},{"kind":"text","text":"true"}],[{"kind":"text","text":"97"},{"kind":"text","text":"97"},{"kind":"text","text":"false"}],[{"kind":"text","text":"98"},{"kind":"text","text":"98"},{"kind":"text","text":"true"}],[{"kind":"text","text":"99"},{"kind":"text","text":"99"},{"kind":"text","text":"false"}],[{"kind":"text","text":"100"},{"kind":"text","text":"100"},{"kind":"text","text":"true"}]],"more_rows":true,"hidden_columns":0},"time_order":{"column":"_id","next":{"time":"{\"$numberInt\":\"100\"}","skip":0}}}"#;
    pub(in super::super::super) const STRUCTURE_PEOPLE: &str = r#"{"structure":{"relation":{"schema":"app","name":"people","kind":"collection"},"columns":[{"name":"_id","data_type":"int","nullable":false,"primary_key":1,"identity":false,"generated":false},{"name":"name","data_type":"string","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"age","data_type":"int, null","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"tags","data_type":"array","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"address","data_type":"object","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"email","data_type":"string","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"active","data_type":"bool","nullable":true,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[{"name":"_id_","kind":"Unique","method":"btree","position":1,"key_part":{"text":"_id","truncated":false},"details":""},{"name":"age_name","kind":"Index","method":"btree","position":1,"key_part":{"text":"age DESC","truncated":false},"details":""},{"name":"age_name","kind":"Index","method":"btree","position":2,"key_part":{"text":"name","truncated":false},"details":""},{"name":"email_1","kind":"Unique","method":"btree","position":1,"key_part":{"text":"email","truncated":false},"details":"sparse"}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"mongodb":{"type":"collection","estimated_count":4,"sampled":4,"fields":[{"name":"_id","count":4,"types":[{"type":"int","count":4}]},{"name":"name","count":3,"types":[{"type":"string","count":3}]},{"name":"age","count":3,"types":[{"type":"int","count":2},{"type":"null","count":1}]},{"name":"tags","count":1,"types":[{"type":"array","count":1}]},{"name":"address","count":1,"types":[{"type":"object","count":1}]},{"name":"email","count":1,"types":[{"type":"string","count":1}]},{"name":"active","count":1,"types":[{"type":"bool","count":1}]}]}}}"#;
    pub(in super::super::super) const STRUCTURE_VIEW: &str = r#"{"structure":{"relation":{"schema":"app","name":"adults","kind":"view"},"columns":[{"name":"_id","data_type":"int","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"name","data_type":"string","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"age","data_type":"int","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"mongodb":{"type":"view","sampled":2,"fields":[{"name":"_id","count":2,"types":[{"type":"int","count":2}]},{"name":"name","count":2,"types":[{"type":"string","count":2}]},{"name":"age","count":2,"types":[{"type":"int","count":2}]}],"view_on":"people","pipeline":{"text":"[\n  {\n    \"$match\": {\n      \"age\": {\n        \"$gte\": 18\n      }\n    }\n  },\n  {\n    \"$project\": {\n      \"name\": 1,\n      \"age\": 1\n    }\n  }\n]","truncated":false}}}}"#;
    pub(in super::super::super) const STRUCTURE_METRICS: &str = r#"{"structure":{"relation":{"schema":"app","name":"metrics","kind":"time series"},"columns":[{"name":"_id","data_type":"objectId","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"ts","data_type":"date","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"sensor","data_type":"string","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"value","data_type":"int","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[{"name":"sensor_1_ts_1","kind":"Index","method":"btree","position":1,"key_part":{"text":"sensor","truncated":false},"details":""},{"name":"sensor_1_ts_1","kind":"Index","method":"btree","position":2,"key_part":{"text":"ts","truncated":false},"details":""}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"mongodb":{"type":"timeseries","sampled":3,"fields":[{"name":"_id","count":3,"types":[{"type":"objectId","count":3}]},{"name":"ts","count":3,"types":[{"type":"date","count":3}]},{"name":"sensor","count":3,"types":[{"type":"string","count":3}]},{"name":"value","count":3,"types":[{"type":"int","count":3}]}],"timeseries":{"time_field":"ts","meta_field":"sensor","granularity":"minutes"}}}}"#;
    pub(in super::super::super) const STRUCTURE_LOG: &str = r#"{"structure":{"relation":{"schema":"app","name":"log","kind":"collection"},"columns":[{"name":"_id","data_type":"int","nullable":false,"primary_key":1,"identity":false,"generated":false},{"name":"line","data_type":"string","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[{"name":"_id_","kind":"Unique","method":"btree","position":1,"key_part":{"text":"_id","truncated":false},"details":""}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"mongodb":{"type":"collection","estimated_count":2,"sampled":2,"fields":[{"name":"_id","count":2,"types":[{"type":"int","count":2}]},{"name":"line","count":2,"types":[{"type":"string","count":2}]}],"capped":{"size":65536,"max":100}}}}"#;
    pub(in super::super::super) const STRUCTURE_VALIDATED: &str = r#"{"structure":{"relation":{"schema":"app","name":"validated","kind":"collection"},"columns":[],"constraints":[],"indexes":[{"name":"_id_","kind":"Unique","method":"btree","position":1,"key_part":{"text":"_id","truncated":false},"details":""}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"mongodb":{"type":"collection","estimated_count":0,"sampled":0,"fields":[],"validator":{"text":"{\n  \"$jsonSchema\": {\n    \"required\": [\n      \"name\"\n    ]\n  }\n}","truncated":false},"validation_level":"strict","validation_action":"error"}}}"#;
    pub(in super::super::super) const QUERY_FIND: &str = r#"{"grid":{"columns":["_id","name","age","tags","address"],"rows":[[{"kind":"text","text":"2"},{"kind":"text","text":"\"Grace\""},{"kind":"text","text":"85"},{"kind":"null","text":""},{"kind":"null","text":""}],[{"kind":"text","text":"1"},{"kind":"text","text":"\"Ada\""},{"kind":"text","text":"36"},{"kind":"text","text":"[\"math\", \"code\"]"},{"kind":"text","text":"{\"city\": \"London\"}"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":0}"#;
    pub(in super::super::super) const QUERY_COUNT: &str =
        r#"{"grid":{"columns":["count"],"rows":[[{"kind":"text","text":"4"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":0}"#;
    pub(in super::super::super) const EXPLAIN: &str = r#"{"grid":{"columns":["plan"],"rows":[[{"kind":"text","text":"{"}],[{"kind":"text","text":"  \"explainVersion\": \"1\","}],[{"kind":"text","text":"  \"queryPlanner\": {"}],[{"kind":"text","text":"    \"namespace\": \"app.people\","}],[{"kind":"text","text":"    \"parsedQuery\": {"}],[{"kind":"text","text":"      \"age\": {"}],[{"kind":"text","text":"        \"$eq\": 36"}],[{"kind":"text","text":"      }"}],[{"kind":"text","text":"    },"}],[{"kind":"text","text":"    \"indexFilterSet\": false,"}],[{"kind":"text","text":"    \"queryHash\": \"0637AF1A\","}],[{"kind":"text","text":"    \"planCacheShapeHash\": \"0637AF1A\","}],[{"kind":"text","text":"    \"planCacheKey\": \"D54E87D9\","}],[{"kind":"text","text":"    \"optimizationTimeMillis\": 0,"}],[{"kind":"text","text":"    \"maxIndexedOrSolutionsReached\": false,"}],[{"kind":"text","text":"    \"maxIndexedAndSolutionsReached\": false,"}],[{"kind":"text","text":"    \"maxScansToExplodeReached\": false,"}],[{"kind":"text","text":"    \"prunedSimilarIndexes\": false,"}],[{"kind":"text","text":"    \"winningPlan\": {"}],[{"kind":"text","text":"      \"isCached\": false,"}],[{"kind":"text","text":"      \"stage\": \"FETCH\","}],[{"kind":"text","text":"      \"nss\": \"app.people\","}],[{"kind":"text","text":"      \"inputStage\": {"}],[{"kind":"text","text":"        \"stage\": \"IXSCAN\","}],[{"kind":"text","text":"        \"nss\": \"app.people\","}],[{"kind":"text","text":"        \"keyPattern\": {"}],[{"kind":"text","text":"          \"age\": -1,"}],[{"kind":"text","text":"          \"name\": 1"}],[{"kind":"text","text":"        },"}],[{"kind":"text","text":"        \"indexName\": \"age_name\","}],[{"kind":"text","text":"        \"isMultiKey\": false,"}],[{"kind":"text","text":"        \"multiKeyPaths\": {"}],[{"kind":"text","text":"          \"age\": [],"}],[{"kind":"text","text":"          \"name\": []"}],[{"kind":"text","text":"        },"}],[{"kind":"text","text":"        \"isUnique\": false,"}],[{"kind":"text","text":"        \"isSparse\": false,"}],[{"kind":"text","text":"        \"isPartial\": false,"}],[{"kind":"text","text":"        \"indexVersion\": 2,"}],[{"kind":"text","text":"        \"direction\": \"forward\","}],[{"kind":"text","text":"        \"indexBounds\": {"}],[{"kind":"text","text":"          \"age\": ["}],[{"kind":"text","text":"            \"[36, 36]\""}],[{"kind":"text","text":"          ],"}],[{"kind":"text","text":"          \"name\": ["}],[{"kind":"text","text":"            \"[MinKey, MaxKey]\""}],[{"kind":"text","text":"          ]"}],[{"kind":"text","text":"        }"}],[{"kind":"text","text":"      }"}],[{"kind":"text","text":"    },"}],[{"kind":"text","text":"    \"rejectedPlans\": []"}],[{"kind":"text","text":"  },"}],[{"kind":"text","text":"  \"queryShapeHash\": \"302418DB5E63D5D748901B9DCA2833C77DF9897840A71A39EB67D0D3F72E54F3\","}],[{"kind":"text","text":"  \"command\": {"}],[{"kind":"text","text":"    \"find\": \"people\","}],[{"kind":"text","text":"    \"filter\": {"}],[{"kind":"text","text":"      \"age\": 36"}],[{"kind":"text","text":"    },"}],[{"kind":"text","text":"    \"batchSize\": 201,"}],[{"kind":"text","text":"    \"$db\": \"app\""}],[{"kind":"text","text":"  },"}],[{"kind":"text","text":"  \"serverInfo\": {"}],[{"kind":"text","text":"    \"host\": \"192464849f4f\","}],[{"kind":"text","text":"    \"port\": 27017,"}],[{"kind":"text","text":"    \"version\": \"8.3.18\","}],[{"kind":"text","text":"    \"gitVersion\": \"a54b13a295381f761425b429e801ea24a4a0df66\""}],[{"kind":"text","text":"  },"}],[{"kind":"text","text":"  \"serverParameters\": {"}],[{"kind":"text","text":"    \"internalQueryFacetBufferSizeBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalDocumentSourceGroupMaxMemoryBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalQueryMaxBlockingSortMemoryUsageBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalDocumentSourceSetWindowFieldsMaxMemoryBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalQueryFacetMaxOutputDocSizeBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalLookupStageIntermediateDocumentMaxSizeBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalQueryProhibitBlockingMergeOnMongoS\": 0,"}],[{"kind":"text","text":"    \"internalQueryMaxAddToSetBytes\": 104857600,"}],[{"kind":"text","text":"    \"internalQueryFrameworkControl\": \"trySbeRestricted\","}],[{"kind":"text","text":"    \"internalQueryPlannerIgnoreIndexWithCollationForRegex\": 1"}],[{"kind":"text","text":"  }"}],[{"kind":"text","text":"}"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":0}"#;
    pub(in super::super::super) const REFUSED: &str = r#"{"native_read_issue":{"code":"mongodb_command_refused"}}"#;
    pub(in super::super::super) const SYNTAX: &str = r#"{"native_read_issue":{"code":"syntax_error"}}"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::MongoDb, "reader@db.example admin").unwrap()
    }

    fn people() -> RemoteRelation {
        RemoteRelation { schema: "app".into(), name: "people".into(), kind: "collection".into() }
    }

    fn cursor(time: &str) -> Option<TimeCursor> {
        Some(TimeCursor { time: time.into(), skip: 0 })
    }

    /// The request the app builds for each operation, as its callers build it.
    fn built<'a>(operation: &'static str, endpoint: &'a Endpoint, relation: &'a RemoteRelation, browse: &'a BrowseRequest) -> Request<'a> {
        let object = match operation {
            "lookup-object" | "open-object" | "relation-structure" | "native-export-csv" => Some(relation),
            _ => None,
        };
        let mut request = Request::new(operation, endpoint, "fixture-only", Some("fixture CA"), object);
        match operation {
            "search-objects" => request.object_search = Some(ObjectSearch { query: "peo" }),
            "open-object" | "native-export-csv" => request.browse = Some(browse),
            "query" | "explain" | "native-export-jsonl" => request.sql = Some(r#"db.people.find({"age": {"$gte": 30}})"#),
            _ => {}
        }
        request
    }

    fn blocked(request: Request<'_>) {
        let mut written = Vec::new();
        assert_eq!(send_request(&mut written, &request), Err(ProbeError::Rejected), "{}", request.operation);
        assert!(written.is_empty());
        let result = run_with_driver_tracked(Path::new(""), request, &QueryCancellation::default(), PROBE_TIMEOUT, PROBE_RESPONSE_BYTES);
        assert_eq!(result, Err(DriverRunError::BeforeRequest(ProbeError::Rejected)));
    }

    #[test]
    fn mongodb_requests_admit_exactly_the_companion_reads() {
        let endpoint = endpoint();
        assert_eq!(endpoint.port, 27017);
        let lookup = RemoteRelation { kind: String::new(), ..people() };
        let relation = people();
        // The second page continues after the first page's last `_id`, as the reply for page 0 gave it.
        let browse = BrowseRequest { page: 1, cursors: vec![cursor("4")], ..BrowseRequest::default() };
        let first = BrowseRequest { search: Some(r#"{"age": {"$gte": 30}}"#.into()), ..BrowseRequest::default() };
        for operation in OPERATIONS {
            let relation = if operation == "lookup-object" { &lookup } else { &relation };
            let browse = if operation == "native-export-csv" { &first } else { &browse };
            let request = built(operation, &endpoint, relation, browse);
            let mut written = Vec::new();
            send_request(&mut written, &request).unwrap_or_else(|error| panic!("{operation}: {error:?}"));
            let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(wire["operation"], operation);
            assert_eq!(wire["source"]["engine"], "mongodb");
            assert_eq!(wire["source"]["read_only"], true);
            assert_eq!(wire["source"]["port"], 27017);
            assert_eq!(wire["source"]["database"], "admin");
            if operation == "open-object" {
                assert_eq!(wire["browse"]["after"]["time"], "4", "{wire}");
            }
        }
        // Every kind opens, describes and exports, with a sort, a filter or a skipped page.
        let sorted = BrowseRequest {
            sorts: vec![BrowseSort { column: "age".into(), descending: true }, BrowseSort { column: "name".into(), descending: false }],
            search: Some(r#"{"name": {"$regex": "^A"}}"#.into()),
            page: SKIP_LAST_PAGE,
            ..BrowseRequest::default()
        };
        for kind in KINDS {
            let relation = RemoteRelation { schema: "app".into(), name: "şema.ürün".into(), kind: kind.into() };
            for operation in ["open-object", "relation-structure", "native-export-csv", "native-export-jsonl"] {
                let mut request = Request::new(operation, &endpoint, "fixture-only", None, Some(&relation));
                request.browse = (operation == "open-object").then_some(&sorted);
                assert_eq!(request.validate_wire(), Ok(()), "{operation} {kind}");
            }
        }
        // A command document is a console command too, and the profile may name another authentication database.
        let other = Endpoint::parse_for(Engine::MongoDb, "reader@db.example:27018 app").unwrap();
        let mut command = built("query", &other, &relation, &browse);
        command.sql = Some(r#"{"count": "people", "query": {}}"#);
        assert_eq!(command.validate_wire(), Ok(()));
    }

    #[test]
    fn mongodb_refuses_every_other_request_before_the_companion_starts() {
        let endpoint = endpoint();
        let relation = people();
        let browse = BrowseRequest::default();
        // Completion catalogs, relationships, writes, recovery, scripts, imports, transfers, migrations, comparisons
        // and session views were not built for MongoDB.
        for operation in [
            "sql-catalog",
            "object-relationships",
            "plan",
            "apply",
            "check-row-edits",
            "native-sql-write-review",
            "native-sql-write-apply",
            "native-query-script",
            "diagnose-query",
            "native-postgres-backup",
            "native-mysql-backup",
            "native-schema-names",
            "native-schema-snapshot",
            "native-data-snapshot",
            "native-data-scan",
            "native-data-probe",
            "native-import-inspect",
            "native-import-preview",
            "native-import-apply",
            "native-data-transfer",
            "native-migration-review",
            "native-migration-apply",
            "session-activity",
            "native-postgres-session-activity",
            "connection-diagnostics",
        ] {
            blocked(Request::new(operation, &endpoint, "fixture-only", None, Some(&relation)));
            blocked(Request::new(operation, &endpoint, "fixture-only", None, None));
        }
        for mutate in [
            |request: &mut Request<'_>| request.source.read_only = false,
            |request: &mut Request<'_>| request.source.ssh_bastion = Some("fixture"),
            |request: &mut Request<'_>| request.source.client_identity_required = true,
            |request: &mut Request<'_>| request.source.client_certificate_pem = Some("fixture"),
            |request: &mut Request<'_>| request.source.mysql_session_time_zone = Some("+00:00"),
            |request: &mut Request<'_>| request.source.ca_certificate_pem = Some(" "),
            |request: &mut Request<'_>| request.source.database = "",
            |request: &mut Request<'_>| request.source.database = "a.b",
            |request: &mut Request<'_>| request.source.database = "has space",
            |request: &mut Request<'_>| request.source.user = "",
            |request: &mut Request<'_>| request.write_environment = Some(WriteEnvironment::Development),
            |request: &mut Request<'_>| request.schema_name = Some("app"),
            |request: &mut Request<'_>| request.sql_cursor = Some(0),
        ] as [fn(&mut Request<'_>); 13]
        {
            for operation in ["verify-profile", "query"] {
                let mut request = built(operation, &endpoint, &relation, &browse);
                mutate(&mut request);
                blocked(request);
            }
        }
        // A console command has no parameters, and is never empty.
        let values = BTreeMap::from([("key".into(), SqlParameter::Integer(1))]);
        let mut query = built("query", &endpoint, &relation, &browse);
        query.parameters = Some(wire_parameters(&values).unwrap());
        blocked(query);
        for line in [None, Some("   "), Some("db.people.find(\0)")] {
            for operation in ["query", "explain"] {
                let mut query = built(operation, &endpoint, &relation, &browse);
                query.sql = line;
                blocked(query);
            }
        }
        // Column filters, path or operator sorts, too many sorts, a search that is no JSON object, a page past the
        // skip cap, and a cursor with a sort or a skip are not grid settings the companion reads.
        let sort = |column: &str| BrowseSort { column: column.into(), descending: false };
        for rules in [
            BrowseRequest { filters: vec![BrowseFilter { column: "name".into(), value: "Ada".into() }], ..BrowseRequest::default() },
            BrowseRequest { sorts: vec![sort("address.city")], ..BrowseRequest::default() },
            BrowseRequest { sorts: vec![sort("$natural")], ..BrowseRequest::default() },
            BrowseRequest { sorts: vec![sort("a"), sort("a")], ..BrowseRequest::default() },
            BrowseRequest { sorts: ["a", "b", "c", "d", "e", "f"].map(sort).to_vec(), ..BrowseRequest::default() },
            BrowseRequest { search: Some("name = Ada".into()), ..BrowseRequest::default() },
            BrowseRequest { search: Some("[1]".into()), ..BrowseRequest::default() },
            BrowseRequest { search: Some("   ".into()), ..BrowseRequest::default() },
            BrowseRequest { search: Some(format!(r#"{{"a": "{}"}}"#, "x".repeat(FILTER_BYTES))), ..BrowseRequest::default() },
            BrowseRequest { page: SKIP_LAST_PAGE + 1, ..BrowseRequest::default() },
            BrowseRequest { page: 1, cursors: vec![cursor("4")], sorts: vec![sort("age")], ..BrowseRequest::default() },
            BrowseRequest { page: 1, cursors: vec![Some(TimeCursor { time: "4".into(), skip: 3 })], ..BrowseRequest::default() },
            BrowseRequest { page: 1, cursors: vec![cursor("")], ..BrowseRequest::default() },
            BrowseRequest { page: 1, cursors: vec![cursor(&"1".repeat(CURSOR_BYTES + 1))], ..BrowseRequest::default() },
        ] {
            blocked(built("open-object", &endpoint, &relation, &rules));
        }
        let paged = BrowseRequest { page: 2, ..BrowseRequest::default() };
        blocked(built("native-export-csv", &endpoint, &relation, &paged));
        let mut structure = built("relation-structure", &endpoint, &relation, &browse);
        structure.browse = Some(&browse);
        blocked(structure);
        let mut objects = built("objects", &endpoint, &relation, &browse);
        objects.sql = Some(r#"{"listDatabases": 1}"#);
        blocked(objects);
        let mut search = built("search-objects", &endpoint, &relation, &browse);
        search.object_search = Some(ObjectSearch { query: "" });
        blocked(search);
        // Only MongoDB's kinds, database names and collections it opens; and those are MongoDB's alone.
        for namespace in [
            RemoteRelation { kind: "table".into(), ..people() },
            RemoteRelation { schema: "a.b".into(), ..people() },
            RemoteRelation { schema: String::new(), ..people() },
            RemoteRelation { name: "system.users".into(), ..people() },
            RemoteRelation { name: "a$b".into(), ..people() },
            RemoteRelation { name: String::new(), ..people() },
            RemoteRelation { name: "line\nbreak".into(), ..people() },
        ] {
            blocked(Request::new("open-object", &endpoint, "fixture-only", None, Some(&namespace)));
        }
        assert!(valid_relation(Engine::MongoDb, &people()));
        assert!(
            [Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach, Engine::ClickHouse, Engine::DuckDb, Engine::Redis]
                .into_iter()
                .all(|engine| !valid_relation(engine, &people()))
        );
    }

    /// The engine is read-only everywhere the app asks: no full workspace, recovery, relationships, local file, SSH
    /// route or client certificate; its wire name, label and port are MongoDB's, and its query editor is a console.
    #[test]
    fn mongodb_engine_is_wired_read_only() {
        let engine = Engine::MongoDb;
        assert_eq!((engine.label(), engine.port()), ("MongoDB", 27017));
        assert_eq!(serde_json::to_value(engine).unwrap(), "mongodb");
        assert_eq!(serde_json::from_value::<Engine>("mongodb".into()).unwrap(), engine);
        assert!(engine.recovery_engine().is_none());
        assert!(!engine.supports_full_workspace() && !engine.has_relationships() && !engine.is_local_file());
        assert!(engine.is_document() && engine.has_console() && !engine.is_key_value());
        assert!(
            [Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach, Engine::ClickHouse, Engine::DuckDb, Engine::Redis]
                .into_iter()
                .all(|other| !other.is_document())
        );
        assert!(!super::super::supports_schema_snapshot(engine));
        let endpoint = Endpoint::parse_for(engine, "reader@db.example app").unwrap();
        assert_eq!((endpoint.port, endpoint.database.as_str(), endpoint.user.as_str()), (27017, "app", "reader"));
        assert!(Endpoint::parse_for(engine, "reader@db.example a/b").is_none());
        assert!(endpoint.clone().with_ssh_bastion(Some("edge")).is_none());
    }

    #[test]
    fn database_and_collection_names_follow_the_companion() {
        for name in ["admin", "app", "şema", "a-b_c", &"d".repeat(63)] {
            assert!(valid_database(name), "{name}");
        }
        for name in ["", "a.b", "a b", "a/b", "a\\b", "a$b", "a\"b", &"d".repeat(64)] {
            assert!(!valid_database(name), "{name:?}");
        }
        for name in ["people", "a.b", "şema ürün", "fs.chunks"] {
            assert!(valid_collection(name), "{name}");
        }
        for name in ["", "system.views", ".a", "a$b", "a\0b", "tab\there", &"c".repeat(256)] {
            assert!(!valid_collection(name), "{name:?}");
        }
        let _english = crate::i18n::LangGuard::set("en");
        assert_eq!(rejected_filter_document(r#"{"age": {"$gte": 30}}"#), None);
        assert_eq!(rejected_filter_document(""), None);
        for refused in ["name = 1", "[1]", "\"x\"", "{\"a\": 1", "{\"a\": \"\0\"}"] {
            assert!(rejected_filter_document(refused).is_some(), "{refused:?}");
        }
    }

    #[test]
    fn real_mongodb_replies_pass_the_app_checks() {
        use super::captured::*;
        let objects = parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::MongoDb).unwrap();
        assert_eq!(objects.relations.len(), 10);
        let _english = crate::i18n::LangGuard::set("en");
        let metrics = objects.relations.iter().find(|object| object.name == "metrics").unwrap();
        assert_eq!(objects.kind_label(metrics), "Time series collection");
        let people = objects.relations.iter().find(|object| object.name == "people").unwrap();
        assert_eq!(objects.kind_label(people), "Collection");
        // Namespaces are MongoDB's alone; another engine's catalog check refuses them.
        assert!(parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Postgres).is_err());
        let partial = r#"{"objects":[{"schema":"app","name":"people","kind":"collection"}],"more_objects":true}"#;
        assert!(parse_response::<CatalogReply>(partial.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::MongoDb).unwrap().more);
        for reply in [SEARCH, LOOKUP] {
            let found = parse_response::<CatalogReply>(reply.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().with_limit(Engine::MongoDb, 100).unwrap();
            assert_eq!(found.relations, [RemoteRelation { schema: "app".into(), name: "people".into(), kind: "collection".into() }]);
        }
        // A page of heterogeneous documents: the union of their fields, `_id` first, a missing field as NULL.
        let reply = parse_response::<GridReply>(OPEN_PEOPLE.as_bytes(), GRID_RESPONSE_BYTES).unwrap();
        let page = reply.grid.into_preview(PAGE_ROWS, false).unwrap();
        let order = checked_time_order(Engine::MongoDb, &BrowseRequest::default(), &page, reply.time_order).unwrap().unwrap();
        // The last page names its order but no next cursor.
        assert_eq!((order.column.as_str(), order.next.is_none()), ("_id", true));
        assert_eq!(page.columns, ["_id", "name", "age", "tags", "address", "email", "active"]);
        assert_eq!(page.rows[2][1], Cell::Null);
        assert_eq!(page.rows[3][2], Cell::Text { value: "null".into(), complete: true }, "a stored null is not a missing field");
        // Values the grid shows exactly: Int64 extremes, Decimal128, dates before 1970, binary subtypes.
        let types = parse_response::<GridReply>(OPEN_TYPES.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
        let value = |name: &str| {
            let index = types.columns.iter().position(|column| column == name).unwrap();
            match &types.rows[0][index] {
                Cell::Text { value, .. } => value.clone(),
                other => panic!("{name}: {other:?}"),
            }
        };
        assert_eq!(value("long_max"), "9223372036854775807");
        assert_eq!(value("long_unsafe"), "9007199254740993");
        assert_eq!(value("dec_max"), r#"{"$numberDecimal": "9.999999999999999999999999999999999E+6144"}"#);
        assert_eq!(value("moon"), r#"{"$date": {"$numberLong":"-14182940000"}}"#);
        assert_eq!(value("bin_user"), r#"{"$binary": {"base64":"/w==","subType":"80"}}"#);
        // A sorted page carries no `_id` cursor.
        let sorted = BrowseRequest { sorts: vec![BrowseSort { column: "age".into(), descending: false }], ..BrowseRequest::default() };
        let reply = parse_response::<GridReply>(OPEN_PEOPLE.as_bytes(), GRID_RESPONSE_BYTES).unwrap();
        let preview = reply.grid.into_preview(PAGE_ROWS, false).unwrap();
        assert!(checked_time_order(Engine::MongoDb, &sorted, &preview, reply.time_order).is_err());
        for (reply, columns, rows) in [(QUERY_FIND, &["_id", "name", "age", "tags", "address"][..], 2), (QUERY_COUNT, &["count"][..], 1)] {
            let SqlOutcome::Preview(result) =
                parse_response::<SqlPreviewReply>(reply.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(false, false).unwrap()
            else {
                panic!("console rows")
            };
            assert_eq!(result.columns, columns);
            assert_eq!(result.rows.len(), rows);
        }
        let SqlOutcome::Preview(plan) = parse_response::<SqlPreviewReply>(EXPLAIN.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(true, false).unwrap()
        else {
            panic!("plan rows")
        };
        assert_eq!(plan.columns, ["plan"]);
        assert!(plan.rows.iter().any(|row| matches!(&row[0], Cell::Text { value, .. } if value.contains("queryPlanner"))));
    }

    /// A collection larger than a page: the reply's `_id` cursor is what the app's next page sends back, as it
    /// received it, and the page after it continues from there.
    #[test]
    fn real_mongodb_cursor_reaches_the_next_page() {
        use super::captured::{OPEN_BIG_0, OPEN_BIG_1};
        let endpoint = endpoint();
        let big = RemoteRelation { schema: "app".into(), name: "big".into(), kind: "collection".into() };
        let first = BrowseRequest::default();
        let reply = parse_response::<GridReply>(OPEN_BIG_0.as_bytes(), GRID_RESPONSE_BYTES).unwrap();
        let page = reply.grid.into_preview(PAGE_ROWS, false).unwrap();
        assert!(page.more_rows);
        assert_eq!(page.rows.len(), PAGE_ROWS);
        let order = checked_time_order(Engine::MongoDb, &first, &page, reply.time_order).unwrap();
        let next = BrowseRequest { time_order: order, ..first }.next_page();
        let mut request = Request::new("open-object", &endpoint, "fixture-only", None, Some(&big));
        request.browse = Some(&next);
        assert_eq!(request.validate_wire(), Ok(()));
        let mut written = Vec::new();
        send_request(&mut written, &request).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(wire["browse"]["page"], 1);
        assert_eq!(wire["browse"]["after"], serde_json::json!({"time": r#"{"$numberInt":"50"}"#, "skip": 0}));
        let reply = parse_response::<GridReply>(OPEN_BIG_1.as_bytes(), GRID_RESPONSE_BYTES).unwrap();
        let second = reply.grid.into_preview(PAGE_ROWS, false).unwrap();
        assert_eq!(second.rows[0][0], Cell::Text { value: "51".into(), complete: true });
        let order = checked_time_order(Engine::MongoDb, &next, &second, reply.time_order).unwrap();
        let third = BrowseRequest { time_order: order, ..next }.next_page();
        assert_eq!(third.after().map(|cursor| cursor.time.as_str()), Some(r#"{"$numberInt":"100"}"#));
    }

    #[test]
    fn real_mongodb_issues_name_mongodb() {
        use super::captured::{REFUSED, SYNTAX};
        let _english = crate::i18n::LangGuard::set("en");
        for (code, issue) in [("not_mongodb", ReadIssue::NotMongoDb), ("unsupported_mongodb_server", ReadIssue::UnsupportedMongoDbServer)] {
            let reply = format!(r#"{{"native_read_issue":{{"code":"{code}"}}}}"#);
            assert_eq!(parse_response::<Verification>(reply.as_bytes(), PROBE_RESPONSE_BYTES).err(), Some(ProbeError::ReadIssue(issue)));
            assert!(issue.label().contains("MongoDB"), "{code}");
        }
        assert_eq!(
            parse_response::<SqlPreviewReply>(REFUSED.as_bytes(), GRID_RESPONSE_BYTES).err(),
            Some(ProbeError::ReadIssue(ReadIssue::MongoDbCommandRefused))
        );
        assert_eq!(parse_response::<SqlPreviewReply>(SYNTAX.as_bytes(), GRID_RESPONSE_BYTES).err(), Some(ProbeError::ReadIssue(ReadIssue::SyntaxError)));
        // The companion never sends the MongoDB wording of a syntax error: `run_reporting` names it.
        assert!(parse_response::<Verification>(br#"{"native_read_issue":{"code":"mongodb_syntax"}}"#, PROBE_RESPONSE_BYTES).is_err());
        assert!(!ReadIssue::MongoDbSyntax.label().contains("SQL"));
    }

    /// The editor completes exactly the companion's command allowlist and stages.
    #[test]
    fn completion_names_are_the_companion_allowlists() {
        let source = include_str!("../../driver/src/mongo_console.rs");
        let quoted = |name: &str| {
            let start = source.find(name).unwrap_or_else(|| panic!("the companion's {name}"));
            let list = &source[start..start + source[start..].find("];").unwrap()];
            let list = &list[list.find('[').unwrap()..];
            let mut names: Vec<String> = list.split('"').skip(1).step_by(2).map(str::to_owned).collect();
            names.sort();
            names
        };
        let mut commands: Vec<String> = COMMANDS.iter().map(|name| (*name).to_owned()).collect();
        commands.sort();
        assert_eq!(commands, quoted("const COMMANDS"));
        let stages = quoted("const STAGES");
        assert!(stages.iter().all(|stage| OPERATORS.contains(&stage.as_str())), "{stages:?}");
        // No refused stage or operator is offered.
        for refused in quoted("const FORBIDDEN_KEYS") {
            assert!(!OPERATORS.contains(&refused.as_str()), "{refused}");
        }
        let mut unique = OPERATORS.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), OPERATORS.len());
    }
}
