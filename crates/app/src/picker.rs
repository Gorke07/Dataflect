//! QuickPick: floating list at the top, filtered as you type. Holds several sources;
//! the query prefix picks the active one ("" files, ">" commands,
//! ":" line). The theme picker uses a single source.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, BoxShadow, Context, EntityInputHandler, EventEmitter, FocusHandle, Focusable, FontWeight, HighlightStyle, MouseButton, Pixels, Point, ScrollStrategy,
    SharedString, StyledText, UTF16Selection, UniformListScrollHandle, Window, actions, canvas, div, point, prelude::*, px, uniform_list,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::fuzzy;
#[path = "picker_dirs.rs"]
mod dirs;
use crate::ui::{c, ca, layout, palette, text};

#[cfg(test)]
#[path = "picker_tests.rs"]
mod tests;

actions!(
    picker,
    [
        PickPrev,
        PickNext,
        PickConfirm,
        PickDismiss,
        PickBackspace,
        PickDelete,
        PickLeft,
        PickRight,
        PickHome,
        PickEnd,
        PickSelectLeft,
        PickSelectRight,
        PickSelectHome,
        PickSelectEnd,
        PickSelectAll,
        PickPaste,
        PickCopy,
        PickCut
    ]
);

#[derive(Clone, Copy)]
enum QueryMove {
    Left,
    Right,
    Home,
    End,
}

#[derive(Clone)]
pub struct PickItem {
    pub label: SharedString,
    pub detail: Option<SharedString>,
    /// Shortcut ("⌘K ⌘T"): shown as key chips on the right of the row.
    pub keys: Option<SharedString>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Name,
    Path,
    Text,
}

pub enum Source {
    /// Short list (commands, themes): `fuzzy::score`.
    List { prefix: &'static str, items: Vec<PickItem> },
    /// Relative file paths: nucleo, path-aware. The list arrives in the background.
    Paths { prefix: &'static str, paths: Arc<Vec<String>>, folded: Arc<Vec<String>>, loading: bool, truncated: bool },
    /// Line number (at most `max`; 0 = no open editor).
    Line { prefix: &'static str, max: usize },
    /// A name, path or free text input. `verb`: "Create file" → `Create file “name”`.
    Input { verb: &'static str, kind: InputKind },
    /// Hidden input (password): masked on screen, may be submitted empty.
    Secret { verb: &'static str },
    /// Results come from outside (the language server's symbols): `PickerEvent::Query` fires on every
    /// query change, results arrive via `set_remote`. Order is kept,
    /// results of the old query are also filtered locally. `status`: row shown while the list is empty.
    Remote { prefix: &'static str, items: Vec<PickItem>, status: SharedString },
    /// Folder path input (remote "Open Folder"): the query is the path itself; the first row opens
    /// the typed path (`Pick::Input`), below it the subfolders from outside (not filtered locally, the caller
    /// already filtered by the typed prefix). `PickerEvent::Query(path)` on every query change.
    Dirs { items: Vec<PickItem>, status: SharedString },
}

impl Source {
    pub fn paths(prefix: &'static str) -> Self {
        Source::Paths { prefix, paths: Arc::default(), folded: Arc::default(), loading: true, truncated: false }
    }

    fn prefix(&self) -> &'static str {
        match self {
            Source::List { prefix, .. } | Source::Paths { prefix, .. } | Source::Line { prefix, .. } | Source::Remote { prefix, .. } => prefix,
            Source::Input { .. } | Source::Secret { .. } | Source::Dirs { .. } => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Item {
        source: usize,
        index: usize,
    },
    /// Line (1-based) and optional column ("12:5").
    Line(usize, Option<usize>),
    /// Input confirmed; read the text with `Picker::query`.
    Input,
    /// The `n`th of the folder input's recent folders (`DirRecents`).
    Recent(usize),
}

/// A folder input's recent folders (*Recent on <host>*), shown above the folders of the path while the path is still `query`,
/// the one the picker started with: typing anything hides them.
pub struct DirRecents {
    pub query: String,
    /// The heading over them, and the one over the folders of the path under them.
    pub title: SharedString,
    pub list_title: SharedString,
    pub items: Vec<RecentDir>,
}

pub struct RecentDir {
    pub item: PickItem,
    /// Dim word at the right ("open": picking it shows the project that has it).
    pub tag: Option<SharedString>,
}

pub enum PickerEvent {
    /// Selection changed (live preview).
    Preview(Pick),
    Confirm(Pick),
    /// The confirmed checked items in original list order.
    ConfirmMany(Vec<usize>),
    Dismiss,
    /// Active source is `Remote` and the query changed (prefix stripped, trimmed).
    Query(String),
    /// Tab in a folder input (`Source::Dirs`): complete the typed path with the row under the cursor.
    Complete(Pick),
    PinDirectory(String, bool),
}

/// What the accessibility tree (a11y.rs) shows of a picker.
#[derive(Clone, PartialEq, Debug)]
pub struct PickerA11y {
    pub placeholder: String,
    pub message: Option<String>,
    /// The query, masked for a secret.
    pub query: String,
    /// (label, detail) of the first rows.
    pub rows: Vec<(String, Option<String>)>,
    /// Checked state of the same rows, for a multiple-selection picker.
    pub checked: Option<Vec<bool>>,
    pub rows_total: usize,
    pub selected: Option<usize>,
    /// Shown instead of rows when there are none.
    pub empty: Option<String>,
    /// Where the picker, its query box, its list and each of the first rows were painted (physical pixels).
    pub bounds: Option<accesskit::Rect>,
    pub input: Option<accesskit::Rect>,
    pub list: Option<accesskit::Rect>,
    pub frames: Vec<Option<accesskit::Rect>>,
    pub apply: Option<accesskit::Rect>,
    /// Which of `rows` are section headings (read as labels, not choices).
    pub headings: Vec<usize>,
}

/// A part of the picker whose painted bounds the accessibility tree reports.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum PickFrame {
    Picker,
    Input,
    List,
    Row(usize),
    Apply,
}

struct Row {
    pick: Option<Pick>,
    label: SharedString,
    detail: Option<SharedString>,
    /// Character indices to highlight in the label.
    hits: Vec<usize>,
    /// File row: file icon before the name.
    file: bool,
    keys: Option<SharedString>,
    /// A section's title (`DirRecents`): dim, never under the cursor, skipped by the arrows.
    heading: bool,
    /// Dim word at the right of the row ("open").
    tag: Option<SharedString>,
}

impl Row {
    fn heading(label: SharedString) -> Self {
        Row { pick: None, label, detail: None, hits: Vec::new(), file: false, keys: None, heading: true, tag: None }
    }
}

struct PinnedItems {
    source: usize,
    count: usize,
    no_matches: SharedString,
}

pub struct Picker {
    sources: Vec<Source>,
    /// Description above the query box (e.g. ssh's prompt).
    message: Option<SharedString>,
    query_message: Option<SharedString>,
    stacked_details: bool,
    action_groups: Option<[usize; 4]>,
    /// Extra search text per source (in item order): checked if the label doesn't match (e.g. the English name of a translated command).
    aliases: std::collections::HashMap<usize, Vec<SharedString>>,
    /// Leading actions in one list source that stay available while searching.
    pinned_items: Option<PinnedItems>,
    dir_recents: Option<DirRecents>,
    browser: Option<Box<dirs::Browser>>,
    catalog_lookup: Option<SharedString>,
    query_revision: u64,
    placeholder: SharedString,
    query: String,
    /// UTF-8 boundaries. `anchor` stays fixed while Shift extends the query selection.
    cursor: usize,
    anchor: Option<usize>,
    marked: Option<Range<usize>>,
    rows: Vec<Row>,
    selected: usize,
    /// Some for an opt-in static list. Indices refer to the original source, not the filtered rows.
    checked: Option<BTreeSet<usize>>,
    matcher: Matcher,
    /// Number of recently opened files at the head of the file list (ranked first).
    recent: usize,
    /// With several folders open: the first folder's name, so its files are found as `folder/path` like the others'.
    first_folder: Option<String>,
    /// ":line(:column)" in the query (jump there when a file is picked).
    goto: Option<(usize, Option<usize>)>,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    /// Where its parts were painted in the last frame (accessibility).
    painted: crate::painted::WindowBounds<PickFrame>,
}

impl EventEmitter<PickerEvent> for Picker {}

impl Focusable for Picker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

const MAX_ROWS: usize = 12;
const MAX_PATH_RESULTS: usize = 200;
const ROW_H: f32 = 24.;
const STACKED_ROW_H: f32 = 44.;
const MANY_HELP: &str = crate::i18n::tr("Click or Tab to toggle · Enter to apply");

impl Picker {
    pub fn new(sources: Vec<Source>, placeholder: &str, query: &str, initial: Option<Pick>, cx: &mut Context<Self>) -> Self {
        let mut p = Picker {
            sources,
            message: None,
            query_message: None,
            stacked_details: false,
            action_groups: None,
            aliases: std::collections::HashMap::new(),
            pinned_items: None,
            dir_recents: None,
            browser: None,
            catalog_lookup: None,
            query_revision: 0,
            placeholder: placeholder.to_string().into(),
            query: query.to_string(),
            cursor: query.len(),
            anchor: None,
            marked: None,
            rows: Vec::new(),
            selected: 0,
            checked: None,
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            recent: 0,
            first_folder: None,
            goto: None,
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            painted: Default::default(),
        };
        p.anchor = (!p.query.is_empty() && p.sources.iter().any(|s| matches!(s, Source::Input { .. }))).then_some(0);
        p.refilter();
        if let Some(initial) = initial {
            p.selected = p.rows.iter().position(|r| r.pick == Some(initial)).unwrap_or(0);
        }
        p.scroll.scroll_to_item(p.selected, ScrollStrategy::Center);
        p
    }

    pub fn with_message(mut self, message: impl Into<SharedString>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Replace the message under the input, e.g. to say why the typed value was not accepted.
    pub fn set_message(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.message = Some(message.into());
        cx.notify();
    }

    /// Recent folders above a folder input's list, the cursor on the first of them (`DirRecents`).
    pub fn with_dir_recents(mut self, recents: DirRecents) -> Self {
        self.dir_recents = Some(recents);
        self.refilter();
        self
    }

    /// Present related actions as a compact menu with keyboard typeahead.
    pub(crate) fn with_action_menu(mut self, groups: [usize; 4]) -> Self {
        self.action_groups = Some(groups);
        self
    }

    pub(crate) fn is_action_menu(&self) -> bool {
        self.action_groups.is_some()
    }

    /// Use a second line for status or metadata that needs the row's full width.
    pub fn with_stacked_details(mut self) -> Self {
        self.stacked_details = true;
        self
    }

    /// Enable multiple selection for a picker with one static list.
    pub fn with_many_selection(mut self, initial: impl IntoIterator<Item = usize>) -> Self {
        if let [Source::List { items, .. }] = self.sources.as_slice() {
            self.checked = Some(initial.into_iter().filter(|&index| index < items.len()).collect());
        }
        self
    }

    /// Extra search text for the items in `source` (`aliases[i]` = alias of item i); only the label gets highlighted.
    pub fn with_aliases(mut self, source: usize, aliases: Vec<SharedString>) -> Self {
        self.aliases.insert(source, aliases);
        self.refilter();
        self
    }

    /// Offer a catalog lookup alongside the matches in a partial object list.
    pub fn with_catalog_lookup(mut self, label: &str) -> Self {
        self.catalog_lookup = Some(label.to_owned().into());
        self
    }

    pub fn set_query_message(&mut self, message: &str, cx: &mut Context<Self>) {
        self.query_message = Some(message.to_owned().into());
        cx.notify();
    }

    /// Keep the first `count` items of a list source above its filtered matches.
    pub fn with_pinned_items(mut self, source: usize, count: usize, no_matches: &str) -> Self {
        let initial = if self.query.is_empty() { self.rows.get(self.selected).and_then(|row| row.pick) } else { None };
        self.pinned_items = Some(PinnedItems { source, count, no_matches: no_matches.to_owned().into() });
        self.refilter();
        if let Some(initial) = initial.and_then(|pick| self.rows.iter().position(|row| row.pick == Some(pick))) {
            self.selected = initial;
        }
        self.scroll.scroll_to_item(self.selected, ScrollStrategy::Center);
        self
    }

    /// Original item indices for this source in the displayed order, including scrolled rows.
    pub fn visible_items(&self, source: usize) -> impl Iterator<Item = usize> + '_ {
        self.rows.iter().filter_map(move |row| match row.pick {
            Some(Pick::Item { source: row_source, index }) if row_source == source => Some(index),
            _ => None,
        })
    }

    fn masked(&self) -> bool {
        self.sources.iter().any(|s| matches!(s, Source::Secret { .. }))
    }

    /// File list arrived (or was refreshed).
    pub fn set_paths(&mut self, source: usize, new_paths: Vec<String>, was_truncated: bool, cx: &mut Context<Self>) {
        if let Some(Source::Paths { paths, folded, loading, truncated, .. }) = self.sources.get_mut(source) {
            // An extra folder's files are `folder › path`; they are searched as `folder / path`, so `folder/path` (as
            // typed) finds them. The separator keeps its length, so the highlighted positions stay where they are.
            // The first folder's files are searched as `first / path` when there are several folders.
            let first = self.first_folder.as_ref().map(|f| format!("{f} / "));
            let searched = |p: &String| match (&first, p.contains(crate::workbench::ROOT_SEP)) {
                (_, true) => p.replacen(crate::workbench::ROOT_SEP, " / ", 1),
                (Some(first), false) => format!("{first}{p}"),
                (None, false) => p.clone(),
            };
            *folded = Arc::new(new_paths.iter().map(|p| searched(p).chars().map(fuzzy::fold).collect()).collect());
            *paths = Arc::new(new_paths);
            *loading = false;
            *truncated = was_truncated;
            self.refilter();
            cx.notify();
        }
    }

    /// Results from outside (and the status row shown when empty).
    pub fn set_remote(&mut self, source: usize, new_items: Vec<PickItem>, new_status: impl Into<SharedString>, cx: &mut Context<Self>) {
        if let Some(Source::Remote { items, status, .. }) = self.sources.get_mut(source) {
            *items = new_items;
            *status = new_status.into();
            self.refilter();
            cx.notify();
        }
    }

    /// Subfolder list for the folder input (and the status shown when empty). While the last part of the typed path is a
    /// partial name (`partial`, as the caller split the path) that folders match, the first match is under the cursor (Enter
    /// opens it, Tab completes it), not the literal partial path.
    pub fn set_dirs(&mut self, new_items: Vec<PickItem>, new_status: impl Into<SharedString>, partial: bool, cx: &mut Context<Self>) {
        let keep = self.selected;
        let partial = partial && !new_items.is_empty();
        if let Some(Source::Dirs { items, status }) = self.sources.first_mut() {
            *items = new_items;
            *status = new_status.into();
            self.refilter();
            self.selected =
                if partial && self.checked.is_none() { 1.min(self.rows.len().saturating_sub(1)) } else { keep.min(self.rows.len().saturating_sub(1)) };
            self.skip_heading(true);
            cx.notify();
        }
    }

    /// The row under the cursor.
    #[cfg(test)]
    pub fn selected_for_test(&self) -> usize {
        self.selected
    }

    /// Tab in a folder input: the row under the cursor completes the typed path (`PickerEvent::Complete`).
    fn complete_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key != "tab" || modifiers.control || modifiers.alt || modifiers.platform || modifiers.function || modifiers.shift {
            return;
        }
        // A recent folder is not completed into the path: Tab is for the folders of the path.
        if let Some(pick) = self.rows.get(self.selected).and_then(|r| r.pick).filter(|pick| !matches!(pick, Pick::Recent(_))) {
            cx.emit(PickerEvent::Complete(pick));
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    /// The program changes the query (descending into a folder, completion); a `Query` event goes out.
    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        self.marked = None;
        self.cursor = self.query.len();
        self.anchor = None;
        self.query_changed(cx);
    }

    /// Query of the active source if it is `Remote`.
    fn remote_query(&self) -> Option<String> {
        let si = self.active_source()?;
        match &self.sources[si] {
            Source::Dirs { .. } => Some(self.query.clone()),
            Source::Remote { prefix, .. } => Some(self.query[prefix.len()..].trim().to_string()),
            _ => None,
        }
    }

    /// The first `n` of the file list are the recently opened ones.
    pub fn set_recent(&mut self, n: usize) {
        self.recent = n;
    }

    /// Several folders are open and `name` is the first one's (call before `set_paths`).
    pub fn set_first_folder(&mut self, name: Option<String>) {
        self.first_folder = name;
    }

    /// ":line(:column)" in the query.
    pub fn goto(&self) -> Option<(usize, Option<usize>)> {
        self.goto
    }

    /// Labels of the visible rows (for tests).
    #[cfg(test)]
    pub fn labels(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.label.to_string()).collect()
    }

    #[cfg(test)]
    pub fn details(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.detail.as_ref().map_or(String::new(), |d| d.to_string())).collect()
    }

    pub fn query_revision(&self) -> u64 {
        self.query_revision
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// The query as the screen shows it: dots for a secret.
    pub fn shown_query(&self) -> String {
        if self.masked() { "•".repeat(self.query.chars().count()) } else { self.query.clone() }
    }

    /// For the accessibility tree (a11y.rs): at most `limit` rows, with where they were painted in `window`.
    pub fn a11y_view(&self, limit: usize, window: &Window) -> PickerA11y {
        let frame = |k: PickFrame| self.painted.physical(&k, window);
        PickerA11y {
            bounds: frame(PickFrame::Picker),
            input: frame(PickFrame::Input),
            list: frame(PickFrame::List),
            apply: frame(PickFrame::Apply),
            frames: (0..self.rows.len().min(limit)).map(|i| frame(PickFrame::Row(i))).collect(),
            placeholder: self.placeholder.to_string(),
            message: match (self.query_message.as_ref().or(self.message.as_ref()), self.checked.is_some()) {
                (Some(message), true) => Some(format!("{message}. {}", crate::i18n::t(MANY_HELP))),
                (None, true) => Some(crate::i18n::t(MANY_HELP).into()),
                (message, false) => message.as_ref().map(ToString::to_string),
            },
            query: self.shown_query(),
            rows: self.rows.iter().take(limit).map(|r| (r.label.to_string(), Self::detail_read(r))).collect(),
            headings: self.rows.iter().take(limit).enumerate().filter(|(_, r)| r.heading).map(|(i, _)| i).collect(),
            checked: self.checked.as_ref().map(|_| self.rows.iter().take(limit).map(|row| self.is_checked(row.pick).unwrap_or(false)).collect()),
            rows_total: self.rows.len(),
            selected: (!self.rows.is_empty()).then_some(self.selected),
            empty: self.rows.is_empty().then(|| self.empty_message().to_string()),
        }
    }

    /// A row's detail as assistive technology reads it: with its tag.
    fn detail_read(row: &Row) -> Option<String> {
        match (&row.detail, &row.tag) {
            (Some(detail), Some(tag)) => Some(format!("{detail} · {tag}")),
            (detail, tag) => detail.as_ref().or(tag.as_ref()).map(ToString::to_string),
        }
    }

    /// Accessibility action: select row `ix`, and pick it if `confirm`.
    pub fn a11y_choose(&mut self, ix: usize, confirm: bool, cx: &mut Context<Self>) {
        if ix >= self.rows.len() || self.rows[ix].heading {
            return;
        }
        self.select(ix, cx);
        if confirm {
            self.activate_row(ix, cx);
        }
    }

    /// Accessibility action for the multiple-selection Apply button.
    pub fn a11y_apply(&self, cx: &mut Context<Self>) {
        self.apply_checked(cx);
    }

    /// Path from the file source (after Confirm).
    pub fn path_at(&self, source: usize, index: usize) -> Option<String> {
        match self.sources.get(source)? {
            Source::Paths { paths, .. } => paths.get(index).cloned(),
            _ => None,
        }
    }

    /// Source whose prefix is the longest match for the query.
    fn active_source(&self) -> Option<usize> {
        self.sources.iter().enumerate().filter(|(_, s)| self.query.starts_with(s.prefix())).max_by_key(|(_, s)| s.prefix().len()).map(|(i, _)| i)
    }

    fn refilter(&mut self) {
        self.refilter_rows();
        self.skip_heading(true);
    }

    /// Off a heading: to the next row that is not one (`forward`), else the one before.
    fn skip_heading(&mut self, forward: bool) {
        let n = self.rows.len();
        for _ in 0..n {
            if !self.rows.get(self.selected).is_some_and(|r| r.heading) {
                return;
            }
            self.selected = if forward { (self.selected + 1) % n } else { (self.selected + n - 1) % n };
        }
    }

    fn refilter_rows(&mut self) {
        self.rows.clear();
        self.selected = 0;
        let Some(si) = self.active_source() else { return };
        let q = self.query[self.sources[si].prefix().len()..].trim().to_string();
        match &self.sources[si] {
            Source::List { items, .. } => {
                let alias = self.aliases.get(&si);
                let pin = self.pinned_items.as_ref().filter(|pin| pin.source == si);
                let pinned = pin.map_or(0, |pin| pin.count.min(items.len()));
                let mut scored: Vec<(i32, usize, Vec<usize>)> = items
                    .iter()
                    .enumerate()
                    .skip(pinned)
                    .filter_map(|(i, it)| match fuzzy::score(&q, &it.label) {
                        Some((s, hits)) => Some((s, i, hits)),
                        None => alias.and_then(|a| a.get(i)).and_then(|a| fuzzy::score(&q, a)).map(|(s, _)| (s, i, Vec::new())),
                    })
                    .collect();
                if !q.is_empty() {
                    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
                }
                self.rows = (0..pinned)
                    .map(|i| (0, i, Vec::new()))
                    .chain(scored)
                    .map(|(_, i, hits)| Row {
                        pick: Some(Pick::Item { source: si, index: i }),
                        label: items[i].label.clone(),
                        detail: items[i].detail.clone(),
                        hits,
                        file: false,
                        keys: items[i].keys.clone(),
                        heading: false,
                        tag: None,
                    })
                    .collect();
                if let Some(label) = &self.catalog_lookup
                    && !q.is_empty()
                    && !items.iter().any(|item| item.label.as_ref() == q)
                {
                    self.rows.insert(
                        0,
                        Row {
                            pick: Some(Pick::Input),
                            label: label.clone(),
                            detail: Some(q.clone().into()),
                            hits: Vec::new(),
                            file: false,
                            keys: None,
                            heading: false,
                            tag: None,
                        },
                    );
                }
                if !q.is_empty()
                    && let Some(pin) = pin
                {
                    self.selected = pinned;
                    if self.rows.len() == pinned {
                        self.rows.push(Row {
                            pick: None,
                            label: pin.no_matches.clone(),
                            detail: None,
                            hits: Vec::new(),
                            file: false,
                            keys: None,
                            heading: false,
                            tag: None,
                        });
                    }
                }
            }
            Source::Paths { paths, folded, .. } => {
                let (paths, folded) = (paths.clone(), folded.clone());
                // "lib.rs:12" or "lib.rs:12:5": open the file, go to that position.
                let (q, goto) = match q.rsplit_once(':').filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())) {
                    Some((head, tail)) => match head.rsplit_once(':').filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())) {
                        Some((file, line)) => (file.to_string(), Some((line.parse().unwrap_or(1), tail.parse().ok()))),
                        None => (head.to_string(), Some((tail.parse().unwrap_or(1), None))),
                    },
                    None => (q.clone(), None),
                };
                self.goto = goto;
                let recent = self.recent;
                let picks: Vec<(usize, Vec<usize>)> = if q.is_empty() {
                    (0..paths.len().min(MAX_PATH_RESULTS)).map(|i| (i, Vec::new())).collect()
                } else {
                    let folded_q: String = q.chars().map(fuzzy::fold).collect();
                    let pattern = Pattern::parse(&folded_q, CaseMatching::Ignore, Normalization::Smart);
                    let mut buf = Vec::new();
                    // Score only first (fast), then highlight positions for the best ones.
                    let mut scored: Vec<(u32, usize)> =
                        folded.iter().enumerate().filter_map(|(i, f)| pattern.score(Utf32Str::new(f, &mut buf), &mut self.matcher).map(|s| (s, i))).collect();
                    // Matching recents first (like VS Code), then score, then shorter path.
                    scored.sort_unstable_by(|a, b| (b.1 < recent).cmp(&(a.1 < recent)).then(b.0.cmp(&a.0)).then(paths[a.1].len().cmp(&paths[b.1].len())));
                    scored.truncate(MAX_PATH_RESULTS);
                    scored
                        .into_iter()
                        .map(|(_, i)| {
                            let mut idx = Vec::new();
                            pattern.indices(Utf32Str::new(&folded[i], &mut buf), &mut self.matcher, &mut idx);
                            idx.sort_unstable();
                            idx.dedup();
                            (i, idx.into_iter().map(|x| x as usize).collect())
                        })
                        .collect()
                };
                self.rows = picks
                    .into_iter()
                    .map(|(i, hits)| {
                        let path = &paths[i];
                        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
                        // Highlight spans the whole searched text (with the first folder's name in front, if added);
                        // the label is only the file name.
                        let name_start = folded[i].chars().count() - name.chars().count();
                        Row {
                            pick: Some(Pick::Item { source: si, index: i }),
                            label: name.to_string().into(),
                            detail: (!dir.is_empty()).then(|| dir.to_string().into()),
                            hits: hits.into_iter().filter(|&h| h >= name_start).map(|h| h - name_start).collect(),
                            file: true,
                            keys: None,
                            heading: false,
                            tag: None,
                        }
                    })
                    .collect();
            }
            Source::Remote { items, status, .. } => {
                self.rows = items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, it)| {
                        let (_, hits) = fuzzy::score(&q, &it.label)?;
                        Some(Row {
                            pick: Some(Pick::Item { source: si, index: i }),
                            label: it.label.clone(),
                            detail: it.detail.clone(),
                            hits,
                            file: false,
                            keys: None,
                            heading: false,
                            tag: None,
                        })
                    })
                    .collect();
                if self.rows.is_empty() {
                    self.rows.push(Row {
                        pick: None,
                        label: status.clone(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    });
                }
            }
            Source::Dirs { items, status } => {
                let path = self.query.trim();
                let recents = self.dir_recents.as_ref().filter(|r| self.checked.is_none() && r.query == self.query && !r.items.is_empty());
                if let Some(recents) = recents {
                    self.rows.push(Row::heading(recents.title.clone()));
                    self.rows.extend(recents.items.iter().enumerate().map(|(i, r)| Row {
                        pick: Some(Pick::Recent(i)),
                        label: r.item.label.clone(),
                        detail: r.item.detail.clone(),
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: r.tag.clone(),
                    }));
                    self.rows.push(Row::heading(recents.list_title.clone()));
                }
                if self.checked.is_none() && !path.is_empty() {
                    self.rows.push(Row {
                        pick: Some(Pick::Input),
                        label: crate::i18n::tf("Open “{}”", &[&path]).into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    });
                }
                for (i, it) in items.iter().enumerate() {
                    self.rows.push(Row {
                        pick: Some(Pick::Item { source: si, index: i }),
                        label: it.label.clone(),
                        detail: it.detail.clone(),
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    });
                }
                if items.is_empty() {
                    self.rows.push(Row {
                        pick: None,
                        label: status.clone(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    });
                }
            }
            Source::Secret { verb } => {
                self.rows.push(Row {
                    pick: Some(Pick::Input),
                    label: (*verb).into(),
                    detail: None,
                    hits: Vec::new(),
                    file: false,
                    keys: None,
                    heading: false,
                    tag: None,
                });
            }
            Source::Input { verb, kind: InputKind::Text } => {
                let label = if self.query.is_empty() { (*verb).into() } else { format!("{verb} “{}”", self.query).into() };
                self.rows.push(Row { pick: Some(Pick::Input), label, detail: None, hits: Vec::new(), file: false, keys: None, heading: false, tag: None });
            }
            Source::Input { verb, kind } => {
                let path = *kind == InputKind::Path;
                let name = self.query.trim();
                let bad_path = path && (name.ends_with('/') || name.split('/').any(|p| p == "." || p == ".."));
                self.rows.push(if name.is_empty() {
                    Row {
                        pick: None,
                        label: crate::i18n::t("Type a name").into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    }
                } else if bad_path {
                    Row {
                        pick: None,
                        label: crate::i18n::t("Paths can't end with / or contain . or .. parts").into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    }
                } else if !path && (name.contains('/') || name == "." || name == "..") {
                    Row {
                        pick: None,
                        label: crate::i18n::t("Names can't contain / or be . or ..").into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    }
                } else {
                    Row {
                        pick: Some(Pick::Input),
                        label: format!("{verb} “{name}”").into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    }
                });
            }
            Source::Line { max, .. } => {
                let max = *max;
                let (line, col) = parse_position(&q);
                self.rows.push(match (max, line) {
                    (0, _) => Row {
                        pick: None,
                        label: crate::i18n::t("Open a file first").into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    },
                    (_, Some(n)) if n >= 1 => Row {
                        pick: Some(Pick::Line(n.min(max), col)),
                        label: match col {
                            Some(c) => crate::i18n::tf("Go to line {0}, column {1}", &[&n.min(max), &c]),
                            None => crate::i18n::tf("Go to line {}", &[&n.min(max)]),
                        }
                        .into(),
                        detail: Some(crate::i18n::tf("of {}", &[&max]).into()),
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    },
                    _ => Row {
                        pick: None,
                        label: crate::i18n::tf("Type a line number between 1 and {}", &[&max]).into(),
                        detail: None,
                        hits: Vec::new(),
                        file: false,
                        keys: None,
                        heading: false,
                        tag: None,
                    },
                });
            }
        }
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = ix.min(self.rows.len() - 1);
        // The heading right above the row stays in sight with it.
        let above = self.selected.checked_sub(1).filter(|&i| self.rows[i].heading).unwrap_or(self.selected);
        self.scroll.scroll_to_item(above, ScrollStrategy::Top);
        if let Some(pick) = self.rows[self.selected].pick {
            cx.emit(PickerEvent::Preview(pick));
        }
        cx.notify();
    }

    fn query_changed(&mut self, cx: &mut Context<Self>) {
        self.query_revision = self.query_revision.wrapping_add(1);
        self.query_message = None;
        self.refilter();
        if let Some(q) = self.remote_query() {
            cx.emit(PickerEvent::Query(q));
        }
        if let Some(pick) = self.rows.get(self.selected).and_then(|r| r.pick) {
            cx.emit(PickerEvent::Preview(pick));
        }
        cx.notify();
    }

    fn prev(&mut self, _: &PickPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.step(false, cx);
    }

    fn next(&mut self, _: &PickNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step(true, cx);
    }

    /// The next or previous row, past the headings.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let n = self.rows.len().max(1);
        self.selected = if forward { (self.selected + 1) % n } else { (self.selected + n - 1) % n };
        self.skip_heading(forward);
        self.select(self.selected, cx);
    }

    fn confirm(&mut self, _: &PickConfirm, _: &mut Window, cx: &mut Context<Self>) {
        if self.checked.is_some() {
            self.apply_checked(cx);
        } else {
            self.activate_row(self.selected, cx);
        }
    }

    fn apply_checked(&self, cx: &mut Context<Self>) {
        if let Some(checked) = &self.checked {
            cx.emit(PickerEvent::ConfirmMany(checked.iter().copied().collect()));
        }
    }

    fn is_checked(&self, pick: Option<Pick>) -> Option<bool> {
        let Some(Pick::Item { source: 0, index }) = pick else { return None };
        self.checked.as_ref().map(|checked| checked.contains(&index))
    }

    fn activate_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(pick) = self.rows.get(row).and_then(|row| row.pick) else { return };
        if let Some(checked) = &mut self.checked {
            if let Pick::Item { source: 0, index } = pick {
                if !checked.remove(&index) {
                    checked.insert(index);
                }
                cx.notify();
            }
        } else {
            cx.emit(PickerEvent::Confirm(pick));
        }
    }

    fn toggle_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key != "tab" || modifiers.control || modifiers.alt || modifiers.platform || modifiers.function || modifiers.shift {
            return;
        }
        if !event.is_held {
            self.activate_row(self.selected, cx);
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    fn dismiss(&mut self, _: &PickDismiss, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(PickerEvent::Dismiss);
    }

    fn query_selection(&self) -> Range<usize> {
        let anchor = self.anchor.unwrap_or(self.cursor);
        anchor.min(self.cursor)..anchor.max(self.cursor)
    }

    fn prev_char(&self) -> usize {
        self.query[..self.cursor].char_indices().next_back().map_or(0, |(at, _)| at)
    }

    fn next_char(&self) -> usize {
        self.query[self.cursor..].chars().next().map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    fn move_query(&mut self, direction: QueryMove, extend: bool, cx: &mut Context<Self>) {
        let selection = self.query_selection();
        let at = match direction {
            QueryMove::Left if !extend && !selection.is_empty() => selection.start,
            QueryMove::Right if !extend && !selection.is_empty() => selection.end,
            QueryMove::Left => self.prev_char(),
            QueryMove::Right => self.next_char(),
            QueryMove::Home => 0,
            QueryMove::End => self.query.len(),
        };
        if extend {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = at;
        self.marked = None;
        // Moving within the query must not change the selected result or emit live preview/query events.
        cx.notify();
    }

    fn edit_query(&mut self, range: Range<usize>, new: &str, cx: &mut Context<Self>) {
        let new = new.replace(['\r', '\n'], "");
        if range.is_empty() && new.is_empty() {
            return;
        }
        self.query.replace_range(range.clone(), &new);
        self.cursor = range.start + new.len();
        self.anchor = None;
        self.marked = None;
        self.query_changed(cx);
    }

    fn backspace(&mut self, _: &PickBackspace, _: &mut Window, cx: &mut Context<Self>) {
        let selection = self.query_selection();
        let range = if selection.is_empty() { self.prev_char()..self.cursor } else { selection };
        self.edit_query(range, "", cx);
    }

    fn delete(&mut self, _: &PickDelete, _: &mut Window, cx: &mut Context<Self>) {
        let selection = self.query_selection();
        let range = if selection.is_empty() { self.cursor..self.next_char() } else { selection };
        self.edit_query(range, "", cx);
    }

    fn select_all(&mut self, _: &PickSelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.cursor = self.query.len();
        self.anchor = (!self.query.is_empty()).then_some(0);
        self.marked = None;
        cx.notify();
    }

    fn paste(&mut self, _: &PickPaste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &PickCopy, _: &mut Window, cx: &mut Context<Self>) {
        let selection = self.query_selection();
        if !selection.is_empty() && !self.masked() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(self.query[selection].to_string()));
        }
    }

    fn cut(&mut self, _: &PickCut, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self.query_selection();
        if !selection.is_empty() && !self.masked() {
            self.copy(&PickCopy, window, cx);
            self.edit_query(selection, "", cx);
        }
    }

    fn byte_of_utf16_in(text: &str, units: usize) -> usize {
        let mut at = 0;
        for (byte, ch) in text.char_indices() {
            if at + ch.len_utf16() > units {
                return byte;
            }
            at += ch.len_utf16();
        }
        text.len()
    }

    fn byte_of_utf16(&self, units: usize) -> usize {
        Self::byte_of_utf16_in(&self.query, units)
    }

    fn utf16_of(&self, byte: usize) -> usize {
        self.query[..byte].encode_utf16().count()
    }

    fn query_range(&self, range: Range<usize>) -> Range<usize> {
        self.byte_of_utf16(range.start.min(range.end))..self.byte_of_utf16(range.start.max(range.end))
    }

    fn shown_part(&self, range: Range<usize>) -> String {
        let text = &self.query[range];
        if self.masked() { "•".repeat(text.chars().count()) } else { text.to_string() }
    }

    fn empty_message(&self) -> &'static str {
        match self.active_source().map(|i| &self.sources[i]) {
            Some(Source::Paths { loading: true, .. }) => crate::i18n::t("Indexing files…"),
            Some(Source::Paths { paths, .. }) if paths.is_empty() => crate::i18n::t("No files in this folder"),
            _ => crate::i18n::t("No matches"),
        }
    }

    fn footer(&self) -> Option<&'static str> {
        match self.active_source().map(|i| &self.sources[i]) {
            Some(Source::Paths { truncated: true, .. }) => Some(crate::i18n::t("Showing the first 100,000 files of a very large folder")),
            _ => None,
        }
    }
}

/// UTF-16 is used at the platform/IME boundary; query state stays on valid UTF-8 boundaries.
impl EntityInputHandler for Picker {
    fn text_for_range(&mut self, range: Range<usize>, actual: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let range = self.query_range(range);
        actual.replace(self.utf16_of(range.start)..self.utf16_of(range.end));
        Some(self.query[range].to_string())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let range = self.query_selection();
        Some(UTF16Selection { range: self.utf16_of(range.start)..self.utf16_of(range.end), reversed: self.anchor.is_some_and(|anchor| self.cursor < anchor) })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| self.utf16_of(range.start)..self.utf16_of(range.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, new: &str, _: &mut Window, cx: &mut Context<Self>) {
        let range = range.map(|range| self.query_range(range)).or(self.marked.clone()).unwrap_or_else(|| self.query_selection());
        self.edit_query(range, new, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range.map(|range| self.query_range(range)).or(self.marked.clone()).unwrap_or_else(|| self.query_selection());
        let start = range.start;
        let new = new.replace(['\r', '\n'], "");
        self.query.replace_range(range, &new);
        self.marked = (!new.is_empty()).then_some(start..start + new.len());
        let selection = selected.map(|range| Self::byte_of_utf16_in(&new, range.start)..Self::byte_of_utf16_in(&new, range.end));
        self.cursor = start + selection.as_ref().map_or(new.len(), |range| range.end);
        self.anchor = selection.filter(|range| !range.is_empty()).map(|range| start + range.start);
        self.query_changed(cx);
    }

    fn bounds_for_range(&mut self, _: Range<usize>, b: gpui::Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<gpui::Bounds<Pixels>> {
        Some(b)
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for Picker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *palette(cx);
        let entity = cx.entity();
        self.painted.begin(window);
        let focus = self.focus_handle.clone();
        let action_menu = self.is_action_menu();
        let max_rows = if self.browser.is_some() {
            ((f32::from(window.viewport_size().height) - 265.) / ROW_H).floor().clamp(2., 12.) as usize
        } else if action_menu {
            ((f32::from(window.viewport_size().height) - 76.) / ROW_H).floor().clamp(1., 14.) as usize
        } else {
            MAX_ROWS
        };
        let rows = self.rows.len().min(max_rows);
        let show_query = !action_menu || !self.query.is_empty();
        let stacked = self.stacked_details;
        let row_height = if stacked { STACKED_ROW_H } else { ROW_H };
        let selected = self.selected;
        let footer = self.footer();
        let many = self.checked.is_some();

        div()
            .key_context("Picker")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::prev))
            .on_action(cx.listener(Self::next))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::dismiss))
            .when(many, |d| d.on_key_down(cx.listener(Self::toggle_key)))
            .when(!many && matches!(self.sources.first(), Some(Source::Dirs { .. })), |d| d.on_key_down(cx.listener(Self::complete_key)))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(|this, _: &PickLeft, _, cx| this.move_query(QueryMove::Left, false, cx)))
            .on_action(cx.listener(|this, _: &PickRight, _, cx| this.move_query(QueryMove::Right, false, cx)))
            .on_action(cx.listener(|this, _: &PickHome, _, cx| this.move_query(QueryMove::Home, false, cx)))
            .on_action(cx.listener(|this, _: &PickEnd, _, cx| this.move_query(QueryMove::End, false, cx)))
            .on_action(cx.listener(|this, _: &PickSelectLeft, _, cx| this.move_query(QueryMove::Left, true, cx)))
            .on_action(cx.listener(|this, _: &PickSelectRight, _, cx| this.move_query(QueryMove::Right, true, cx)))
            .on_action(cx.listener(|this, _: &PickSelectHome, _, cx| this.move_query(QueryMove::Home, true, cx)))
            .on_action(cx.listener(|this, _: &PickSelectEnd, _, cx| this.move_query(QueryMove::End, true, cx)))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .relative()
            .child(self.painted.probe(PickFrame::Picker))
            .w_full()
            .max_w(px(layout::PALETTE_W))
            .flex()
            .flex_col()
            .p(px(if action_menu { 5. } else { theme::SPACE[3] }))
            .gap(px(theme::SPACE[2]))
            .bg(c(p.surface_raised))
            .border_1()
            .border_color(c(p.border))
            .rounded(px(if action_menu { theme::radius::MD } else { theme::radius::LG }))
            .shadow(vec![BoxShadow {
                color: ca(0x000000, if action_menu { 0.24 } else { 0.45 }).into(),
                offset: point(px(0.), px(if action_menu { 4. } else { 6. })),
                blur_radius: px(if action_menu { 14. } else { 20. }),
                spread_radius: px(0.),
            }])
            .text_size(px(text::SM.0))
            .when_some(self.query_message.clone().or_else(|| self.message.clone()), |d, m| {
                d.child(div().px(px(theme::SPACE[2])).text_color(c(p.text)).whitespace_normal().child(m))
            })
            .children(self.directory_bar(&p, cx))
            .when(!show_query, |menu| {
                menu.child(
                    canvas(|_, _, _| {}, {
                        let focus = focus.clone();
                        let entity = entity.clone();
                        move |bounds, _, window, cx| window.handle_input(&focus, gpui::ElementInputHandler::new(bounds, entity), cx)
                    })
                    .absolute()
                    .size_full(),
                )
            })
            .when(show_query, |menu| {
                menu.child(
                    div()
                        .relative()
                        .h(px(32.))
                        .px(px(theme::SPACE[3]))
                        .flex()
                        .items_center()
                        .bg(c(p.bg))
                        .border_1()
                        .border_color(c(p.accent))
                        .rounded(px(theme::radius::SM))
                        .map(|d| {
                            let caret = div().w(px(1.5)).h(px(16.)).bg(c(p.accent));
                            if self.query.is_empty() {
                                // Cursor at the start, placeholder dimmed.
                                d.child(caret).child(div().text_color(c(p.text_muted)).child(self.placeholder.clone()))
                            } else {
                                let selection = self.query_selection();
                                let before = self.shown_part(0..selection.start);
                                let after = self.shown_part(selection.end..self.query.len());
                                let d = d.text_color(c(p.text)).child(before);
                                if selection.is_empty() {
                                    d.child(caret).child(after)
                                } else {
                                    let selected = div().bg(c(p.selection)).child(self.shown_part(selection.clone()));
                                    if self.cursor == selection.start {
                                        d.child(caret).child(selected).child(after)
                                    } else {
                                        d.child(selected).child(caret).child(after)
                                    }
                                }
                            }
                        })
                        .child(self.painted.probe(PickFrame::Input))
                        .child(
                            canvas(
                                |_, _, _| {},
                                move |bounds, _, window, cx| {
                                    window.handle_input(&focus, gpui::ElementInputHandler::new(bounds, entity), cx);
                                },
                            )
                            .absolute()
                            .size_full(),
                        ),
                )
            })
            .child(if self.rows.is_empty() {
                div()
                    .px(px(theme::SPACE[4]))
                    .w_full()
                    .h(px(ROW_H))
                    .flex()
                    .items_center()
                    .text_color(c(p.text_muted))
                    .child(self.empty_message())
                    .into_any_element()
            } else {
                let list = uniform_list(
                    "picker-rows",
                    self.rows.len(),
                    cx.processor(move |this, range: Range<usize>, _window, cx| {
                        range
                            .map(|ix| {
                                let row = &this.rows[ix];
                                if row.heading {
                                    return Self::heading_row(ix, row, row_height, &this.painted, &p).into_any_element();
                                }
                                let highlights = fuzzy::hit_ranges(&row.label, &row.hits).into_iter().map(|r| {
                                    (r, HighlightStyle { color: Some(c(p.accent).into()), font_weight: Some(FontWeight::BOLD), ..Default::default() })
                                });
                                let label = div().overflow_hidden().whitespace_nowrap().child(StyledText::new(row.label.clone()).with_highlights(highlights));
                                let detail = row.detail.clone().map(|detail| {
                                    div().overflow_hidden().whitespace_nowrap().text_size(px(text::XS.0)).text_color(c(p.text_muted)).child(detail)
                                });
                                let item = div()
                                    .id(ix)
                                    .relative()
                                    .child(this.painted.probe(PickFrame::Row(ix)))
                                    .w_full()
                                    .h(px(row_height))
                                    .flex()
                                    .items_center()
                                    .gap(px(theme::SPACE[4]))
                                    .px(px(theme::SPACE[4]))
                                    .rounded(px(theme::radius::SM))
                                    .when(this.query.is_empty() && ix > 0 && this.action_groups.is_some_and(|groups| groups.contains(&ix)), |item| {
                                        item.border_t_1().border_color(c(p.border))
                                    })
                                    .text_color(c(if row.pick.is_some() { p.text } else { p.text_muted }))
                                    .when(ix == selected, |d| d.bg(c(p.surface_active)))
                                    .hover(|d| d.bg(c(p.surface_hover)))
                                    .when_some(this.is_checked(row.pick), |d, checked| {
                                        d.child(
                                            div()
                                                .flex_none()
                                                .size(px(14.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded(px(3.))
                                                .border_1()
                                                .border_color(c(if checked { p.accent } else { p.border }))
                                                .when(checked, |d| d.bg(c(p.accent)).child(crate::ui::icon("check", 11., p.on_accent))),
                                        )
                                    })
                                    .when(this.browser.is_some() && matches!(row.pick, Some(Pick::Item { .. })), |d| {
                                        d.child(crate::ui::icon("folder", 15., p.accent))
                                    })
                                    .when(row.file, |d| d.child(crate::icon_theme::file_icon_el(&row.label, 14., &p)))
                                    .when(matches!(row.pick, Some(Pick::Recent(_))), |d| d.child(crate::ui::icon("history", 14., p.text_muted)));
                                let item = if stacked {
                                    item.child(div().min_w_0().flex_1().flex().flex_col().child(label.truncate()).children(detail.map(gpui::Div::truncate)))
                                } else {
                                    if action_menu {
                                        item.child(label.min_w_0().flex_1().truncate()).children(detail.map(|detail| detail.max_w(px(92.)).truncate()))
                                    } else {
                                        item.child(label.flex_none().max_w(px(layout::PALETTE_W * 0.6)).truncate())
                                            .children(detail.map(|detail| detail.min_w_0().flex_1().truncate()))
                                    }
                                };
                                let item = item.when_some(row.tag.clone(), |d, tag| {
                                    d.child(div().flex_1()).child(div().flex_none().text_size(px(text::XS.0)).text_color(c(p.text_muted)).child(tag))
                                });
                                item.when_some(row.keys.clone(), |d, keys| {
                                    // A chord ("⌘K ⌘T") is split on spaces: one chip per keypress.
                                    d.child(div().flex_1()).child(div().flex_none().flex().gap(px(theme::SPACE[1])).children(keys.split(' ').map(|k| {
                                        div()
                                            .px(px(theme::SPACE[2]))
                                            .rounded(px(theme::radius::SM))
                                            .border_1()
                                            .border_color(c(p.border))
                                            .bg(c(p.surface))
                                            .text_size(px(text::XS.0))
                                            .text_color(c(p.text_muted))
                                            .child(k.to_string())
                                    })))
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.selected = ix;
                                        this.activate_row(ix, cx);
                                    }),
                                )
                                .into_any_element()
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(self.scroll.clone())
                .w_full()
                .min_w_0()
                .h(px((rows as f32 * row_height).min(max_rows as f32 * ROW_H)));
                div().relative().min_w_0().overflow_hidden().child(list).child(self.painted.probe(PickFrame::List)).into_any_element()
            })
            .when_some(footer, |d, f| d.child(div().px(px(theme::SPACE[4])).text_size(px(text::XS.0)).text_color(c(p.text_muted)).child(f)))
            .when(many, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(theme::SPACE[2]))
                        .px(px(theme::SPACE[2]))
                        .child(div().text_size(px(text::XS.0)).text_color(c(p.text_muted)).child(crate::i18n::t(MANY_HELP).to_owned()))
                        .child(
                            div()
                                .id("picker-apply")
                                .debug_selector(|| "picker-apply".into())
                                .relative()
                                .child(self.painted.probe(PickFrame::Apply))
                                .flex_none()
                                .cursor_pointer()
                                .px(px(theme::SPACE[3]))
                                .py(px(theme::SPACE[1]))
                                .rounded(px(theme::radius::SM))
                                .bg(c(p.accent))
                                .text_color(c(p.on_accent))
                                .child(crate::i18n::t("Apply").to_owned())
                                .on_click(cx.listener(|this, _, _, cx| this.apply_checked(cx))),
                        ),
                )
            })
    }
}

impl Picker {
    /// A section's title: small, dim and semibold, at the foot of its row's height so it sits on the rows it names.
    fn heading_row(ix: usize, row: &Row, height: f32, painted: &crate::painted::WindowBounds<PickFrame>, p: &theme::Palette) -> gpui::Div {
        div()
            .relative()
            .child(painted.probe(PickFrame::Row(ix)))
            .w_full()
            .h(px(height))
            .flex()
            .items_end()
            .pb(px(theme::SPACE[1]))
            .px(px(theme::SPACE[4]))
            .text_size(px(text::XS.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(c(p.text_muted))
            .child(div().min_w_0().truncate().child(row.label.clone()))
    }
}

/// "12", "12:5" or "12,5" → (line, column).
fn parse_position(q: &str) -> (Option<usize>, Option<usize>) {
    let mut it = q.split([':', ',']).map(str::trim);
    let line = it.next().and_then(|s| s.parse().ok());
    let col = it.next().and_then(|s| s.parse().ok()).filter(|&c: &usize| c >= 1);
    (line, col)
}
