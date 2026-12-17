# Database Manager Polish Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the HIGH and MEDIUM gaps (F1 to F22) the macOS HIG audit found in the Database Manager. The work spans its extension, the extension UI SDK, and the host renderer.

**Architecture:**
- Additive SDK fields and events go in `crates/ext-ui` (model) and `crates/ext-sdk/src/ui.rs` (builders), gated by an `ext_api` minor bump.
- The host renders them in `crates/app/src/ext_ui_render.rs` and exposes them in `a11y_ext_views.rs`.
- The database extension (`extensions/database`) adopts them and fixes its own flows.
- Order: the data-loss fix first, then the SDK and host, then the extension.

**Tech Stack:** Rust 2024, vendored GPUI 0.2.2, the WebAssembly extension host (`codeyard-exthost`), and the Go driver of the database extension (untouched).

**Spec:** `docs/superpowers/specs/2026-12-11-database-manager-polish-design.md`. Read the "Findings in scope" table; ids F1 to F22 are used below.

## Global Constraints

**Compatibility**
- New `ui` fields and events are optional with defaults. Each has `#[serde(default, skip_serializing_if = …)]`, so a tree that doesn't use it serializes byte-identically to today.
- `Element` has `deny_unknown_fields`: an older host refuses a newer field. Bump `ext_api::VERSION` from `1.3.0` to `1.4.0` (`crates/ext-api/src/lib.rs:21`). Document "Needs API 1.4" on each new field and event in `docs/extensions/reference/ui.md`.
- If the database extension can run on a host with API older than 1.4, it must not send 1.4 fields there. Find whether its package declares a minimum host. If it doesn't, gate on `ctx` api_version.

**Keyboard and focus**
- Do not put disabled controls back into the Tab order (`ext_ui_render.rs:75-90` and its tests).
- Key bindings use `secondary` (Cmd on macOS, Ctrl elsewhere). Never write "⌘" in UI copy; host copy that names a key uses the app's existing key-label helper.

**Copy and strings**
- Host strings go through `t()`/`tf()` with a row in `crates/app/locales/tr.tsv`. Follow its glossary and `docs/translating.md`.
- Extension copy uses "changes" (never "edits" or "pending") and "connection" (never "profile" in UI text).
- Pull-down buttons have a chevron and no "…". An item ends with "…" only when it always asks for more input before acting.

**File size**
- Source files ≤ 1500 lines, `*_tests.rs` ≤ 2500 (`scripts/arch-check.sh`).
- `ext_ui_render.rs` is at 1186: split the table rendering into a new `ext_ui_table.rs` when it would pass 1500.
- `extensions/database/src/lib.rs` is at 4826 and is outside the app's arch-check. Do not grow it more than needed; put new logic in its own module.

**Commits**
- No attribution comments from the audit skill in source.

**Running the checks**
- Host tests: `cargo test -p app --bin codeyard <filter>`. Before any `ext_*` test, rebuild the exthost: `cargo build --bin codeyard-exthost`. A stale one gives ~56 false failures.
- Extension tests: `cd extensions/database && cargo test --locked -p database`, plus `cargo fmt --check` and `cargo clippy --locked --all-targets --all-features -- -D warnings` (its own Cargo.lock, from `.github/workflows/database-extension.yml`).
- SDK model tests: `cargo test -p ext-ui`.
- Do NOT set `CARGO_TARGET_DIR`.

## Review Focus

1. **A control that goes disabled while it has focus**, such as Run while busy. Focus stays on it and returns to normal when it is enabled again, without jumping to the top of the view. Task 3.
2. **Copying a selection that holds NULL, tabs, newlines or 10k-char text.** Each cell is copied as shown; tab or newline in a value is quoted; nothing is truncated silently except at the host's clipboard limit. Task 4.
3. **Staged changes plus an operation that fails.** The error stays visible, the lock banner stays, and Retry and Discard still work. Tasks 8 and 9.
4. **Escape pressed in a text field of the view.** The field handles it (clears or blurs), and the view does not also get Cancel. Task 6.
5. **An older extension tree (no new fields) on the new host.** It renders and serializes as before. Task 2.

---

### Task 1: Confirm before discarding changes or a row draft (F1)

**Files:**
- Modify: `extensions/database/src/lib.rs` (the `Some("discard")` handler near `:1095`; the `discard-insert-draft` data action)
- Modify: `extensions/database/src/view.rs:766-772` (review row)
- Test: `extensions/database/src/tests.rs`

**Interfaces:**
- Consumes: the existing `confirmed(ctx, question, action_label) -> Result<bool>` helper in lib.rs.

- [ ] **Step 1: Write failing tests.**
  - `discarding_changes_asks_first_and_keeps_them_on_cancel`: stage 2 changes, click `discard`, answer "Cancel". Assert both changes are still staged. Click again and answer `"Discard Changes"`. Assert none are left.
  - `discarding_a_row_draft_asks_first`: same shape for `discard-insert-draft`.
  - Use the existing quick-pick test harness in tests.rs.
- [ ] **Step 2: Run them.** `cd extensions/database && cargo test --locked -p database discarding_` should FAIL, because nothing is asked.
- [ ] **Step 3: Implement.**
  - Question text: `"Discard {n} staged change(s)?"` (singular when n is 1). Action: `"Discard Changes"`.
  - For the draft, the question is `"Discard this row draft?"` and the action is `"Discard Draft"`.
  - In the review row put Discard last, with `Tone::Danger`.
- [ ] **Step 4: Run the tests, fmt and clippy** as in Global Constraints. Expect PASS.
- [ ] **Step 5: Commit** `fix(database): discarding staged changes or a row draft asks first`.

### Task 2: SDK fields and events (F2, F6, F8, F10 model only)

**Files:**
- Modify: `crates/ext-ui/src/lib.rs` (`Element`), `crates/ext-ui/src/event.rs` (`Event`), `crates/ext-ui/src/validate.rs`, `crates/ext-ui/src/schema.rs`, `crates/ext-ui/src/access.rs` if it lists properties
- Modify: `crates/ext-sdk/src/ui.rs` (builders)
- Modify: `crates/ext-api/src/lib.rs:21` (VERSION 1.4.0)
- Modify: `docs/extensions/reference/ui.md`, `CHANGELOG.md` (`[0.15.1] - Unreleased`)
- Test: `crates/ext-ui/src/tests.rs`, `json_tests.rs`, `schema_tests.rs`

**Interfaces (Produces):**
- `Element::{Button, TextInput, Checkbox, Select}` gain `hint: Option<String>` (≤ 300 chars, validated).
- `Element::Button` gains `selected: bool`.
- `Element::Table` gains `row_actions: Vec<Choice>` (JSON `row-actions`, ≤ 20 entries, unique keys).
- `Event::RowAction { path: KeyPath, action: Key, rows: Vec<Key> }` (JSON `row-action`).
- `Event::Cancel { path: KeyPath }` (JSON `cancel`; `path` is the focused control's path or the view root `[]`).
- SDK builders: `.hint(impl Into<String>)` on the four controls; `.selected(bool)` on button; `.row_actions(impl IntoIterator<Item = Choice>)` on table.
- SDK event accessors match how the existing events are read (follow the `Submit` pattern).

- [ ] **Step 1: Write failing tests.**
  - `a_tree_without_new_fields_serializes_as_before`: a fixed Button, Table and TextInput JSON string from today round-trips byte-identically.
  - `hint_selected_and_row_actions_round_trip`.
  - `row_action_and_cancel_events_round_trip`, using JSON `{"row-action":{"path":["grid"],"action":"inspect","rows":["7"]}}` and `{"cancel":{"path":[]}}`.
  - `validation_refuses_a_long_hint_and_duplicate_row_action_keys`.
- [ ] **Step 2: Run** `cargo test -p ext-ui`. Expect FAIL (compile).
- [ ] **Step 3: Implement the fields, events, validation, builders and the version bump. Document each in ui.md with "Needs API 1.4".**
- [ ] **Step 4: Run** `cargo test -p ext-ui -p ext-sdk`, `cargo build --bin codeyard-exthost`, `cargo test -p app --bin codeyard ext_` and `scripts/docs-check.sh`. Expect PASS. A host that ignores the new fields still compiles: add `..` to the host's matches as needed, without behaviour.
- [ ] **Step 5: Commit** `feat(ext-ui): hints, selected buttons, table row actions and a cancel event (API 1.4)`.

### Task 3: Host focus and disabled controls (F2 render, F3, F4, F5, F9)

**Files:**
- Modify: `crates/app/src/ext_ui_render.rs` (`focus_ring` `:388`; Button `:597-626`; inputs `:627-650`; Checkbox, Select and Badge arms; focusables `:75-90`)
- Modify: `crates/app/src/a11y_ext_views.rs` (description from `hint`)
- Modify: `crates/app/locales/tr.tsv` if new host strings are needed
- Test: `crates/app/src/ext_views_tests.rs`, `crates/app/src/a11y_ext_views_tests.rs`

**Interfaces:**
- Consumes: the Task 2 fields `hint` and `selected`.
- Produces: a disabled control still renders with its focus handle (inert: no click, no hover). `focusables()` still excludes disabled controls.

- [ ] **Step 1: Write failing tests.**
  - `a_focused_button_keeps_focus_when_it_goes_disabled_and_after`: focus button `run`, re-render it disabled, and assert its handle is still focused. Re-render enabled and assert the same. Tab moves to the next enabled control.
  - `a_disabled_input_keeps_its_text_and_focus`: the field entity is unchanged, read-only, and the text is selectable.
  - `a_hint_is_the_tooltip_and_the_accessible_description`: hover shows the hint and `ext_view_access_for_test` gives it as the description, for enabled and disabled controls.
  - `a_selected_button_is_exposed_as_selected`.
  - `the_focus_ring_of_an_accent_button_differs_from_its_fill_in_every_theme`: loop the bundled themes; ring colour ≠ accent, and contrast ≥ 3:1 against the accent.
  - `badge_text_is_at_least_11px`.
- [ ] **Step 2: Run** `cargo build --bin codeyard-exthost && cargo test -p app --bin codeyard ext_view`. Expect FAIL.
- [ ] **Step 3: Implement.**
  - Ring: 2 px. On accent fills use `p.on_accent`, or an outer offset ring in `p.focus_ring`; pick whichever passes for every theme.
  - Disabled: keep `track_focus` and drop click and hover.
  - Disabled input: keep the field entity with editing turned off. Use the input crate's read-only mode if there is one; add a minimal one if not.
  - Tooltip: reuse the app's existing tooltip helper.
- [ ] **Step 4: Run the tests above, then `cargo test -p app --bin codeyard ext_` and `a11y`, then clippy.** Expect PASS.
- [ ] **Step 5: Commit** `fix(ext-views): focus stays on a control that goes disabled, rings show on accent buttons, hints explain controls`.

### Task 4: Host result grid: copy, select all, range, row actions (F6)

**Files:**
- Create: `crates/app/src/ext_ui_table.rs`, the table arm moved out of `ext_ui_render.rs:1102-1162` plus the new behaviour
- Modify: `crates/app/src/ext_ui_render.rs`, `crates/app/src/a11y_ext_views.rs`
- Test: `crates/app/src/ext_views_tests.rs` or a new `ext_ui_table_tests.rs`

**Interfaces:**
- Consumes: `row_actions` and `Event::RowAction` from Task 2.
- Produces: `fn table_tsv(columns: &[String], rows: &[Vec<String>]) -> String` in ext_ui_table.rs. It writes a header row, cells joined by `\t` and rows by `\n`. A cell holding a tab, newline or `"` is wrapped in `"` with inner `"` doubled. Each cell is copied as the text it shows (the host knows nothing of NULL; the extension decides what a cell shows).

- [ ] **Step 1: Write failing tests.**
  - `table_tsv_quotes_tabs_newlines_and_quotes`: `[["a\tb", "x\ny", "say \"hi\""]]` gives `"a\tb"`… exactly.
  - `cmd_c_copies_selected_rows_with_a_header` (multi-select table, select rows 1 and 3, `secondary-c`, read the test clipboard).
  - `cmd_a_selects_every_row_and_sends_one_select_event`.
  - `shift_click_extends_the_selection`.
  - `right_click_selects_the_row_and_shows_its_actions_then_sends_row_action`: choosing "inspect" sends `{"row-action":{"path":["grid"],"action":"inspect","rows":["7"]}}`.
  - `a_table_without_row_actions_has_no_menu`.
- [ ] **Step 2: Run** `cargo build --bin codeyard-exthost && cargo test -p app --bin codeyard ext_ui_table`. Expect FAIL.
- [ ] **Step 3: Implement.**
  - Use the app's existing context-menu component (the one the Projects rail uses in `rail_menu.rs`).
  - Cmd+C and Cmd+A bind in the table's key context only.
  - Copying a single-select table copies its one selected row.
- [ ] **Step 4: Run the tests, `ext_` and `a11y`, then clippy and arch-check.** Expect PASS.
- [ ] **Step 5: Commit** `feat(ext-views): copy, select all, shift-range and row actions in tables`.

### Task 5: Host accessibility of tables and status (F8)

**Files:**
- Modify: `crates/app/src/a11y_ext_views.rs` (`:129` live regions, `:301` table)
- Test: `crates/app/src/a11y_ext_views_tests.rs`

- [ ] **Step 1: Write failing tests.**
  - `a_table_exposes_its_column_headers_and_counts`: row and column counts, each cell's column header.
  - `a_success_text_is_announced_politely`: a `Text` with `tone: Success` is a polite live region. Danger and warning banners stay assertive, as today.
- [ ] **Step 2: Run** `cargo test -p app --bin codeyard a11y_ext`. Expect FAIL.
- [ ] **Step 3: Implement** with the a11y primitives the app already uses for the built-in grid (search `crates/app/src/a11y*.rs`).
- [ ] **Step 4: Run the tests.** Expect PASS.
- [ ] **Step 5: Commit** `fix(ext-views): tables tell assistive technology their headers and size; success is announced`.

### Task 6: Host keyboard: Escape, Select from keyboard, a view key context (F10, F11)

**Files:**
- Modify: `crates/app/src/ext_ui_render.rs` (view root key context, Escape, Select)
- Modify: `crates/app/src/ext.rs:266-300` (`gpui_when`), plus whatever applies manifest keybindings
- Modify: `docs/extensions/reference/contributions.md` (the `when` for keybindings)
- Test: `crates/app/src/ext_views_tests.rs`, plus `ext.rs` unit tests next to `gpui_when`

**Interfaces:**
- Consumes: `Event::Cancel` from Task 2.
- Produces:
  - An extension view's root carries GPUI key context `ExtView` and attribute `view = "<extension id>.<view id>"`.
  - `gpui_when("view == 'codeyard.database.database'")` returns `Ok("(ExtView && view == codeyard.database.database)")` or the GPUI-equivalent form the existing code uses. Any other key compared with `==` stays refused.

- [ ] **Step 1: Write failing tests.**
  - `gpui_when_accepts_an_extension_view` and `gpui_when_refuses_other_comparisons`.
  - `escape_in_a_view_sends_cancel_with_the_focused_path`.
  - `escape_in_a_text_input_is_handled_by_the_field_not_sent_as_cancel`.
  - `space_or_enter_opens_a_select_and_arrows_choose`.
  - `a_keybinding_scoped_to_a_view_runs_only_while_that_view_has_focus`.
- [ ] **Step 2: Run** `cargo build --bin codeyard-exthost && cargo test -p app --bin codeyard gpui_when ext_view`. Expect FAIL.
- [ ] **Step 3: Implement.** Escape sends `Cancel` only when no child handled it: use `on_key_down` on the root and `cx.propagate()` from fields that handle Escape.
- [ ] **Step 4: Run the tests, `ext_`, then `scripts/docs-check.sh`.** Expect PASS.
- [ ] **Step 5: Commit** `feat(ext-views): Escape cancels, selects open from the keyboard, key bindings can target a view`.

### Task 7: Host grid keeps scroll and selection across refreshes (F7)

**Files:**
- Modify: `extensions/database/src/view.rs` and `lib.rs` (`grid_epoch` uses), and/or `crates/app/src/ext_ui_table.rs`
- Test: `extensions/database/src/tests.rs`; a host test if the host changes

- [ ] **Step 1: Reproduce first.**
  - List every place `grid_epoch` is bumped.
  - For each, decide whether the object or the result set changed (a reset is right) or the same object was re-read (scroll and selection should stay).
  - Write the list into the task report.
- [ ] **Step 2: Write a failing test** `refreshing_the_same_object_keeps_the_table_key`: after `refresh` on the same table and page, the table node's key is unchanged. After opening another object, it changed.
- [ ] **Step 3: Implement.** Bump the epoch only when the object, page, filter or sort changes. If a host change is needed (for example, clamp the scroll when rows shrink), test it in ext_ui_table tests.
- [ ] **Step 4: Run the extension tests, fmt and clippy.** Expect PASS.
- [ ] **Step 5: Commit** `fix(database): refreshing the same rows keeps their scroll and selection`.

### Task 8: Extension: blank and locked states, readable change review (F12, F13, F14)

**Files:**
- Modify: `extensions/database/src/view.rs` (`:320-334` arm order; `data_view` `:646`; header `:33-39`; navigator `:146`; `review_sql` `:741`)
- Create: `extensions/database/src/change_review.rs` (readable rows from `workspace.changes`)
- Modify: `extensions/database/src/lib.rs` (`show()` `:2542`, keep the last error for the pane)
- Test: `extensions/database/src/tests.rs`

**Interfaces:**
- Consumes: Task 2 `hint`, used on locked controls with the text below.
- Produces: `change_review::rows(changes: &[Change]) -> Vec<ReviewRow>`, where `ReviewRow { op: &'static str, key: String, column: String, old: String, new: String }`. Op is one of `"Insert"`, `"Update"` or `"Delete"`. A multi-column update gives one row per column.

- [ ] **Step 1: Write failing tests.**
  - `an_empty_database_shows_an_empty_state_not_a_blank_pane`: text `"No tables or views"`, detail `"Run SQL to create one, or open another database."`.
  - `a_failed_data_load_shows_the_error_and_retry`: empty state `"Couldn't load data"` with a `refresh` button labelled `"Retry"`.
  - `staged_changes_show_why_browsing_is_locked`:
    - the banner reads `"{n} staged change(s). Apply or discard them to browse other tables."` (Tone::Warning);
    - the locked controls carry the hint `"Apply or discard the staged changes first."`;
    - for `pending_import` the banner reads `"Finish or cancel the import to continue."`.
  - `change_review_rows_describe_each_change`: an update of `name` from `Ann` to `Anna` on key `id=7` gives `("Update", "id=7", "name", "Ann", "Anna")`.
- [ ] **Step 2: Run** `cd extensions/database && cargo test --locked -p database`. Expect FAIL.
- [ ] **Step 3: Implement.** The review shows the readable table above the existing SQL, which stays under a "SQL" heading.
- [ ] **Step 4: Run the tests, fmt and clippy.** Expect PASS.
- [ ] **Step 5: Commit** `fix(database): no blank panes, the lock says why, and changes are reviewed in plain rows`.

### Task 9: Extension: busy, errors, success, cancel, NULL display (F15, F16, F22)

**Files:**
- Modify: `extensions/database/src/lib.rs` (`Busy` `:604,664-690`; cancel `:405-410`)
- Modify: `extensions/database/src/view.rs` (`:418` progress, `:425` status, `:816-838` cells)
- Test: `extensions/database/src/tests.rs`

**Interfaces:**
- Produces:
  - An `Acting` re-entrancy guard, set for the whole click handler.
  - `Busy` starts only when execution starts, after the pick or confirm.
  - Only `Busy::start` clears `session.error` and `session.status`.
  - A banner button `dismiss-error`.
  - Progress labels name the operation: `"Loading rows…"`, `"Running query…"`, `"Applying changes…"`, and `"Working…"` as the fallback.
  - A NULL cell renders as a row of a muted icon labelled `"SQL NULL"` (pick an existing icon name from the SDK's icon set that reads as "none") and the muted text `NULL`, so it differs from the literal text without colour. Empty text renders as `ui::text("‹empty›").tone(Tone::Muted)`. The literal text "NULL" stays plain normal-tone text.

- [ ] **Step 1: Write failing tests.**
  - `a_picker_does_not_show_busy_or_clear_the_error`.
  - `a_second_click_while_a_picker_is_open_is_ignored` (double-submit kept).
  - `an_error_stays_until_dismissed_or_the_next_operation_runs`.
  - `success_shows_a_check_icon_with_its_text`.
  - `cancel_shows_cancelling_at_once_and_disables_the_button`.
  - `null_empty_and_the_word_null_render_differently`.
- [ ] **Step 2: Run the extension tests.** Expect FAIL.
- [ ] **Step 3: Implement.**
  - Cancel: set `cancelling = true`, invalidate at once, label `"Cancelling…"`, disabled.
  - If Escape (`Event::Cancel`) arrives while a query runs, treat it as Cancel.
- [ ] **Step 4: Run the tests, fmt and clippy.** Expect PASS.
- [ ] **Step 5: Commit** `fix(database): busy only while working, errors stay, success and cancel are clear, NULL and empty differ`.

### Task 10: Extension: actions, tabs, landing, connection prompts, naming, key bindings (F11 use, F17 to F21)

**Files:**
- Modify: `extensions/database/src/view.rs`, `lib.rs` (data_action `:1890-1980`; tabs), `query_tabs.rs:545`, `profiles.rs:1022-1240`
- Modify: `extensions/database/codeyard-extension.toml` (`[[commands]]` and `[[keybindings]]`)
- Modify: `extensions/database/README.md` if it lists actions
- Test: `extensions/database/src/tests.rs`

**Interfaces:**
- Consumes: Task 2 `hint`, `selected` and `row_actions`; Task 6 `when = "view == 'codeyard.database.database'"`; Task 4 row actions.

**Decisions:**
- Data toolbar when edits are on: buttons `"Add Row"`, `"Edit Row…"` and `"Delete Row"` (Danger; disabled unless one row is selected, with the hint `"Select one row."`).
- When read-only: a muted text `"Read-only. Turn on row edits from the access menu to change rows."`.
- Table `row-actions`: `inspect` ("Inspect Row"), `copy-row` ("Copy Row"); plus `edit-row` and `delete-row` when edits are on.
- The data actions menu is ordered in groups: View, then Copy and Export, then Import, then Rows. Destructive items come last, prefixed in their label with the group name (the quick-pick has no separators).
- At 6 tabs, New Query gets the hint `"6 tabs are open. Close one first."`. Each tab gets a close button (`icon x`, label `"Close {title}"`) that keeps the existing confirm when the tab has text. Active tabs use `selected(true)`.
- Landing: past 6 saved connections, show `"{n} more · Browse saved connections…"`.
- Connection prompts:
  - the placeholder example is `user@db.example.com:5432 sales`;
  - an error names the part, such as `"Port must be a number from 1 to 65535."`, `"Add the database name after a space."` or `"Add the user before @."`;
  - Esc on a later step reopens the earlier one with its answer kept.
- Naming: replace "edits" and "pending" with "changes", and "profile" with "connection", in UI text. Remove "…" from pull-down buttons ("Connection", "Schema", "Query", "Results", "Data Actions", "Selected Rows").
- Key bindings, all with `when = "view == 'codeyard.database.database'"`:
  - run: `secondary-enter`
  - cancel: `escape` via the Task 6 event, so no binding is needed
  - new tab: `secondary-t`
  - close tab: `secondary-w`
  - refresh: `secondary-r`
  - apply: `secondary-shift-enter` only if it is not taken. Run `cyx check`; it warns on built-in collisions. Pick free keys if a collision is reported, and record the choice in the report.

- [ ] **Step 1: Write failing tests,** one per decision group: `toolbar_shows_row_buttons_only_when_edits_are_on`, `row_actions_are_declared_on_the_data_table`, `the_tab_cap_explains_itself_and_tabs_close_in_one_click`, `landing_says_how_many_connections_are_hidden`, `connection_prompt_errors_name_the_wrong_part`, `escape_on_a_later_prompt_keeps_earlier_answers`, `ui_copy_uses_changes_and_connection` (walk the rendered tree and assert no "edits", "pending" or "profile"), `pull_down_buttons_have_no_ellipsis`, `manifest_binds_run_new_tab_close_tab_refresh_to_the_view`.
- [ ] **Step 2: Run the extension tests.** Expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the tests, fmt, clippy and `cyx check extensions/database`.** Expect PASS with no binding collisions.
- [ ] **Step 5: Commit** `feat(database): row actions in reach, clear tabs and prompts, one name per thing, key bindings`.
