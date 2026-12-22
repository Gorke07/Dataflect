//! Read-only structure reports and comparison presentation for native server connections.

use super::super::super::schema_view::relationships::{self, Graph};
use super::{driver, *};
use crate::a11y_controls::click_on;

const DEFINITION_DISPLAY_CHARS: usize = 8_192;

pub(in super::super) struct Navigation {
    focus: FocusHandle,
    copy_focus: FocusHandle,
    scroll: ScrollHandle,
}

impl Navigation {
    pub(in super::super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self { focus: cx.focus_handle(), copy_focus: cx.focus_handle(), scroll: ScrollHandle::new() }
    }

    pub(in super::super) fn reset(&mut self) {
        self.scroll = ScrollHandle::new();
    }

    pub(in super::super) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }
}

pub(super) fn status(message: &str, failed: bool, p: &Palette) -> impl IntoElement {
    div()
        .id("postgres-structure-status")
        .debug_selector(|| "postgres-structure-status".into())
        .relative()
        .p(px(12.))
        .text_color(c(if failed { p.danger } else { p.text_muted }))
        .child(control(Control::text(t("Database Manager"), "postgres-structure-status", accesskit::Role::Status, message)))
        .child(message.to_owned())
}

pub(super) fn render(
    engine: Engine,
    snapshot: &driver::RelationStructure,
    navigation: &Navigation,
    diagram: Option<&Graph>,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
) -> impl IntoElement {
    let title = format!("{}.{}", display_text(&snapshot.relation.schema), display_text(&snapshot.relation.name));
    let scroll = navigation.scroll.clone();
    let definition = snapshot.definition.as_ref().filter(|value| !value.text.is_empty());
    let kind = snapshot.relation.kind.as_str();
    let has_constraint_section = has_constraint_section(engine, kind);
    // A MongoDB collection and time series collection have indexes; a view has none of its own.
    let has_index_section = matches!(kind, "table" | "materialized view") || engine == Engine::MongoDb && kind != "view";
    let definition_unavailable = matches!(kind, "view" | "materialized view") && definition.is_none();
    div()
        .id("postgres-structure")
        .debug_selector(|| "postgres-structure".into())
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(
            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .px(px(10.))
                .py(px(5.))
                .border_b_1()
                .border_color(c(p.border))
                .child(tagged("postgres-structure-title", accesskit::Role::Heading, title).min_w_0().font_weight(gpui::FontWeight::SEMIBOLD))
                .when(diagram.is_none() && definition.is_some_and(|definition| !definition.truncated), |header| {
                    header.child(copy_definition(navigation, p, cx))
                }),
        )
        .child(
            div()
                .id("postgres-structure-content")
                .relative()
                .track_scroll(&navigation.scroll)
                .track_focus(&navigation.focus.clone().tab_stop(true))
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .gap(px(14.))
                .p(px(10.))
                .border_1()
                .border_color(c(p.bg))
                .focus(|panel| panel.border_color(c(p.accent)))
                .overflow_y_scroll()
                .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                    let offset = scroll.offset();
                    let page = scroll.bounds().size.height;
                    let end = -scroll.max_offset().height;
                    let y = match event.keystroke.key.as_str() {
                        "up" => offset.y + px(24.),
                        "down" => offset.y - px(24.),
                        "pageup" => offset.y + page,
                        "pagedown" => offset.y - page,
                        "home" => px(0.),
                        "end" => end,
                        _ => return,
                    };
                    scroll.set_offset(gpui::point(offset.x, y.clamp(end, px(0.))));
                    window.refresh();
                    cx.stop_propagation();
                })
                .child(control(
                    Control::new(t("Database Manager"), "postgres-structure-content", accesskit::Role::Group, t("Relation structure"))
                        .focus(navigation.focus.clone()),
                ))
                .when_else(
                    diagram.is_some(),
                    |panel| panel.children(diagram.map(|graph| relationships::diagram(graph, p))),
                    |panel| {
                        panel
                            .child(columns(engine, snapshot, p))
                            .children(snapshot.timescale.as_ref().map(|details| timescale(details, p)))
                            .children(snapshot.clickhouse.as_ref().map(|details| clickhouse(details, p)))
                            .children(snapshot.redis.as_ref().map(|details| redis(details, kind, p)))
                            .children(snapshot.mongodb.as_ref().map(|details| mongodb(details, p)))
                            .when(has_constraint_section, |panel| panel.child(constraints(snapshot, p)))
                            .when(has_index_section, |panel| panel.child(indexes(snapshot, p)))
                            .children(definition.map(|definition| render_definition(definition, p)))
                            .when(definition_unavailable, |panel| {
                                panel.child(section("postgres-structure-definition", t("Definition")).child(section_note(
                                    "postgres-structure-definition-unavailable",
                                    t("View definition unavailable to this connection."),
                                    p,
                                )))
                            })
                    },
                ),
        )
}

/// Whether the structure view lists a relation's constraints. ClickHouse keeps its CHECK constraints only in a table's
/// CREATE statement, which the companion does not read: an empty list there would claim there are none. DuckDB reports
/// its constraints, so its tables show them like PostgreSQL's.
fn has_constraint_section(engine: Engine, kind: &str) -> bool {
    matches!(kind, "table" | "foreign table") && !matches!(engine, Engine::ClickHouse | Engine::Redis | Engine::MongoDb)
}

pub(in super::super) fn column_identity_label(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres | Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => t("Identity"),
        Engine::Mysql => "AUTO_INCREMENT",
    }
}

pub(in super::super) fn column_expression_label(generated: bool) -> &'static str {
    if generated { t("Generation expression") } else { "DEFAULT" }
}

fn columns(engine: Engine, snapshot: &driver::RelationStructure, p: &Palette) -> gpui::Div {
    section("postgres-structure-columns", t("Columns"))
        .children(snapshot.columns.iter().enumerate().map(|(index, column)| {
            let mut attributes = vec![display_text(&column.data_type)];
            // A MongoDB field's types come with how often the sample showed each, and how many documents had it.
            let field = snapshot.mongodb.as_ref().and_then(|details| details.fields.get(index).map(|field| (field, details.sampled)));
            if let Some((field, sampled)) = field {
                let types = field.types.iter().map(|entry| format!("{} ×{}", display_text(&entry.name), entry.count)).collect::<Vec<_>>();
                attributes = vec![types.join(", "), tf("In {} of {} sampled documents", &[&field.count, &sampled])];
            }
            if column.primary_key > 0 {
                attributes.push(tf("Primary key {}", &[&column.primary_key]));
            }
            // A Redis key's grid columns and a MongoDB document's fields are not SQL columns: nullability means nothing
            // there (a MongoDB field's presence is counted above).
            if !engine.has_console() {
                attributes.push(if column.nullable { t("Nullable").into() } else { "NOT NULL".into() });
            }
            if column.identity {
                attributes.push(column_identity_label(engine).into());
            }
            if column.generated {
                attributes.push(t("Generated").into());
            }
            // CockroachDB's hidden columns, such as `rowid`, and ClickHouse's MATERIALIZED, ALIAS and EPHEMERAL columns
            // are not in the data grid; say why.
            if column.hidden {
                attributes.push(t("Hidden").into());
            }
            let default = column.default.as_ref().map(|value| format!("{} {}", column_expression_label(column.generated), metadata_sql(value)));
            record(format!("postgres-structure-column-{index}"), display_text(&column.name), attributes.join(" · "), default, p)
        }))
        .children(snapshot.columns.is_empty().then(|| section_note("postgres-structure-columns-empty", t("No columns reported."), p)))
        .children(snapshot.columns_truncated.then(|| section_note("postgres-structure-columns-incomplete", t("Column list is incomplete."), p)))
}

/// ClickHouse's own description of a relation: its table engine, the keys that order, index, partition and sample
/// its rows, and the compression codec of each column that has one.
fn clickhouse(details: &driver::ClickHouseDetails, p: &Palette) -> gpui::Div {
    let mut section = section("postgres-structure-clickhouse", "ClickHouse").child(record(
        "postgres-structure-clickhouse-engine".into(),
        t("Table engine").into(),
        display_text(&details.engine),
        details.engine_full.as_ref().map(metadata_sql),
        p,
    ));
    let keys = [
        ("postgres-structure-clickhouse-sorting-key", t("Sorting key"), &details.sorting_key),
        ("postgres-structure-clickhouse-primary-key", t("Primary key"), &details.primary_key),
        ("postgres-structure-clickhouse-partition-key", t("Partition key"), &details.partition_key),
        ("postgres-structure-clickhouse-sampling-key", t("Sampling key"), &details.sampling_key),
    ];
    for (id, label, value) in keys {
        if let Some(value) = value {
            section = section.child(record(id.into(), label.into(), metadata_sql(value), None, p));
        }
    }
    for (index, codec) in details.codecs.iter().enumerate() {
        section = section.child(record(
            format!("postgres-structure-clickhouse-codec-{index}"),
            display_text(&codec.column),
            t("Compression codec").into(),
            Some(metadata_sql(&codec.codec)),
            p,
        ));
    }
    section.children(details.primary_key.is_some().then(|| {
        section_note(
            "postgres-structure-clickhouse-primary-key-note",
            t("ClickHouse orders and indexes rows by the primary key but does not keep its values unique."),
            p,
        )
    }))
}

/// Redis's own description of a key: its type as the server names it, its encoding, when it expires, the memory it
/// takes and its length. A detail the login may not read is left out.
fn redis(details: &driver::RedisDetails, kind: &str, p: &Palette) -> gpui::Div {
    let mut section = section("postgres-structure-redis", "Redis").child(record(
        "postgres-structure-redis-type".into(),
        t("Key type").into(),
        display_text(&details.redis_type),
        None,
        p,
    ));
    if let Some(encoding) = &details.encoding {
        section = section.child(record("postgres-structure-redis-encoding".into(), t("Encoding").into(), display_text(encoding), None, p));
    }
    let ttl = match details.ttl_ms {
        Some(milliseconds) => tf("Expires in {} ms", &[&milliseconds]),
        None => t("Does not expire").into(),
    };
    section = section.child(record("postgres-structure-redis-ttl".into(), t("Time to live").into(), ttl, None, p));
    // `RedisDetails::valid_for` admits no negative count, so each fits a `usize` on the 64-bit targets the app builds for.
    let count = |value: i64| usize::try_from(value).unwrap_or(usize::MAX);
    let bytes = |value: i64| tn("{} byte", "{} bytes", count(value), &[]);
    if let Some(memory) = details.memory_bytes {
        section = section.child(record("postgres-structure-redis-memory".into(), t("Memory usage").into(), bytes(memory), None, p));
    }
    if let Some(length) = details.length {
        let detail = if kind == "string" { bytes(length) } else { tn("{} element", "{} elements", count(length), &[]) };
        section = section.child(record("postgres-structure-redis-length".into(), t("Length").into(), detail, None, p));
    }
    section
}

/// MongoDB's own description of a collection: its type, estimated count and sample, and the options it was created
/// with: capped size, time series fields, document expiry, validator, or a view's source and pipeline.
fn mongodb(details: &driver::MongoDetails, p: &Palette) -> gpui::Div {
    let kind = match details.collection_type.as_str() {
        "view" => t("View"),
        "timeseries" => t("Time series collection"),
        _ => t("Collection"),
    };
    let mut section = section("postgres-structure-mongodb", "MongoDB").child(record(
        "postgres-structure-mongodb-type".into(),
        t("Collection type").into(),
        kind.into(),
        None,
        p,
    ));
    // `MongoDetails::valid_for` admits no negative count, so each fits a `usize` on the 64-bit targets the app builds for.
    let count = |value: i64| usize::try_from(value).unwrap_or(usize::MAX);
    if let Some(estimated) = details.estimated_count {
        let value = tn("{} document", "{} documents", count(estimated), &[]);
        section = section.child(record("postgres-structure-mongodb-count".into(), t("Estimated count").into(), value, None, p));
    }
    let sampled = tn("{} document", "{} documents", details.sampled as usize, &[]);
    section = section.child(record("postgres-structure-mongodb-sampled".into(), t("Fields sampled from").into(), sampled, None, p));
    if let Some(capped) = &details.capped {
        let mut value = tn("{} byte", "{} bytes", count(capped.size), &[]);
        if let Some(max) = capped.max {
            value = format!("{value} · {}", tn("at most {} document", "at most {} documents", count(max), &[]));
        }
        section = section.child(record("postgres-structure-mongodb-capped".into(), t("Capped").into(), value, None, p));
    }
    if let Some(series) = &details.timeseries {
        section = section.child(record("postgres-structure-mongodb-time-field".into(), t("Time field").into(), display_text(&series.time_field), None, p));
        if let Some(meta) = &series.meta_field {
            section = section.child(record("postgres-structure-mongodb-meta-field".into(), t("Meta field").into(), display_text(meta), None, p));
        }
        if let Some(granularity) = &series.granularity {
            section = section.child(record("postgres-structure-mongodb-granularity".into(), t("Granularity").into(), display_text(granularity), None, p));
        }
    }
    if let Some(seconds) = details.expire_after_seconds {
        let value = tn("{} second", "{} seconds", count(seconds), &[]);
        section = section.child(record("postgres-structure-mongodb-expire".into(), t("Documents expire after").into(), value, None, p));
    }
    if let Some(validator) = &details.validator {
        let rules = [&details.validation_level, &details.validation_action].into_iter().flatten().map(|text| display_text(text)).collect::<Vec<_>>();
        let value = if rules.is_empty() { t("Validator").to_owned() } else { rules.join(" · ") };
        section = section.child(record("postgres-structure-mongodb-validator".into(), t("Validation").into(), value, Some(metadata_sql(validator)), p));
    }
    if let Some(source) = &details.view_on {
        let pipeline = details.pipeline.as_ref().map(metadata_sql);
        section = section.child(record("postgres-structure-mongodb-view".into(), t("View of").into(), display_text(source), pipeline, p));
    }
    section
}

/// A job's procedure as a reader knows it.
fn timescale_job_name(procedure: &str) -> String {
    match procedure.rsplit('.').next().unwrap_or(procedure) {
        "policy_retention" => t("Retention policy").into(),
        "policy_compression" => t("Compression policy").into(),
        "policy_refresh_continuous_aggregate" => t("Refresh policy").into(),
        "policy_reorder" => t("Reorder policy").into(),
        _ => display_text(procedure),
    }
}

fn timescale(details: &driver::Timescale, p: &Palette) -> gpui::Div {
    let size = |bytes: u64| crate::compare_logic::human_size(bytes);
    let mut overview = Vec::new();
    if let Some(chunks) = details.chunks {
        overview.push(tn("{} chunk", "{} chunks", chunks as usize, &[]));
    }
    if let Some(bytes) = details.total_bytes {
        overview.push(size(bytes));
    }
    if let Some(materialized_only) = details.materialized_only {
        overview.push(if materialized_only { t("Real-time aggregation off").into() } else { t("Real-time aggregation on").into() });
    }
    let (title, reads) = if details.kind == "hypertable" {
        (t("Hypertable"), None)
    } else {
        let reads = details.source.as_ref().map(|source| tf("Reads {}", &[&format!("{}.{}", display_text(&source.schema), display_text(&source.name))]));
        (t("Continuous aggregate"), reads)
    };
    let mut section = section("postgres-structure-timescale", "TimescaleDB").child(record(
        "postgres-structure-timescale-overview".into(),
        title.into(),
        overview.join(" · "),
        reads,
        p,
    ));
    for (index, dimension) in details.dimensions.iter().enumerate() {
        let detail = match (dimension.interval.as_deref(), dimension.partitions) {
            (Some(interval), _) => tf("Time · {} · chunk interval {}", &[&display_text(&dimension.data_type), &display_text(interval)]),
            (None, Some(partitions)) => tf("Space · {} · {} partitions", &[&display_text(&dimension.data_type), &partitions]),
            (None, None) => display_text(&dimension.data_type),
        };
        section = section.child(record(format!("postgres-structure-timescale-dimension-{index}"), display_text(&dimension.column), detail, None, p));
    }
    let compression = match &details.compression {
        None => (t("Not enabled").to_owned(), None),
        Some(compression) => {
            let mut detail = vec![t("Enabled").to_owned()];
            if let (Some(compressed), Some(chunks)) = (compression.compressed_chunks, details.chunks) {
                detail.push(tf("{} of {} chunks compressed", &[&compressed, &chunks]));
            }
            if let (Some(before), Some(after)) = (compression.before_bytes, compression.after_bytes) {
                detail.push(format!("{} → {}", size(before), size(after)));
            }
            let settings = [(t("Segment by"), &compression.segment_by), (t("Order by"), &compression.order_by)]
                .into_iter()
                .filter_map(|(label, value)| value.as_deref().map(|value| format!("{label}: {}", display_text(value))))
                .collect::<Vec<_>>();
            (detail.join(" · "), (!settings.is_empty()).then(|| settings.join("\n")))
        }
    };
    section = section.child(record("postgres-structure-timescale-compression".into(), t("Compression").into(), compression.0, compression.1, p));
    for (index, job) in details.jobs.iter().enumerate() {
        let mut detail = vec![tf("Every {}", &[&display_text(&job.schedule_interval)])];
        detail.push(if job.scheduled { job.status.as_deref().map_or_else(|| t("Scheduled").into(), display_text) } else { t("Paused").into() });
        if let Some(status) = &job.last_run_status {
            detail.push(tf("Last run {}", &[&display_text(status)]));
        }
        if let Some(failures) = job.failures.filter(|failures| *failures > 0) {
            detail.push(tn("{} failure", "{} failures", failures as usize, &[]));
        }
        if let Some(next) = &job.next_start {
            detail.push(tf("Next {}", &[&display_text(next)]));
        }
        let name = format!("{} · #{}", timescale_job_name(&job.procedure), job.id);
        section =
            section.child(record(format!("postgres-structure-timescale-job-{index}"), name, detail.join(" · "), job.config.as_ref().map(metadata_sql), p));
    }
    if let Some(query) = &details.query {
        section = section.child(record("postgres-structure-timescale-query".into(), t("Query").into(), t("As written").into(), Some(metadata_sql(query)), p));
    }
    section
        .children(details.jobs.is_empty().then(|| section_note("postgres-structure-timescale-jobs-empty", t("No policies or jobs."), p)))
        .children(details.jobs_truncated.then(|| section_note("postgres-structure-timescale-jobs-incomplete", t("Job list is incomplete."), p)))
}

fn constraints(snapshot: &driver::RelationStructure, p: &Palette) -> gpui::Div {
    section("postgres-structure-constraints", t("Constraints"))
        .children(snapshot.constraints.iter().enumerate().map(|(index, constraint)| {
            let kind = match constraint.kind.as_str() {
                "Primary key" => t("Primary key").into(),
                "Foreign key" => t("Foreign key").into(),
                "Unique" => t("Unique").into(),
                "Check" => t("Check").into(),
                "Exclusion" => t("Exclusion").into(),
                "Not null" => "NOT NULL".into(),
                other => display_text(other),
            };
            record(format!("postgres-structure-constraint-{index}"), display_text(&constraint.name), kind, Some(metadata_sql(&constraint.definition)), p)
        }))
        .children(snapshot.constraints.is_empty().then(|| section_note("postgres-structure-constraints-empty", t("No constraints reported."), p)))
        .children(snapshot.constraints_truncated.then(|| section_note("postgres-structure-constraints-incomplete", t("Constraint list is incomplete."), p)))
}

fn indexes(snapshot: &driver::RelationStructure, p: &Palette) -> gpui::Div {
    section("postgres-structure-indexes", t("Indexes"))
        .children(snapshot.indexes.chunk_by(|a, b| a.name == b.name).enumerate().map(|(index, parts)| {
            let index_part = &parts[0];
            let kind = match index_part.kind.as_str() {
                "Primary" => t("Primary key").into(),
                "Exclusion" => t("Exclusion").into(),
                "Unique" => t("Unique").into(),
                "Index" => t("Index").into(),
                other => display_text(other),
            };
            let details = [kind, display_text(&index_part.method)].join(" · ");
            let mut parts = parts
                .iter()
                .map(|part| {
                    let expression = metadata_sql(&part.key_part);
                    let annotation = display_text(&part.details);
                    if annotation.is_empty() { format!("{}. {expression}", part.position) } else { format!("{}. {expression} · {annotation}", part.position) }
                })
                .collect::<Vec<_>>();
            if let Some(predicate) = &index_part.predicate {
                parts.push(format!("WHERE {}", metadata_sql(predicate)));
            }
            record(format!("postgres-structure-index-{index}"), display_text(&index_part.name), details, Some(parts.join("\n")), p)
        }))
        .children(snapshot.indexes.is_empty().then(|| section_note("postgres-structure-indexes-empty", t("No indexes reported."), p)))
        .children(snapshot.indexes_truncated.then(|| section_note("postgres-structure-indexes-incomplete", t("Index list is incomplete."), p)))
}

fn render_definition(definition: &driver::StructureText, p: &Palette) -> gpui::Div {
    let clipped = definition.text.chars().nth(DEFINITION_DISPLAY_CHARS).is_some();
    let mut text = definition.text.chars().take(DEFINITION_DISPLAY_CHARS).map(sql_character).collect::<String>();
    let note = if definition.truncated {
        Some(t("The server definition was shortened."))
    } else if clipped {
        Some(t("Display shortened. Copy keeps the full value."))
    } else {
        None
    };
    if clipped || definition.truncated {
        text.push('…');
    }
    section("postgres-structure-definition", t("Definition"))
        .child(
            tagged("postgres-structure-definition-sql", accesskit::Role::Document, text)
                .min_w_0()
                .p(px(8.))
                .bg(c(p.surface))
                .font_family(ui::MONO_FONT)
                .whitespace_normal(),
        )
        .children(note.map(|note| section_note("postgres-structure-definition-note", note, p)))
}

fn copy_definition(navigation: &Navigation, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
    let id = "postgres-copy-definition";
    let label = t("Copy definition");
    let focus = &navigation.copy_focus;
    let semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
    click_on(
        div()
            .id(id)
            .debug_selector(move || id.into())
            .track_focus(&focus.clone().tab_stop(true))
            .h(px(26.))
            .px(px(9.))
            .flex()
            .flex_none()
            .items_center()
            .border_1()
            .border_color(c(p.border))
            .rounded(px(theme::radius::SM))
            .focus(|button| button.border_color(c(p.accent)))
            .hover(|button| button.bg(c(p.surface_hover)))
            .cursor_pointer()
            .child(label),
        semantic,
        cx,
        move |page, event, window, cx| {
            if !event.is_keyboard() {
                DatabasePage::copy_postgres_definition(page, window, cx);
            }
        },
    )
    .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, window, cx| {
        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
            cx.stop_propagation();
            page.copy_postgres_definition(window, cx);
        }
    }))
}

pub(in super::super) fn comparison_endpoints(source: &str, target: &str, p: &Palette) -> gpui::Div {
    let relation = |id, label: &'static str, name: &str| {
        let name = display_text(name);
        div()
            .relative()
            .flex_1()
            .flex_basis(px(210.))
            .min_w_0()
            .max_w_full()
            .px(px(8.))
            .py(px(5.))
            .border_b_1()
            .border_color(c(p.border))
            .bg(c(p.surface))
            .child(control(Control::text(t("Database Manager"), id, accesskit::Role::Label, format!("{label} · {name}"))))
            .child(div().text_color(c(p.text_muted)).child(label))
            .child(div().whitespace_normal().font_family(ui::MONO_FONT).child(name))
    };
    div().flex().flex_wrap().gap(px(8.)).child(relation("postgres-comparison-source", t("Source"), source)).child(relation(
        "postgres-comparison-target",
        t("Target"),
        target,
    ))
}

pub(in super::super) fn comparison_header(source: &str, target: &str, change_count: usize, p: &Palette) -> gpui::Div {
    div().flex().flex_col().flex_none().gap(px(6.)).child(comparison_endpoints(source, target, p)).child(
        tagged(
            "postgres-comparison-count",
            accesskit::Role::Status,
            if change_count == 0 {
                t("No differences in the inspected structure.").to_owned()
            } else {
                tn("{} difference", "{} differences", change_count, &[])
            },
        )
        .text_color(c(p.text_muted)),
    )
}

pub(in super::super) fn comparison_row(index: usize, title: String, source: Option<&[String]>, target: Option<&[String]>, p: &Palette) -> gpui::Div {
    let status = match (source, target) {
        (Some(_), None) => t("Only in source"),
        (None, Some(_)) => t("Only in target"),
        _ => t("Changed"),
    };
    comparison_row_with_status(index, title, source, target, status, p)
}

pub(in super::super) fn comparison_row_with_status(
    index: usize,
    title: String,
    source: Option<&[String]>,
    target: Option<&[String]>,
    status: &'static str,
    p: &Palette,
) -> gpui::Div {
    let side = |label: &'static str, key, values: Option<&[String]>| {
        let text = values.map_or_else(|| t("Not present").to_owned(), |values| values.join("\n").chars().map(sql_character).collect::<String>());
        div()
            .relative()
            .flex_1()
            .flex_basis(px(210.))
            .min_w_0()
            .max_w_full()
            .px(px(8.))
            .py(px(5.))
            .bg(c(p.surface))
            .child(control(Control::text(
                t("Database Manager"),
                format!("postgres-comparison-{index}-{key}"),
                accesskit::Role::Label,
                format!("{label} · {text}"),
            )))
            .child(div().text_color(c(p.text_muted)).child(label))
            .child(
                div()
                    .whitespace_normal()
                    .when_else(values.is_some(), |value| value.font_family(ui::MONO_FONT), |value| value.text_color(c(p.text_muted)))
                    .child(text),
            )
    };
    div()
        .relative()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(6.))
        .pb(px(8.))
        .border_b_1()
        .border_color(c(p.border))
        .child(control(Control::text(t("Database Manager"), format!("postgres-comparison-{index}"), accesskit::Role::Heading, format!("{title} · {status}"))))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_baseline()
                .gap(px(6.))
                .child(div().min_w_0().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                .child(div().text_color(c(p.text_muted)).child(status)),
        )
        .child(div().flex().flex_wrap().gap(px(8.)).child(side(t("Source"), "source", source)).child(side(t("Target"), "target", target)))
}

fn section(id: &'static str, title: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(px(4.))
        .child(tagged(id, accesskit::Role::Heading, title.to_owned()).font_weight(gpui::FontWeight::SEMIBOLD))
}

fn record(id: String, name: String, detail: String, sql: Option<String>, p: &Palette) -> gpui::Div {
    let accessible = sql.as_ref().map_or_else(|| format!("{name} · {detail}"), |sql| format!("{name} · {detail} · {sql}"));
    div()
        .relative()
        .flex()
        .flex_col()
        .gap(px(3.))
        .py(px(4.))
        .border_b_1()
        .border_color(c(p.border))
        .child(control(Control::text(t("Database Manager"), id, accesskit::Role::Label, accessible)))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_baseline()
                .gap(px(8.))
                .child(div().min_w_0().font_family(ui::MONO_FONT).child(name))
                .child(div().min_w_0().text_color(c(p.text_muted)).child(detail)),
        )
        .children(sql.map(|sql| div().min_w_0().font_family(ui::MONO_FONT).whitespace_normal().text_color(c(p.text_muted)).child(sql)))
}

fn tagged(id: &'static str, role: accesskit::Role, text: String) -> gpui::Div {
    div().relative().child(control(Control::text(t("Database Manager"), id, role, text.clone()))).child(text)
}

fn section_note(id: &'static str, text: &str, p: &Palette) -> gpui::Div {
    tagged(id, accesskit::Role::Status, text.to_owned()).text_color(c(p.text_muted))
}

fn metadata_sql(value: &driver::StructureText) -> String {
    let mut text = value.text.chars().map(sql_character).collect::<String>();
    if value.truncated {
        text.push('…');
    }
    text
}

pub(in super::super) fn sql_character(character: char) -> char {
    if matches!(character, '\n' | '\t') {
        character
    } else if ext_manifest::is_deceptive(character) || matches!(character, '\u{2028}' | '\u{2029}') {
        '�'
    } else {
        character
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constraints_are_listed_where_the_engine_reports_them() {
        assert!(has_constraint_section(Engine::DuckDb, "table"));
        assert!(has_constraint_section(Engine::Postgres, "table"));
        assert!(!has_constraint_section(Engine::DuckDb, "view"));
        assert!(!has_constraint_section(Engine::ClickHouse, "table"));
        assert!(!has_constraint_section(Engine::Redis, "hash"));
        assert!(!has_constraint_section(Engine::MongoDb, "collection"));
    }
}
