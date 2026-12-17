//! Group and compare the rows already loaded into the result grid.

use std::collections::{BTreeMap, BTreeSet};

use database::Preview;

use super::{inspector::inspector_button, *};
use crate::a11y_controls::said;

const MAX_BARS: usize = 24;
const MAX_DIFFERENCES: usize = 24;

pub(super) struct Snapshot {
    pub(super) title: String,
    pub(super) preview: Preview,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ValueKey<'a> {
    Null,
    Integer(i64),
    Real(u64),
    Text(&'a str),
    Blob(&'a [u8]),
}

impl<'a> ValueKey<'a> {
    fn exact(cell: &'a Cell) -> Option<Self> {
        match cell {
            Cell::Null => Some(Self::Null),
            Cell::Integer(value) => Some(Self::Integer(*value)),
            Cell::Real(value) => Some(Self::Real(if *value == 0. { 0. } else { *value }.to_bits())),
            Cell::Text { value, complete: true } => Some(Self::Text(value)),
            Cell::Blob { prefix, length } if *length == prefix.len() => Some(Self::Blob(prefix)),
            _ => None,
        }
    }
}

/// Prefer the smallest non-constant distribution that fits in the chart.
/// Keep the first column on ties or when no complete column has repeated values.
fn initial_group(preview: &Preview) -> usize {
    let mut best = 0;
    let mut limit = MAX_BARS;
    'columns: for column in 0..preview.columns.len() {
        let mut distinct = BTreeSet::new();
        for row in &preview.rows {
            let Some(key) = row.get(column).and_then(ValueKey::exact) else { continue 'columns };
            distinct.insert(key);
            if distinct.len() > limit {
                continue 'columns;
            }
        }
        if distinct.len() >= 2 && distinct.len() < preview.rows.len() {
            best = column;
            if distinct.len() == 2 {
                break;
            }
            limit = distinct.len() - 1;
        }
    }
    best
}

pub(super) struct Analysis {
    source: Snapshot,
    other: Vec<Snapshot>,
    group: usize,
    comparison: Option<usize>,
    selecting: bool,
    columns: Vec<FocusHandle>,
    targets: Vec<FocusHandle>,
    controls: [FocusHandle; 3],
    origin: FocusHandle,
}

impl Analysis {
    fn new(source: Snapshot, other: Vec<Snapshot>, origin: FocusHandle, cx: &mut Context<DatabasePage>) -> Self {
        Self {
            columns: source.preview.columns.iter().map(|_| cx.focus_handle()).collect(),
            targets: other.iter().map(|_| cx.focus_handle()).collect(),
            controls: std::array::from_fn(|_| cx.focus_handle()),
            origin,
            group: initial_group(&source.preview),
            source,
            other,
            comparison: None,
            selecting: false,
        }
    }

    pub(super) fn render(&self, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let title = tf("Analyze {} · {} loaded rows", &[&self.source.title, &self.source.preview.rows.len()]);
        let comparisons = !self.other.is_empty();
        let compare = self.comparison.and_then(|index| self.other.get(index));
        let toggle = |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            if let Some(analysis) = &mut page.result_analysis {
                analysis.selecting = !analysis.selecting;
                if analysis.selecting
                    && let Some(focus) = analysis.targets.first()
                {
                    window.focus(focus);
                }
                cx.notify();
            }
        };
        let content = if let Some(target) = compare {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(render_comparison(&self.source, target, p))
                .child(div().flex().child(inspector_button(
                    "database-analysis-grouping",
                    t("Back to grouping"),
                    &self.controls[2],
                    false,
                    p,
                    cx,
                    |page, _, cx| {
                        if let Some(analysis) = &mut page.result_analysis {
                            analysis.comparison = None;
                            cx.notify();
                        }
                    },
                )))
                .into_any_element()
        } else {
            self.render_grouping(p, cx)
        };
        div()
            .id("database-result-analysis")
            .debug_selector(|| "database-result-analysis".into())
            .flex()
            .flex_col()
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .p(px(12.))
            .gap(px(9.))
            .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    page.close_result_analysis(window, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .items_center()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .child(said(t("Database Manager"), "database-analysis-title", accesskit::Role::Heading, &title))
                            .child(title.clone()),
                    )
                    .when(comparisons, |bar| {
                        bar.child(inspector_button("database-analysis-compare", t("Compare results…"), &self.controls[0], self.selecting, p, cx, toggle))
                    })
                    .child(inspector_button("database-analysis-close", t("Close"), &self.controls[1], false, p, cx, DatabasePage::close_result_analysis)),
            )
            .when(self.source.preview.more_rows, |panel| panel.child(analysis_note(t("Only the loaded rows are included."), p)))
            .when(self.selecting, |panel| {
                panel.child(div().flex().flex_wrap().gap(px(5.)).children(self.other.iter().enumerate().map(|(index, target)| {
                    inspector_button(
                        format!("database-analysis-target-{index}"),
                        &target.title,
                        &self.targets[index],
                        self.comparison == Some(index),
                        p,
                        cx,
                        move |page, window, cx| page.set_result_comparison(index, window, cx),
                    )
                })))
            })
            .child(content)
            .into_any_element()
    }

    fn render_grouping(&self, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let grouping = self.source.preview.columns.get(self.group).map(|column| tf("Rows by {}", &[&column])).unwrap_or_default();
        let (groups, skipped) = groups(&self.source.preview, self.group);
        let largest = groups.first().map_or(1., |(_, count)| *count as f32);
        div()
            .flex()
            .flex_col()
            .gap(px(7.))
            .child(t("Group by"))
            .child(div().flex().flex_wrap().gap(px(5.)).children(self.source.preview.columns.iter().enumerate().map(|(index, name)| {
                inspector_button(
                    format!("database-analysis-column-{index}"),
                    &super::browse::browse_label(name),
                    &self.columns[index],
                    self.group == index,
                    p,
                    cx,
                    move |page, _, cx| {
                        if let Some(analysis) = &mut page.result_analysis {
                            analysis.group = index;
                            cx.notify();
                        }
                    },
                )
            })))
            .child(
                div()
                    .relative()
                    .child(said(t("Database Manager"), "database-analysis-group-title", accesskit::Role::Heading, &grouping))
                    .child(grouping.clone()),
            )
            .when(skipped != 0, |view| view.child(analysis_note(&tf("{} rows with clipped grouping values were skipped.", &[&skipped]), p)))
            .children(groups.iter().take(MAX_BARS).enumerate().map(|(index, (label, count))| {
                let accessible = tf("{0} · {1} rows", &[&label, &count]);
                div()
                    .id(("database-analysis-bar", index))
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(said(t("Database Manager"), format!("database-analysis-bar-{index}"), accesskit::Role::Label, accessible))
                    .child(div().flex_none().w(px(140.)).truncate().child(label.clone()))
                    .child(div().flex_1().child(div().w(gpui::relative(*count as f32 / largest)).h(px(13.)).rounded(px(2.)).bg(c(p.accent))))
                    .child(div().flex_none().min_w(px(30.)).text_right().child(count.to_string()))
            }))
            .when(groups.len() > MAX_BARS, |view| view.child(analysis_note(&tf("Showing 24 of {} groups.", &[&groups.len()]), p)))
            .into_any_element()
    }
}

fn groups(preview: &Preview, column: usize) -> (Vec<(String, usize)>, usize) {
    let mut counts = BTreeMap::new();
    let mut skipped = 0;
    for row in &preview.rows {
        let Some(cell) = row.get(column) else { continue };
        let Some(key) = ValueKey::exact(cell) else {
            skipped += 1;
            continue;
        };
        let group = counts.entry(key).or_insert_with(|| (group_label(cell), 0));
        group.1 += 1;
    }
    let mut groups: Vec<_> = counts.into_values().collect();
    groups.sort_by(|earlier, later| later.1.cmp(&earlier.1).then_with(|| earlier.0.cmp(&later.0)));
    (groups, skipped)
}

fn group_label(cell: &Cell) -> String {
    match cell {
        Cell::Null => t("SQL NULL").into(),
        Cell::Text { value, .. } => format!("\"{}\"", super::browse::browse_label(value)),
        _ => cell_text(cell),
    }
}

fn render_comparison(source: &Snapshot, target: &Snapshot, p: &Palette) -> AnyElement {
    let first = &source.preview;
    let second = &target.preview;
    let heading = tf("{0} compared with {1}", &[&source.title, &target.title]);
    let mut panel = div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(7.))
        .child(div().relative().child(said(t("Database Manager"), "database-comparison-heading", accesskit::Role::Heading, &heading)).child(heading));
    if first.columns != second.columns {
        return panel.child(analysis_note(t("Choose results with the same columns in the same order."), p)).into_any_element();
    }
    let mut compared: BTreeMap<Vec<ValueKey>, (String, [usize; 2])> = BTreeMap::new();
    let mut skipped = 0;
    for (index, preview) in [first, second].into_iter().enumerate() {
        for row in &preview.rows {
            let Some(key) = row.iter().map(ValueKey::exact).collect::<Option<Vec<_>>>() else {
                skipped += 1;
                continue;
            };
            let entry = compared.entry(key).or_insert_with(|| (row.iter().map(group_label).collect::<Vec<_>>().join(" · "), [0, 0]));
            entry.1[index] += 1;
        }
    }
    let matches = compared.values().map(|(_, [a, b])| (*a).min(*b)).sum::<usize>();
    let counts = compared.values().fold([0, 0], |[left, right], (_, [a, b])| [left + a.saturating_sub(*b), right + b.saturating_sub(*a)]);
    let summary = tf("{0} matched · {1} only in first · {2} only in second", &[&matches, &counts[0], &counts[1]]);
    panel = panel
        .child(
            div()
                .relative()
                .id("database-comparison-counts")
                .debug_selector(|| "database-comparison-counts".into())
                .child(said(t("Database Manager"), "database-comparison-counts", accesskit::Role::Status, &summary))
                .child(summary),
        )
        .when(first.more_rows || second.more_rows, |view| view.child(analysis_note(t("The comparison covers loaded rows only."), p)))
        .when(skipped != 0, |view| view.child(analysis_note(&tf("{} rows with clipped values were skipped.", &[&skipped]), p)));
    if first.hidden_columns > 0 || second.hidden_columns > 0 {
        panel = panel.child(analysis_note(t("Only the columns loaded in both previews are compared."), p));
    }
    let differing: Vec<_> = compared.into_values().filter(|(_, [a, b])| a != b).collect();
    if differing.is_empty() {
        return panel.into_any_element();
    }
    let columns = first.columns.iter().map(|name| browse::browse_label(name)).collect::<Vec<_>>().join(" · ");
    let line = || div().flex().items_center().min_w_0().gap(px(8.)).px(px(9.)).py(px(5.)).border_b_1().border_color(c(p.border));
    let count_column = || div().w(gpui::relative(0.25)).max_w(px(180.)).flex_none().text_right().truncate();
    let header = line()
        .bg(c(p.surface))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(div().flex_1().min_w_0().truncate().child(columns))
        .child(count_column().child(source.title.clone()))
        .child(count_column().child(target.title.clone()));
    let difference_count = differing.len();
    let rows = differing.into_iter().take(MAX_DIFFERENCES).enumerate().map(|(index, (label, [a, b]))| {
        let description = format!("{label} · {} × {a} · {} × {b}", source.title, target.title);
        line()
            .id(("database-comparison-row", index))
            .relative()
            .hover(|row| row.bg(c(p.surface_hover)))
            .child(said(t("Database Manager"), format!("database-comparison-row-{index}"), accesskit::Role::Label, &description))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(count_column().text_color(c(if a > b { p.accent } else { p.text_muted })).child(a.to_string()))
            .child(count_column().text_color(c(if b > a { p.accent } else { p.text_muted })).child(b.to_string()))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(description.clone().into())).into())
    });
    panel
        .child(div().flex().flex_col().min_w_0().flex_none().child(header).children(rows))
        .when(difference_count > MAX_DIFFERENCES, |view| view.child(analysis_note(&tf("Showing {} of {}", &[&MAX_DIFFERENCES, &difference_count]), p)))
        .into_any_element()
}

fn analysis_note(label: &str, p: &Palette) -> gpui::Div {
    div().text_color(c(p.text_muted)).child(label.to_owned())
}

impl DatabasePage {
    pub(super) fn can_analyze_results(&self, cx: &App) -> bool {
        !self.busy && !self.choosing_file && self.a11y_picker().is_none() && (!self.postgres.connected() || self.document_switch_allowed(cx))
    }

    pub(super) fn open_result_analysis(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_analyze_results(cx) {
            return;
        }
        let sources = if self.postgres.connected() {
            self.postgres.analysis_sources()
        } else {
            self.tabs.active().and_then(|tab| {
                let capture = |tab: &tabs::DatabaseTab<TabState>| {
                    if tab.state.structure.visible() || tab.state.shown_plan().is_some() {
                        return None;
                    }
                    let output = tab.state.rows_output()?;
                    let title = match (&tab.state.sql, &tab.state.results) {
                        (Some(sql), Some(results)) => results.active_title(sql.number),
                        _ => output.title.clone(),
                    };
                    Some(Snapshot { title, preview: output.snapshot.preview.clone() })
                };
                let source = capture(tab)?;
                let mut others = Vec::new();
                if let (Some(sql), Some(results)) = (&tab.state.sql, &tab.state.results) {
                    others.extend(results.other_results(sql.number).map(|(title, grid)| Snapshot { title, preview: grid.output.snapshot.preview.clone() }));
                }
                others.extend(self.tabs.tabs().iter().filter(|other| tab.id != other.id).filter_map(capture));
                Some((source, others))
            })
        };
        let Some((snapshot, other)) = sources else { return };
        let origin = self.toolbar_focus[ToolbarAction::AnalyzeResult as usize].clone();
        let analysis = Analysis::new(snapshot, other, origin, cx);
        window.focus(&analysis.controls[1]);
        self.result_analysis = Some(analysis);
        cx.notify();
    }

    fn close_result_analysis(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(analysis) = self.result_analysis.take() {
            window.focus(&analysis.origin);
            cx.notify();
        }
    }

    fn set_result_comparison(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(analysis) = &mut self.result_analysis {
            analysis.comparison = Some(index);
            analysis.selecting = false;
            window.focus(&analysis.controls[0]);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_group_prefers_complete_categories_and_keeps_the_first_tie() {
        let mut preview = Preview {
            columns: ["id", "constant", "clipped", "region", "status", "flag"].map(String::from).into(),
            rows: (0..6)
                .map(|id| {
                    vec![
                        Cell::Integer(id),
                        Cell::Null,
                        Cell::Text { value: (id % 2).to_string(), complete: id != 5 },
                        Cell::Integer(id % 3),
                        Cell::Integer(id % 2),
                        Cell::Integer(id % 2),
                    ]
                })
                .collect(),
            more_rows: true,
            hidden_columns: 0,
        };
        assert_eq!(initial_group(&preview), 4);
        preview.columns.truncate(4);
        assert_eq!(initial_group(&preview), 3);
        preview.columns.truncate(3);
        assert_eq!(initial_group(&preview), 0);
        preview.rows.clear();
        assert_eq!(initial_group(&preview), 0);
    }

    #[test]
    fn initial_group_uses_exact_types_and_limits_the_number_of_bars() {
        let mut preview = Preview {
            columns: vec!["id".into(), "value".into()],
            rows: (0..=MAX_BARS).map(|id| vec![Cell::Integer(id as i64), Cell::Integer(id as i64)]).collect(),
            more_rows: false,
            hidden_columns: 0,
        };
        preview.rows[MAX_BARS][1] = Cell::Integer(0);
        assert_eq!(initial_group(&preview), 1);
        preview.rows.push(vec![Cell::Integer(-1), Cell::Text { value: "0".into(), complete: true }]);
        assert_eq!(initial_group(&preview), 0);
    }
}
