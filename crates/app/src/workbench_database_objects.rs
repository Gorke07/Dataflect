//! Search and open relations in the active native database catalog.

use database::RelationKind;
use gpui::SharedString;

use super::*;

impl DatabasePage {
    pub(in super::super) fn can_pick_database_object(&self, cx: &App) -> bool {
        (self.postgres.connected() || self.catalog.is_some())
            && self.table_designer.is_none()
            && self.schema_diagram.is_none()
            && self.result_analysis.is_none()
            && !self.postgres.connection_form_is_open()
            && !self.notebook.as_ref().is_some_and(crate::workbench::database_glue::notebook::Notebook::visible)
            && !self.busy
            && self.inline_picker.is_none()
            && self.document_switch_allowed(cx)
            && !self.sqlite_import_blocks_navigation()
    }

    pub(in super::super) fn pick_database_object(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_pick_database_object(cx) {
            return;
        }
        let scope = self.object_search_scope();
        let return_focus = window.focused(cx).unwrap_or_else(|| self.toolbar_focus[ToolbarAction::OpenObject as usize].clone());
        if let Some(session) = &self.postgres.session {
            let identity = session.connection_id();
            let relations = session.catalog.relations.clone();
            // Redis's list may leave keys out before reaching its limit (`CatalogReply::with_limit`): say so, and an
            // empty list, in its words.
            // MongoDB's may leave out databases the login cannot list.
            let engine = session.endpoint.engine;
            let hint = match (engine.is_key_value(), engine.is_document(), session.catalog.more, relations.is_empty()) {
                (true, _, true, _) => {
                    Some(t("Not every key is listed. Search all databases by part of a key name, or open an exact database.key name, such as 0.user:1."))
                }
                (true, _, false, true) => Some(t("No keys")),
                (_, true, true, _) => Some(t(
                    "Not every collection is listed. Search all databases by part of a collection name, or open an exact database.collection name, such as app.users.",
                )),
                (_, true, false, true) => Some(t("No collections")),
                _ => None,
            };
            let picker = object_picker_with_hint(
                &scope,
                relations.iter().map(|relation| (&*relation.schema, &*relation.name, session.catalog.kind_label(relation))),
                session.catalog.more,
                hint,
                cx,
            );
            self.set_postgres_picker_with_focus(
                picker,
                Some(return_focus.clone()),
                move |page, picker, pick, window, cx| {
                    if pick == Pick::Input && page.postgres.session.as_ref().is_some_and(|s| s.connection_id() == identity && s.catalog.more) {
                        page.lookup_catalog_object(picker, window, cx);
                        return;
                    }
                    let Pick::Item { source: 0, index } = pick else { return };
                    page.postgres.picker = None;
                    if page.can_pick_database_object(cx)
                        && page.postgres.session.as_ref().is_some_and(|session| session.connection_id() == identity)
                        && let Some(relation) = relations.get(index)
                    {
                        page.open_postgres_relation(relation.clone(), window, cx);
                        if let Some(focus) = page.postgres_focus(cx) {
                            window.focus(&focus);
                        }
                    } else {
                        window.focus(&return_focus);
                    }
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let revision = self.catalog_revision;
        let relations = catalog.relations.clone();
        let picker = object_picker(
            &scope,
            relations.iter().map(|relation| {
                let kind = match relation.kind {
                    RelationKind::Table => t("Table"),
                    RelationKind::View => t("View"),
                };
                ("main", relation.name.as_str(), kind)
            }),
            catalog.more_relations,
            cx,
        );
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.inline_picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            match event {
                PickerEvent::Confirm(Pick::Input) if page.catalog_revision == revision && page.catalog.as_ref().is_some_and(|c| c.more_relations) => {
                    page.lookup_catalog_object(picker, window, cx);
                }
                PickerEvent::Confirm(Pick::Item { source: 0, index }) => {
                    page.inline_picker = None;
                    if page.can_pick_database_object(cx)
                        && !page.postgres.connected()
                        && page.catalog_revision == revision
                        && let Some(index) =
                            relations.get(*index).and_then(|relation| page.catalog.as_ref()?.relations.iter().position(|current| current == relation))
                    {
                        page.open_relation(index, window, cx);
                        window.focus(&page.tab_focus);
                    } else {
                        window.focus(&return_focus);
                    }
                    cx.notify();
                }
                PickerEvent::Dismiss => {
                    page.inline_picker = None;
                    window.focus(&return_focus);
                    cx.notify();
                }
                _ => {}
            }
        });
        window.focus(&picker.focus_handle(cx));
        self.inline_picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }
    fn object_search_scope(&self) -> String {
        let scope = if let Some(session) = &self.postgres.session {
            let mut labels = vec![session.endpoint.engine.label().to_owned()];
            if let Some(profile) = &session.profile {
                labels.push(display_text(&profile.name));
            }
            labels.push(display_text(session.endpoint.display_name()));
            labels.join(" · ")
        } else {
            self.catalog.as_ref().map_or_else(String::new, |catalog| format!("SQLite · {}", display_text(&file_label(&catalog.path))))
        };
        tf("Search in {}", &[&scope])
    }

    fn lookup_catalog_object(&mut self, picker: &Entity<Picker>, window: &mut Window, cx: &mut Context<Self>) {
        let revision = self.catalog_revision;
        let owner = self.postgres.session.as_ref().map(|s| (s.connection_id(), s.schema_revision));
        let query_revision = picker.read(cx).query_revision();
        let scope = self.object_search_scope();
        let query = picker.read(cx).query().trim().to_owned();
        let engine = self.postgres.session.as_ref().map(|session| session.endpoint.engine);
        let keys = engine.is_some_and(Engine::is_key_value);
        // A Redis key is looked up exactly only as `database.key`; other text with a dot, such as `user.1`, is a search.
        // A MongoDB database name has no dot, so everything after the first one is the collection's (`app.logs.2024`).
        let qualified = if engine.is_some_and(Engine::is_document) {
            query
                .split_once('.')
                .filter(|(schema, name)| driver::mongodb::valid_database(schema) && driver::mongodb::valid_collection(name))
                .map(|(schema, name)| (schema.to_owned(), name.to_owned()))
        } else {
            qualified_parts(&query).filter(|(schema, _)| !keys || driver::redis::valid_database(schema))
        };
        let exact = qualified.is_some();
        if !exact && (query.is_empty() || query.len() > 1024 || query.contains('\0')) {
            picker.update(cx, |p, cx| p.set_query_message(&format!("{scope} · {}", t("Enter a search of up to 1,024 bytes.")), cx));
            return;
        }
        if let Some(old) = self.object_lookup.take() {
            old.cancel();
        }
        let cancel = QueryCancellation::default();
        self.object_lookup = Some(cancel.clone());
        let task = if let Some(session) = &self.postgres.session {
            let (endpoint, password, ca) = (session.endpoint.clone(), session.password.clone(), session.ca.clone());
            let token = cancel.clone();
            cx.background_spawn(async move {
                let matches = if let Some((schema, name)) = qualified {
                    driver::lookup_object(&endpoint, &password, ca.as_deref(), schema, name, &token).map(|relation| (relation.into_iter().collect(), false))
                } else {
                    driver::search_objects(&endpoint, &password, ca.as_deref(), &query, &token).map(|matches| (matches.relations, matches.more))
                };
                matches
                    .map(|(relations, more)| (relations.into_iter().map(Found::Remote).collect::<Vec<_>>(), more))
                    .map_err(|err| Notice::Failed(err).label().to_owned())
            })
        } else if let Some(catalog) = &self.catalog {
            let (path, identity) = (catalog.path.clone(), catalog.identity.clone());
            let token = cancel.clone();
            cx.background_spawn(async move {
                let current = || SqliteFileIdentity::read(&path).ok().as_ref() == Some(&identity);
                if !current() {
                    return Err(t("The SQLite file changed. Open it again.").to_owned());
                }
                let matches = if let Some((schema, name)) = qualified {
                    if schema != "main" {
                        return Ok((Vec::new(), false));
                    }
                    database::sqlite_lookup_relation(&path, &name).map(|r| (r.into_iter().collect(), false))
                } else {
                    database::sqlite_search_relations(&path, &query, &token)
                };
                let (relations, more) = matches.map_err(|e| e.to_string())?;
                if !current() {
                    return Err(t("The SQLite file changed. Open it again.").to_owned());
                }
                Ok((relations.into_iter().map(Found::Local).collect(), more))
            })
        } else {
            return;
        };
        picker.update(cx, |p, cx| p.set_query_message(&format!("{scope} · {}", t("Looking up the database object…")), cx));
        let picker = picker.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if cancel.is_cancelled() {
                    return;
                }
                page.object_lookup = None;
                if page.a11y_picker() != Some(&picker)
                    || picker.read(cx).query_revision() != query_revision
                    || page.catalog_revision != revision
                    || page.postgres.session.as_ref().map(|s| (s.connection_id(), s.schema_revision)) != owner
                {
                    return;
                }
                let (mut matches, more) = match result {
                    Ok(matches) => matches,
                    Err(err) => {
                        picker.update(cx, |p, cx| p.set_query_message(&format!("{scope} · {err}"), cx));
                        return;
                    }
                };
                if matches.is_empty() {
                    let message = match (exact, keys) {
                        (true, true) => t("No readable key matches this exact name."),
                        (false, true) => t("No matching keys"),
                        (true, false) => t("No visible table or view matches this exact name."),
                        (false, false) => t("No matching tables or views"),
                    };
                    picker.update(cx, |p, cx| p.set_query_message(&format!("{scope} · {message}"), cx));
                    return;
                }
                if exact {
                    page.open_lookup_result(matches.remove(0), window, cx);
                } else {
                    page.inline_picker = None;
                    let hint = if more {
                        t("First 100 matches. Enter a longer name to narrow the catalog search.")
                    } else {
                        t("Select a match to open it, or enter another catalog search.")
                    };
                    let results = object_picker_with_hint(&scope, matches.iter().map(Found::parts), true, Some(hint), cx);
                    page.set_postgres_picker_with_focus(
                        results,
                        Some(page.toolbar_focus[ToolbarAction::OpenObject as usize].clone()),
                        move |page, picker, pick, window, cx| {
                            if page.catalog_revision != revision || page.postgres.session.as_ref().map(|s| (s.connection_id(), s.schema_revision)) != owner {
                                return;
                            }
                            match pick {
                                Pick::Input => page.lookup_catalog_object(picker, window, cx),
                                Pick::Item { source: 0, index } => {
                                    if let Some(found) = matches.get(index) {
                                        page.open_lookup_result(found.clone(), window, cx);
                                    }
                                }
                                _ => {}
                            }
                        },
                        window,
                        cx,
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    fn open_lookup_result(&mut self, relation: Found, window: &mut Window, cx: &mut Context<Self>) {
        self.postgres.picker = None;
        self.inline_picker = None;
        if !self.can_pick_database_object(cx) {
            cx.notify();
            return;
        }
        match relation {
            Found::Remote(relation) => {
                self.open_visible_postgres_relation(relation, window, cx);
                if let Some(focus) = self.postgres_focus(cx) {
                    window.focus(&focus);
                }
            }
            Found::Local(relation) => {
                self.open_sqlite_relation(relation, window, cx);
                window.focus(&self.tab_focus);
            }
        }
    }
}

#[derive(Clone)]
enum Found {
    Remote(driver::RemoteRelation),
    Local(Relation),
}

impl Found {
    fn parts(&self) -> (&str, &str, &'static str) {
        match self {
            Self::Remote(r) => (&r.schema, &r.name, remote_kind_label(&r.kind)),
            Self::Local(r) => ("main", &r.name, if r.kind == RelationKind::Table { t("Table") } else { t("View") }),
        }
    }
}

// Accept the same quoted names the picker displays, including doubled quotes and embedded dots.
fn qualified_parts(input: &str) -> Option<(String, String)> {
    fn part(text: &str) -> Option<(String, &str)> {
        let text = text.trim_start();
        if let Some(mut rest) = text.strip_prefix('"') {
            let mut value = String::new();
            loop {
                let (piece, tail) = rest.split_once('"')?;
                value.push_str(piece);
                if let Some(next) = tail.strip_prefix('"') {
                    value.push('"');
                    rest = next;
                } else {
                    return Some((value, tail.trim_start()));
                }
            }
        }
        let end = text.find('.').unwrap_or(text.len());
        let value = text[..end].trim_end();
        if value.is_empty() || value.contains('"') {
            return None;
        }
        Some((value.to_owned(), &text[end..]))
    }
    if input.len() > 2056 || input.contains('\0') {
        return None;
    }
    let (schema, tail) = part(input)?;
    let (name, tail) = part(tail.strip_prefix('.')?)?;
    (tail.is_empty() && !schema.is_empty() && !name.is_empty()).then_some((schema, name))
}

fn object_picker<'a>(
    scope: &str,
    relations: impl Iterator<Item = (&'a str, &'a str, &'static str)>,
    truncated: bool,
    cx: &mut Context<DatabasePage>,
) -> Entity<Picker> {
    object_picker_with_hint(scope, relations, truncated, None, cx)
}

fn object_picker_with_hint<'a>(
    scope: &str,
    relations: impl Iterator<Item = (&'a str, &'a str, &'static str)>,
    truncated: bool,
    hint: Option<&'static str>,
    cx: &mut Context<DatabasePage>,
) -> Entity<Picker> {
    let (items, search_terms): (Vec<_>, Vec<SharedString>) = relations
        .map(|(schema, name, kind)| {
            let label = format!("{}.{}", identifier_label(schema), identifier_label(name));
            let item = pick_item(&label, Some(kind.to_owned()));
            let terms = format!("{kind} {label} {kind}");
            (item, terms.into())
        })
        .unzip();
    let message = if hint.is_some() {
        hint
    } else if truncated {
        Some(t("Showing the first 1,000 tables and views. Search the entire catalog by partial name, or open an exact schema.object name."))
    } else if items.is_empty() {
        Some(t("No tables or views"))
    } else {
        None
    };
    cx.new(|cx| {
        let picker = Picker::new(vec![Source::List { prefix: "", items }], t("Open database object"), "", None, cx).with_aliases(0, search_terms);
        let picker = if truncated { picker.with_catalog_lookup(t("Search entire catalog")) } else { picker };
        picker.with_message(message.map_or_else(|| scope.to_owned(), |message| format!("{scope} · {message}")))
    })
}

fn identifier_label(identifier: &str) -> String {
    let shown = display_text(identifier);
    if shown.is_empty() || shown.contains(['.', '"']) || shown.chars().any(char::is_whitespace) { format!("\"{}\"", shown.replace('"', "\"\"")) } else { shown }
}

fn remote_kind_label(kind: &str) -> &'static str {
    match kind {
        "view" => t("View"),
        "materialized view" => t("Materialized view"),
        "foreign table" => t("Foreign table"),
        "dictionary" => t("Dictionary"),
        kind if driver::redis::KINDS.contains(&kind) => driver::redis_kind_label(kind),
        _ => t("Table"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::database_glue::tests::wait_for_off_thread_sql;

    #[test]
    fn qualified_lookup_preserves_quoted_identifier_boundaries() {
        assert_eq!(qualified_parts(r#""demo.v1"."quoted""object""#), Some(("demo.v1".into(), "quoted\"object".into())));
        for name in ["x", ".x", "x.", "x.y.z", "x.\"y", "x.\"y\"z", "\"x.y\""] {
            assert!(qualified_parts(name).is_none(), "{name:?}");
        }
    }

    #[gpui::test]
    fn native_database_object_finder_opens_beyond_catalog_page(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(880.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("database manager did not open"),
        });
        let scratch = tempfile::tempdir().unwrap();
        let live = std::env::var("DATAFLECT_TEST_OBJECT_LOOKUP_ADDRESS").ok();
        let schema = if let Some(address) = &live {
            let engine = match std::env::var("DATAFLECT_TEST_OBJECT_LOOKUP_ENGINE").as_deref() {
                Ok("mysql" | "mariadb") => Engine::Mysql,
                Ok("sqlserver") => Engine::SqlServer,
                _ => Engine::Postgres,
            };
            let endpoint = Endpoint::parse_for(engine, address).unwrap();
            let ca = read_ca(Path::new(&std::env::var("DATAFLECT_TEST_OBJECT_LOOKUP_CA").unwrap())).unwrap();
            let password = std::env::var("DATAFLECT_TEST_OBJECT_LOOKUP_PASSWORD").unwrap();
            let catalog = driver::objects(endpoint.clone(), password.clone(), Some(&ca), &QueryCancellation::default()).unwrap();
            assert!(catalog.more && catalog.relations.len() == 1000 && !catalog.relations.iter().any(|r| r.name == "zzz_lookup_target"));
            page.update_in(cx, |page, window, cx| {
                page.postgres.session = Some(workspace::Session::new(endpoint, Some(ca), password, catalog, None, window, cx));
                cx.notify();
            });
            std::env::var("DATAFLECT_TEST_OBJECT_LOOKUP_SCHEMA").unwrap()
        } else {
            let path = scratch.path().join("large.sqlite");
            let db = rusqlite::Connection::open(&path).unwrap();
            let mut ddl = String::from("BEGIN;");
            for i in 0..1000 {
                ddl.push_str(&format!("CREATE TABLE a_{i:04}(id INTEGER);"));
            }
            ddl.push_str("CREATE TABLE zzz_lookup_target(id INTEGER); INSERT INTO zzz_lookup_target VALUES (42); COMMIT;");
            db.execute_batch(&ddl).unwrap();
            page.update_in(cx, |p, w, cx| p.load(path, w, cx));
            cx.run_until_parked();
            assert!(page.read_with(cx, |p, _| {
                p.catalog.as_ref().is_some_and(|c| c.more_relations && c.relations.len() == 1000 && !c.relations.iter().any(|r| r.name == "zzz_lookup_target"))
            }));
            "main".into()
        };
        cx.run_until_parked();
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-o" });
        cx.run_until_parked();
        let picker = page.read_with(cx, |p, _| p.a11y_picker().unwrap().clone());
        let search = |query: String, cx: &mut gpui::VisualTestContext| {
            picker.update(cx, |p, cx| p.set_query(query, cx));
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        search(format!("{schema}.zzz_lookup_hidden"), cx);
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |p, _| p.object_lookup.is_none()));
        page.update_in(cx, |p, w, cx| {
            assert!(p.a11y_picker() == Some(&picker));
            let hint = picker.read(cx).a11y_view(4, w).message.unwrap();
            assert!(hint.starts_with(&p.object_search_scope()) && hint.ends_with("No visible table or view matches this exact name."));
        });
        // Edit the query before its first async response can update the picker.
        page.update_in(cx, |p, w, cx| {
            picker.update(cx, |picker, cx| picker.set_query(format!("{schema}.zzz_lookup_target"), cx));
            p.lookup_catalog_object(&picker, w, cx);
            picker.update(cx, |picker, cx| picker.set_query("different".into(), cx));
        });
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |p, _| p.object_lookup.is_none()));
        assert!(page.read_with(cx, |p, _| p.a11y_picker() == Some(&picker)));
        search(format!("{schema}.zzz_lookup_target"), cx);
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |p, _| p.a11y_picker().is_none() && !p.busy && !p.postgres.running()));
        page.read_with(cx, |p, _| {
            let grid = if let Some(session) = &p.postgres.session {
                assert_eq!(session.data.selected.as_ref().unwrap().name, "zzz_lookup_target");
                session.data.preview.as_ref().unwrap()
            } else {
                let tab = p.tabs.active().unwrap();
                assert!(matches!(&tab.kind, TabKind::Data(r) if r.name=="zzz_lookup_target"));
                &tab.state.output.as_ref().unwrap().snapshot.preview
            };
            assert_eq!(grid.rows.len(), 1);
            assert_eq!(crate::workbench::database_glue::cells::cell_text(&grid.rows[0][0]), "42");
        });

        // A partial match beyond the catalog page is selectable in the result list.
        for term in ["a_", "lookup_tar"] {
            cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-o" });
            cx.run_until_parked();
            let initial = page.read_with(cx, |p, _| p.a11y_picker().unwrap().clone());
            initial.update(cx, |p, cx| p.set_query(term.into(), cx));
            cx.simulate_keystrokes("enter");
            wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |p, _| p.a11y_picker().is_some_and(|picker| picker != &initial)));
            page.update_in(cx, |p, w, cx| {
                let results = p.a11y_picker().unwrap().read(cx).a11y_view(105, w);
                if term == "a_" {
                    assert_eq!(results.rows.len(), 100);
                    assert!(results.message.unwrap().contains("100"));
                } else {
                    assert_eq!(results.rows.len(), 1);
                    assert!(results.rows[0].0.ends_with(".zzz_lookup_target"));
                }
            });
            cx.simulate_keystrokes(if term == "a_" { "escape" } else { "enter" });
            cx.run_until_parked();
            assert!(page.read_with(cx, |p, _| p.a11y_picker().is_none()));
        }
    }
}
