//! Dialect-aware catalog suggestions for the native Database Manager SQL field.

use database::{CompletionRelation, SqlDialect, builtin_function_candidates, timescale_function_candidates};
use ext_ui::{CodeSuggestion, code_completion::CompletionState};

#[path = "database_sqlserver_completion.rs"]
mod sql_server;

const MAIN_PREFIX: &str = "\"main\".";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Suggestion {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) label: String,
    pub(crate) insertion: String,
}

pub(crate) struct SqliteCompletion(CompletionState);

impl SqliteCompletion {
    pub(crate) fn new(catalog: &[CompletionRelation]) -> Self {
        Self(scoped_state(CompletionState::for_document(), catalog_suggestions(catalog), SqlDialect::Sqlite, '"'))
    }

    pub(crate) fn suggestions(&self, sql: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
        if let Some(fix) = null_fix(sql, caret, SqlDialect::Sqlite) {
            return vec![fix];
        }
        suggestions(&self.0, sql, caret, explicit, |token, insertion| {
            if token.contains('.') { insertion } else { insertion.strip_prefix(MAIN_PREFIX).map(str::to_owned).unwrap_or(insertion) }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostgresCompletionRelation {
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) columns: Vec<String>,
    #[serde(default)]
    pub(crate) unqualified_visible: bool,
}

pub(crate) struct PostgresCompletion {
    dialect: SqlDialect,
    state: CompletionState,
    mysql_prefix: Option<String>,
    sql_server: Option<Vec<PostgresCompletionRelation>>,
    /// A Redis console: the command names it offers for a line's first word, and nothing else (no SQL).
    redis: Option<&'static [&'static str]>,
    /// A MongoDB console: the names it offers, and nothing else (no SQL).
    mongodb: Option<MongoNames>,
}

/// What a MongoDB console completes: method names after a `.`, command names inside a quoted first key, and stage and
/// operator names for a word starting with `$`.
#[derive(Clone, Copy)]
pub(crate) struct MongoNames {
    pub(crate) methods: &'static [&'static str],
    pub(crate) commands: &'static [&'static str],
    pub(crate) operators: &'static [&'static str],
}

impl PostgresCompletion {
    /// With `timescale`, TimescaleDB's functions are offered too.
    pub(crate) fn new(catalog: &[PostgresCompletionRelation], timescale: bool) -> Self {
        let mut state = CompletionState::for_document();
        state.use_postgres_catalog_resolution();
        let mut items = postgres_candidates(catalog);
        if timescale {
            items.extend(timescale_function_candidates().map(|(label, insert_text)| CodeSuggestion { label, insert_text }));
        }
        Self {
            dialect: SqlDialect::Postgres,
            state: scoped_state(state, items, SqlDialect::Postgres, '"'),
            mysql_prefix: None,
            sql_server: None,
            redis: None,
            mongodb: None,
        }
    }

    pub(crate) fn for_mysql(database: &str, catalog: &[PostgresCompletionRelation]) -> Self {
        let mut state = CompletionState::for_document();
        state.use_mysql_catalog_resolution();
        let schema = mysql_schema(database, catalog);
        let items = catalog.iter().filter(|table| Some(table.schema.as_str()) == schema).flat_map(|table| server_candidates(table, '`')).collect::<Vec<_>>();
        let mysql_prefix = schema.map(|schema| format!("{}.", quote(schema, '`')));
        Self {
            dialect: SqlDialect::Mysql,
            state: scoped_state(state, items, SqlDialect::Mysql, '`'),
            mysql_prefix,
            sql_server: None,
            redis: None,
            mongodb: None,
        }
    }

    pub(crate) fn for_sql_server(catalog: &[PostgresCompletionRelation]) -> Self {
        Self {
            dialect: SqlDialect::SqlServer,
            state: CompletionState::for_document(),
            mysql_prefix: None,
            sql_server: Some(catalog.to_vec()),
            redis: None,
            mongodb: None,
        }
    }

    /// A Redis console line: `commands` complete its first word. Redis has no SQL, so no SQL fix or catalog applies.
    pub(crate) fn for_redis(commands: &'static [&'static str]) -> Self {
        Self {
            dialect: SqlDialect::Postgres,
            state: CompletionState::for_document(),
            mysql_prefix: None,
            sql_server: None,
            redis: Some(commands),
            mongodb: None,
        }
    }

    /// A MongoDB console text (`mongo_console.rs` in the companion). MongoDB has no SQL, so no SQL fix or catalog
    /// applies.
    pub(crate) fn for_mongodb(names: MongoNames) -> Self {
        Self { dialect: SqlDialect::Postgres, state: CompletionState::for_document(), mysql_prefix: None, sql_server: None, redis: None, mongodb: Some(names) }
    }

    pub(crate) fn suggestions(&self, sql: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
        if let Some(commands) = self.redis {
            return redis_suggestions(commands, sql, caret, explicit);
        }
        if let Some(names) = self.mongodb {
            return mongodb_suggestions(names, sql, caret, explicit);
        }
        if let Some(fix) = null_fix(sql, caret, self.dialect) {
            return vec![fix];
        }
        if let Some(catalog) = &self.sql_server {
            return sql_server::suggestions(catalog, sql, caret, explicit);
        }
        suggestions(&self.state, sql, caret, explicit, |token, insertion| {
            let prefix = self.mysql_prefix.as_deref().filter(|_| !token.contains('.'));
            prefix.and_then(|prefix| insertion.strip_prefix(prefix)).map(str::to_owned).unwrap_or(insertion)
        })
    }
}

/// The command names that start with the line's first word, when the caret is in or right after that word; with
/// `explicit`, every name for an empty line. Names are matched without case and inserted in upper case, as Redis
/// documents them.
fn redis_suggestions(commands: &[&str], line: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
    let Some(before) = line.get(..caret) else { return Vec::new() };
    let start = before.len() - before.trim_start().len();
    let word = &before[start..];
    if word.contains(char::is_whitespace) || (word.is_empty() && !explicit) {
        return Vec::new();
    }
    let end = start + line[start..].find(char::is_whitespace).unwrap_or(line.len() - start);
    commands
        .iter()
        .filter(|&&name| name.len() >= word.len() && name.as_bytes()[..word.len()].eq_ignore_ascii_case(word.as_bytes()) && &line[start..end] != name)
        .map(|name| Suggestion { start, end, label: (*name).to_owned(), insertion: (*name).to_owned() })
        .collect()
}

/// The names that continue the word before the caret: a `$` word offers stages and operators, a word after a `.`
/// offers methods, and a word right after a `"` offers command names. A word is letters, digits, `_` and a leading
/// `$`. Without `explicit` an empty word offers nothing.
fn mongodb_suggestions(names: MongoNames, text: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
    let Some(before) = text.get(..caret) else { return Vec::new() };
    let part = |char: char| char.is_ascii_alphanumeric() || char == '_' || char == '$';
    let start = before.char_indices().rev().take_while(|(_, char)| part(*char)).last().map_or(caret, |(index, _)| index);
    let word = &before[start..];
    if word.is_empty() && !explicit || word[1.min(word.len())..].contains('$') {
        return Vec::new();
    }
    let end = caret + text[caret..].find(|char: char| !part(char)).unwrap_or(text.len() - caret);
    let candidates: &[&str] = if word.starts_with('$') {
        names.operators
    } else {
        match before[..start].chars().next_back() {
            Some('.') => names.methods,
            Some('"') => names.commands,
            _ => return Vec::new(),
        }
    };
    candidates
        .iter()
        .filter(|&&name| name.len() > word.len() && name.starts_with(word) || word.is_empty())
        .map(|name| Suggestion { start, end, label: (*name).to_owned(), insertion: (*name).to_owned() })
        .collect()
}

fn null_fix(sql: &str, caret: usize, dialect: SqlDialect) -> Option<Suggestion> {
    let fix = database::null_comparison_fix(sql, dialect, caret)?;
    let label = if fix.negated { crate::i18n::t("Use IS NOT NULL to test for a value") } else { crate::i18n::t("Use IS NULL to test for a missing value") };
    Some(Suggestion { start: fix.range.start, end: fix.range.end, label: label.to_owned(), insertion: fix.replacement })
}

fn scoped_state(mut state: CompletionState, mut items: Vec<CodeSuggestion>, dialect: SqlDialect, quote: char) -> CompletionState {
    items.extend(builtin_function_candidates(dialect).map(|(label, insert_text)| CodeSuggestion { label, insert_text }));
    state.set_items(&items);
    state.set_document_identifier_quote(Some(quote));
    state.restrict_catalog_columns_to_scope();
    state
}

fn suggestions(state: &CompletionState, sql: &str, caret: usize, explicit: bool, insert: impl Fn(&str, String) -> String) -> Vec<Suggestion> {
    if sql.contains('\0') {
        return Vec::new();
    }
    let Some(completion) = state.current_with_mode(sql, caret, explicit) else { return Vec::new() };
    let token = completion.token;
    let original = &sql[token.clone()];
    completion
        .items
        .into_iter()
        .filter_map(|candidate| {
            let candidate = candidate.into_owned();
            let insertion = insert(original, candidate.insert_text);
            (original != insertion).then_some(Suggestion { start: token.start, end: token.end, label: candidate.label, insertion })
        })
        .collect()
}

fn postgres_candidates(catalog: &[PostgresCompletionRelation]) -> Vec<CodeSuggestion> {
    let relations = catalog.iter().filter(|table| visible_identifier(&table.schema) && visible_identifier(&table.name));
    // The shared matcher recognizes this structural hint without guessing
    // precedence from catalog order or exposing unqualified hidden objects.
    let preferred = relations
        .clone()
        .filter(|table| table.unqualified_visible && !table.schema.contains('.') && !table.name.contains('.'))
        .map(|table| CodeSuggestion { label: table.name.clone(), insert_text: table_path(table, '"') });
    preferred.chain(relations.flat_map(|table| server_candidates(table, '"'))).collect()
}

fn mysql_schema<'a>(database: &str, catalog: &'a [PostgresCompletionRelation]) -> Option<&'a str> {
    let schema = catalog.iter().map(|entry| entry.schema.as_str()).find(|&schema| schema == database);
    if schema.is_some() {
        return schema;
    }
    let mut candidates = catalog.iter().map(|entry| entry.schema.as_str()).filter(|schema| schema.eq_ignore_ascii_case(database));
    let schema = candidates.next()?;
    candidates.all(|candidate| candidate == schema).then_some(schema)
}

fn table_path(table: &PostgresCompletionRelation, delimiter: char) -> String {
    format!("{}.{}", quote(&table.schema, delimiter), quote(&table.name, delimiter))
}

fn server_candidates(table: &PostgresCompletionRelation, delimiter: char) -> impl Iterator<Item = CodeSuggestion> + '_ {
    let label = format!("{}.{}", table.schema, table.name);
    let valid = visible_identifier(&table.schema) && visible_identifier(&table.name);
    let relation = valid.then(|| CodeSuggestion { label: label.clone(), insert_text: table_path(table, delimiter) });
    let columns = (valid && !table.schema.contains('.') && !table.name.contains('.'))
        .then_some(&table.columns)
        .into_iter()
        .flatten()
        .filter(|column| visible_identifier(column))
        .map(move |column| CodeSuggestion { label: format!("{label}.{column}"), insert_text: quote(column, delimiter) });
    relation.into_iter().chain(columns)
}

fn catalog_suggestions(catalog: &[CompletionRelation]) -> Vec<CodeSuggestion> {
    catalog
        .iter()
        .filter(|relation| visible_identifier(&relation.name))
        .flat_map(|relation| {
            let table = format!("main.{}", relation.name);
            let relation_suggestion = CodeSuggestion { label: table.clone(), insert_text: format!("{MAIN_PREFIX}{}", quote(&relation.name, '"')) };
            // The shared wire format uses dots as unescaped scope separators.
            let columns = (!relation.name.contains('.'))
                .then_some(&relation.columns)
                .into_iter()
                .flatten()
                .filter(|column| !column.contains('.') && visible_identifier(column))
                .map(move |column| CodeSuggestion { label: format!("{table}.{column}"), insert_text: quote(column, '"') });
            std::iter::once(relation_suggestion).chain(columns)
        })
        .collect()
}

fn visible_identifier(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().all(|ch| {
            !ch.is_control()
                && !matches!(ch, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{061C}' | '\u{FEFF}' | '\u{00AD}')
        })
}

fn quote(name: &str, delimiter: char) -> String {
    format!("{delimiter}{}{delimiter}", name.replace(delimiter, &format!("{delimiter}{delimiter}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mongodb_texts_complete_methods_commands_and_operators() {
        let mongodb = PostgresCompletion::for_mongodb(MongoNames {
            methods: &["find", "findOne", "getSiblingDB"],
            commands: &["find", "listIndexes"],
            operators: &["$group", "$gt", "$gte", "$match"],
        });
        let labels = |text: &str, caret: usize, explicit: bool| mongodb.suggestions(text, caret, explicit).into_iter().map(|s| s.label).collect::<Vec<_>>();
        assert_eq!(labels("db.users.fi", 11, false), ["find", "findOne"]);
        assert_eq!(labels("db.get", 6, false), ["getSiblingDB"]);
        assert_eq!(labels(r#"db.c.find({"age": {"$g"#, 22, false), ["$group", "$gt", "$gte"]);
        assert_eq!(labels(r#"{"li"#, 4, false), ["listIndexes"]);
        let replaced = mongodb.suggestions("db.c.fi({})", 6, false);
        assert_eq!((replaced[0].start, replaced[0].end), (5, 7));
        // Plain words, SQL, an empty word and a full name get nothing; an explicit request after a dot lists methods.
        assert!(labels("SELECT", 6, false).is_empty());
        assert!(labels("db.c.", 5, false).is_empty());
        assert_eq!(labels("db.c.", 5, true).len(), 3);
        assert!(labels("x = NULL", 8, true).is_empty());
        assert_eq!(labels("db.c.find", 9, false), ["findOne"]);
        assert!(labels("$gte", 4, false).is_empty());
    }

    #[test]
    fn redis_lines_complete_their_command_name_only() {
        const COMMANDS: &[&str] = &["GET", "GETRANGE", "HGETALL", "ZRANGE"];
        let redis = PostgresCompletion::for_redis(COMMANDS);
        let labels = |line: &str, caret: usize, explicit: bool| redis.suggestions(line, caret, explicit).into_iter().map(|s| s.label).collect::<Vec<_>>();
        assert_eq!(labels("ge", 2, false), ["GET", "GETRANGE"]);
        assert_eq!(labels("  hg key", 4, false), ["HGETALL"]);
        let replaced = redis.suggestions("  hg key", 4, false);
        assert_eq!((replaced[0].start, replaced[0].end), (2, 4));
        // Arguments, empty lines and SQL get nothing; an explicit request on an empty line lists every name.
        assert!(labels("GET ke", 6, false).is_empty());
        assert!(labels("", 0, false).is_empty());
        assert_eq!(labels("", 0, true).len(), COMMANDS.len());
        assert!(labels("SELECT", 6, false).is_empty());
        assert!(labels("x = NULL", 8, true).is_empty());
        // A name already typed in full offers its longer siblings only.
        assert_eq!(labels("GET", 3, false), ["GETRANGE"]);
    }

    fn sqlite_suggestions(sql: &str, caret: usize, catalog: &[CompletionRelation], explicit: bool) -> Vec<Suggestion> {
        SqliteCompletion::new(catalog).suggestions(sql, caret, explicit)
    }

    fn catalog() -> Vec<CompletionRelation> {
        vec![
            CompletionRelation { name: "Orders".into(), columns: vec!["id".into(), "Total Amount".into()] },
            CompletionRelation { name: "customers".into(), columns: vec!["id".into(), "email".into()] },
            CompletionRelation { name: "audit\"log".into(), columns: vec!["details".into()] },
        ]
    }

    fn completed(sql: &str, explicit: bool) -> Vec<String> {
        let (before, after) = sql.split_once('|').unwrap();
        let text = format!("{before}{after}");
        sqlite_suggestions(&text, before.len(), &catalog(), explicit)
            .into_iter()
            .map(|suggestion| format!("{}{}{}", &text[..suggestion.start], suggestion.insertion, &text[suggestion.end..]))
            .collect()
    }

    #[test]
    fn completes_table_names_and_preserves_schema_qualification() {
        assert_eq!(completed("SELECT * FROM au|log", false), ["SELECT * FROM \"audit\"\"log\""]);
        assert_eq!(completed("SELECT * FROM main.or|", false), ["SELECT * FROM \"main\".\"Orders\""]);
        assert_eq!(completed("SELECT * FROM \"main\".or|", false), ["SELECT * FROM \"main\".\"Orders\""]);
    }

    #[test]
    fn replaces_only_the_quoted_member_at_the_caret() {
        let sql = "SELECT '🍒', o.\"Total Bad\" FROM \"Orders\" AS o";
        let caret = sql.find(" Bad").unwrap();
        let items = sqlite_suggestions(sql, caret, &catalog(), false);
        assert_eq!(items.len(), 1);
        assert_eq!(&sql[items[0].start..items[0].end], "\"Total Bad\"");
        assert_eq!(items[0].insertion, "\"Total Amount\"");
        assert!(sqlite_suggestions(sql, sql.find('🍒').unwrap() + 1, &catalog(), true).is_empty());
    }

    #[test]
    fn qualified_join_completions_do_not_use_other_tables() {
        assert_eq!(completed("SELECT o.e| FROM Orders o JOIN customers c ON o.id = c.id", false), Vec::<String>::new());
        assert_eq!(
            completed("SELECT c.e| FROM Orders o JOIN customers c ON o.id = c.id", false),
            ["SELECT c.\"email\" FROM Orders o JOIN customers c ON o.id = c.id"]
        );
        assert_eq!(
            completed("SELECT i| FROM Orders o JOIN customers c ON o.id = c.id", false),
            [
                "SELECT o.\"id\" FROM Orders o JOIN customers c ON o.id = c.id",
                "SELECT c.\"id\" FROM Orders o JOIN customers c ON o.id = c.id",
                "SELECT IFNULL( FROM Orders o JOIN customers c ON o.id = c.id",
                "SELECT INSTR( FROM Orders o JOIN customers c ON o.id = c.id",
            ],
        );
    }

    #[test]
    fn unqualified_columns_match_current_sources_only() {
        assert!(completed("SELECT e| FROM Orders", false).is_empty());
        assert_eq!(completed("SELECT e| FROM customers", false), ["SELECT \"email\" FROM customers"]);
    }

    #[test]
    fn completes_builtin_functions_without_catalog_entries() {
        let sqlite = |marked: &str| {
            let (before, after) = marked.split_once('|').unwrap();
            let text = format!("{before}{after}");
            SqliteCompletion::new(&[]).suggestions(&text, before.len(), false)
        };
        let items = sqlite("SELECT strf|");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "STRFTIME(format, time_value)");
        assert_eq!(items[0].insertion, "STRFTIME(");
        assert_eq!(sqlite("SELECT strf|lime('format', '2026-01-01')")[0].insertion, "STRFTIME");

        let postgres = PostgresCompletion::new(&[], false);
        let mysql = PostgresCompletion::for_mysql("sales", &[]);
        assert_eq!(remote_completed("SELECT date_tr|", &postgres), ["SELECT DATE_TRUNC("]);
        assert_eq!(remote_completed("SELECT date_fo|", &mysql), ["SELECT DATE_FORMAT("]);
        assert!(remote_completed("SELECT date_fo|", &postgres).is_empty());
        assert!(remote_completed("SELECT date_tr|", &mysql).is_empty());
        assert!(sqlite("SELECT date_tr|").is_empty());

        // TimescaleDB's functions only where the database has the extension.
        let timescale = PostgresCompletion::new(&[], true);
        assert_eq!(remote_completed("SELECT time_b|", &timescale), ["SELECT TIME_BUCKET(", "SELECT TIME_BUCKET_GAPFILL("]);
        assert_eq!(remote_completed("SELECT date_tr|", &timescale), ["SELECT DATE_TRUNC("]);
        assert!(remote_completed("SELECT time_b|", &postgres).is_empty());
    }

    #[test]
    fn native_function_completions_require_an_unqualified_expression() {
        for marked in ["coa|", "SELECT * FROM coa|", "SELECT o.coa| FROM Orders o", "SELECT 1 AS coa|", "SELECT 'coa|'", "SELECT 1 -- coa|"] {
            assert!(completed(marked, true).is_empty(), "{marked}");
        }
        assert_eq!(completed("SELECT 1 WHERE coa|", false), ["SELECT 1 WHERE COALESCE("]);
        assert_eq!(completed("UPDATE Orders SET id = coa|", false), ["UPDATE Orders SET id = COALESCE("]);
        assert_eq!(completed("INSERT INTO Orders VALUES (coa|)", false), ["INSERT INTO Orders VALUES (COALESCE()"]);
        assert_eq!(completed("DELETE FROM Orders WHERE coa|", false), ["DELETE FROM Orders WHERE COALESCE("]);
    }

    #[test]
    fn opens_automatically_after_from_but_not_after_an_ordinary_space() {
        assert_eq!(completed("SELECT * FROM |", false).len(), 3);
        assert!(completed("SELECT * FROM |Orders", false).is_empty());
        assert!(completed("SELECT |", false).is_empty());
        assert!(completed("SELECT 'or|ders'", true).is_empty());
    }

    fn postgres_table(schema: &str, name: &str, columns: &[&str], unqualified_visible: bool) -> PostgresCompletionRelation {
        PostgresCompletionRelation {
            schema: schema.into(),
            name: name.into(),
            columns: columns.iter().map(|column| (*column).into()).collect(),
            unqualified_visible,
        }
    }

    fn postgres_completed(sql: &str, catalog: &[PostgresCompletionRelation]) -> Vec<String> {
        remote_completed(sql, &PostgresCompletion::new(catalog, false))
    }

    fn remote_completed(sql: &str, completion: &PostgresCompletion) -> Vec<String> {
        let (before, after) = sql.split_once('|').expect("test input contains a caret marker");
        let text = format!("{before}{after}");
        completion
            .suggestions(&text, before.len(), false)
            .into_iter()
            .map(|suggestion| format!("{}{}{}", &text[..suggestion.start], suggestion.insertion, &text[suggestion.end..]))
            .collect()
    }

    #[test]
    fn postgres_honors_search_path_and_exact_quoted_bindings() {
        let catalog = [
            postgres_table("archive", "orders", &["old_total"], false),
            postgres_table("public", "orders", &["total", "Gross.Total"], true),
            postgres_table("archive", "private_orders", &["private_total"], false),
            postgres_table("Showroom", "Retail", &["receipt"], true),
        ];
        assert_eq!(postgres_completed("SELECT o.to| FROM ORDERS AS o", &catalog), [r#"SELECT o."total" FROM ORDERS AS o"#]);
        assert!(postgres_completed("SELECT o.old| FROM orders AS o", &catalog).is_empty());
        assert!(postgres_completed("SELECT o.priv| FROM private_orders AS o", &catalog).is_empty());
        assert_eq!(
            postgres_completed("SELECT o.priv| FROM ARCHIVE.private_orders AS o", &catalog),
            [r#"SELECT o."private_total" FROM ARCHIVE.private_orders AS o"#]
        );
        assert!(postgres_completed("SELECT o.rec| FROM Showroom.Retail AS o", &catalog).is_empty());
        assert_eq!(postgres_completed(r#"SELECT o.rec| FROM "Showroom"."Retail" AS o"#, &catalog), [r#"SELECT o."receipt" FROM "Showroom"."Retail" AS o"#]);
        assert!(postgres_completed(r#"SELECT salealias.to| FROM orders AS "SaleAlias""#, &catalog).is_empty());
        assert_eq!(
            postgres_completed(r#"SELECT "SaleAlias"."Gross.To|Bad" FROM orders AS "SaleAlias""#, &catalog),
            [r#"SELECT "SaleAlias"."Gross.Total" FROM orders AS "SaleAlias""#]
        );
    }

    #[test]
    fn postgres_reuses_join_aliases_and_preserves_quoted_schema_names() {
        let catalog = [
            postgres_table("public", "orders", &["id", "ordered"], true),
            postgres_table("clients", "customers", &["id", "email"], true),
            postgres_table("sales \"region\"", "Quoted \"orders\"", &["receipt"], false),
        ];
        assert_eq!(
            postgres_completed("SELECT i| FROM orders o JOIN customers c ON o.id = c.id", &catalog),
            [r#"SELECT o."id" FROM orders o JOIN customers c ON o.id = c.id"#, r#"SELECT c."id" FROM orders o JOIN customers c ON o.id = c.id"#]
        );
        assert_eq!(postgres_completed(r#"SELECT * FROM "sales ""region""".Quo|tail"#, &catalog), [r#"SELECT * FROM "sales ""region"""."Quoted ""orders""""#]);
        assert!(postgres_completed("SELECT customers.e| FROM orders AS o", &catalog).is_empty());
        assert_eq!(
            postgres_completed("WITH orders AS (SELECT 1 AS local_flag) SELECT o.loc| FROM orders o", &catalog),
            ["WITH orders AS (SELECT 1 AS local_flag) SELECT o.local_flag FROM orders o"]
        );
    }

    #[test]
    fn mysql_uses_current_database_and_preserves_backtick_paths() {
        let catalog = [
            postgres_table("sales", "Orders", &["id", "Gross.Total", "Paid`Amount"], false),
            postgres_table("sales", "Customers", &["id", "email"], false),
            postgres_table("Sales", "Archive", &["old_amount"], false),
        ];
        let completion = PostgresCompletion::for_mysql("sales", &catalog);
        assert_eq!(remote_completed("SELECT * FROM Or|tail", &completion), ["SELECT * FROM `Orders`"]);
        assert_eq!(remote_completed("SELECT * FROM `sales`.Or|tail", &completion), ["SELECT * FROM `sales`.`Orders`"]);
        assert_eq!(remote_completed("SELECT * FROM sales.Or|tail", &completion), ["SELECT * FROM `sales`.`Orders`"]);
        assert!(remote_completed("SELECT * FROM Ar|", &completion).is_empty());
        assert!(remote_completed("SELECT * FROM `elsewhere`.Or|", &completion).is_empty());
        assert_eq!(remote_completed("SELECT o.`gross.to|tail` FROM `sales`.`Orders` o", &completion), ["SELECT o.`Gross.Total` FROM `sales`.`Orders` o"]);
        assert_eq!(remote_completed("SELECT o.Pa| FROM Orders o", &completion), ["SELECT o.`Paid``Amount` FROM Orders o"]);
        assert_eq!(remote_completed("SELECT gr| FROM orders", &completion), ["SELECT `Gross.Total` FROM orders", "SELECT GROUP_CONCAT( FROM orders"]);
        assert_eq!(
            remote_completed("SELECT i| FROM Orders o JOIN Customers c ON o.id = c.id", &completion),
            [
                "SELECT o.`id` FROM Orders o JOIN Customers c ON o.id = c.id",
                "SELECT c.`id` FROM Orders o JOIN Customers c ON o.id = c.id",
                "SELECT IFNULL( FROM Orders o JOIN Customers c ON o.id = c.id",
            ],
        );
        assert!(remote_completed("SELECT o.em| FROM Orders o JOIN Customers c ON o.id = c.id", &completion).is_empty());
        assert!(remote_completed("SELECT 'o.em|' FROM Orders o", &completion).is_empty());
        assert!(remote_completed("SELECT \"o.em|\" FROM Orders o", &completion).is_empty());
        assert!(remote_completed("SELECT id FROM Orders # or|", &completion).is_empty());
        assert_eq!(
            remote_completed("WITH Orders AS (SELECT 1 AS local_flag) SELECT o.loc| FROM Orders o", &completion),
            ["WITH Orders AS (SELECT 1 AS local_flag) SELECT o.local_flag FROM Orders o"],
        );
    }

    #[test]
    fn mysql_uses_exact_bindings_and_refuses_ambiguous_case_folding() {
        let mixed_catalog = [postgres_table("sales", "Orders", &["gross"], false), postgres_table("Sales", "Unrelated", &["other"], false)];
        let completion = PostgresCompletion::for_mysql("SALES", &mixed_catalog);
        assert!(remote_completed("SELECT * FROM Or|", &completion).is_empty());
        let completion = PostgresCompletion::for_mysql("SALES", &mixed_catalog[..1]);
        assert_eq!(remote_completed("SELECT * FROM `SALES`.Or|", &completion), ["SELECT * FROM `SALES`.`Orders`"]);

        let catalog = [postgres_table("sales", "Orders", &["gross"], false), postgres_table("sales", "orders", &["net"], false)];
        let completion = PostgresCompletion::for_mysql("sales", &catalog);
        assert_eq!(remote_completed("SELECT o.gr| FROM Orders o", &completion), ["SELECT o.`gross` FROM Orders o"]);
        assert_eq!(remote_completed("SELECT ex.n| FROM orders ex", &completion), ["SELECT ex.`net` FROM orders ex"]);
        assert!(remote_completed("SELECT o.gr| FROM ORDERS o", &completion).is_empty());
    }
}
