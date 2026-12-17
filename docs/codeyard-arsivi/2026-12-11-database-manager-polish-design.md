# Database Manager: HIG polish and hardening

## Why

An audit of the Database Manager against Apple's macOS Human Interface Guidelines found 47 gaps. 13 were HIGH and 22 were MEDIUM. One can lose data: "Discard staged edits" runs without asking first.

The person picked HIGH plus MEDIUM, including additions to the extension SDK. LOW findings are out of scope.

The UI is built in two layers:

- **The extension** (`extensions/database/src`) describes its view as `ui::` nodes.
- **The host** (`crates/app/src/ext_ui_render.rs`, `a11y_ext_views.rs`) draws those nodes for every extension. It owns focus, keyboard, accessibility and text.

The node model is `crates/ext-ui` (`Element`, `Event`), and its SDK builders are `crates/ext-sdk/src/ui.rs`. A fix belongs in the layer that owns the behaviour. A host fix helps every extension.

## Goals

- **Nothing destructive happens on one click.** Discarding staged changes or a row draft asks first.
- **Every disabled control can say why.** The reason shows on hover and is read by screen readers.
- **The keyboard reaches the main actions.** Run, cancel, new tab, refresh and apply have key bindings that work only while the Database Manager view has focus. Focus is visible on every button, accent ones included. Focus is not lost when a control goes disabled.
- **The result grid behaves like a desktop table:**
  - Cmd+C copies the selected rows as tab-separated text.
  - Cmd+A selects all rows in a multi-select table.
  - Shift-click extends the selection.
  - A right click opens the row actions the extension declares.
  - Scroll position and selection survive a data refresh of the same object.
- **The screen is never blank or stuck:**
  - An empty database, or data that failed to load, shows an empty state, with Retry on failure.
  - Staged changes explain why browsing is locked.
  - Busy shows only while an operation runs, not while a picker waits.
  - Errors stay until the next operation starts or the person dismisses them.
- **Assistive technology gets the structure:**
  - table column headers and row and column counts;
  - success messages announced;
  - a selected tab exposed as selected, not only coloured.
- **Copy and naming are consistent:**
  - one word per concept ("changes" and "connection");
  - "…" only where more input follows;
  - pull-down buttons use a chevron and no ellipsis;
  - NULL and empty text can be told apart without colour.

## Non-goals

- LOW findings: Title Case, plurals, environment badge, double confirm on enabling edits, silent no-ops, the 1 KiB value cap.
- A native modal alert. The extension keeps its "Cancel first" quick-pick confirmation, which is safe and documented.
- A form view for connection setup. The prompt chain stays, with better errors and placeholders.
- Sortable column headers.
- Server-side query cancel, unless a reproduction shows the driver keeps running. Reproduce it before changing anything.

## Anti-goals

- **Do not break other extensions.** New `ui` fields and events are additive:
  - they are optional with defaults;
  - they are skipped when unset, so today's JSON stays byte-identical;
  - they are gated on `ext_api::VERSION` (bump the minor).
- **Do not put disabled controls back into the Tab order.** Existing tests pin that order.
- **Do not weaken double-submit protection.** Today the `Busy` RAII guard provides it. A separate re-entrancy guard must keep it when busy no longer covers pickers.
- **Do not hardcode ⌘ in copy.** The app ships on Windows and Linux. Bindings use `secondary`.

## Findings in scope (deduplicated)

E = extension, H = host, S = SDK. Line numbers are on `develop` at cc60b802.

| Id | Finding | Evidence |
|---|---|---|
| F1 | Discard staged edits and discard row draft run without confirmation, next to Apply | `view.rs:772`, `lib.rs:1095` |
| F2 | Disabled controls cannot carry a reason (S+H). Used by the staged-changes lock, the 6-tab cap and busy | `ext-ui lib.rs` Button, `ext_ui_render.rs:620`, `view.rs:38-39,146,449` |
| F3 | Accent buttons: the 1 px focus ring is the same colour as the fill. Check every bundled theme | `ext_ui_render.rs:388-391,600` |
| F4 | The focused control loses focus when it goes disabled (busy disables all buttons) | `ext_ui_render.rs:75-90,620` |
| F5 | A disabled text input is swapped for static text, so caret, selection and focus are lost | `ext_ui_render.rs:635-646` |
| F6 | Grid: no Cmd+C, no Cmd+A, no Shift-range, no right-click menu (S+H for row actions) | `ext_ui_render.rs:1102-1162` |
| F7 | Grid is re-keyed by `grid_epoch`, so scroll, cursor and selection reset on every refresh. Reproduce which actions bump it, and keep the reset only where the object changes | `view.rs` `epoch` uses |
| F8 | A11y: tables have no column headers or counts; success text is not a live region; a tab-like button's selected state is colour only (S: `selected` on Button) | `a11y_ext_views.rs:129,301`, `view.rs:265,445` |
| F9 | Badge text is 10 px (floor is 11) | `ext_ui_render.rs` badge |
| F10 | Select cannot be opened from the keyboard. Escape has no meaning in a view (S: an Escape event lets the extension cancel a running query) | host Select, `ext-ui event.rs` |
| F11 | No key bindings can be scoped to an extension view: `gpui_when` knows only editor, terminal, file-tree, scm and search. Add a view context, then bind run, cancel, new tab, refresh and apply | `crates/app/src/ext.rs:266-300`, manifest |
| F12 | Data pane is blank for an empty database or a failed load (the empty-state arm is unreachable for `Pane::Data`; `show()` clears the grid first) | `view.rs:328-332,646`, `lib.rs:2542` |
| F13 | Staged changes lock the navigator and connection menus without saying why | `view.rs:38-39,146`, `lib.rs:352` |
| F14 | Change review is raw SQL plus JSON binds. Add a readable table above it (operation, row key, column, old, new) | `view.rs:741` |
| F15 | Busy shows while a picker or prompt waits, and starting busy wipes errors and status. Status is colour-only text, not announced | `lib.rs:604,672-673`, `view.rs:418,425` |
| F16 | Cancel gives no feedback until the future unwinds | `lib.rs:405-410` |
| F17 | Row edits are hidden in a flat 15+ item "Data actions…" menu that mixes copy, export and delete. Read-only gives no hint how to edit | `lib.rs:1890-1980`, `view.rs:632-637` |
| F18 | The 6-tab cap disables New query silently; closing a tab takes three steps | `view.rs:449`, `query_tabs.rs:12,545` |
| F19 | More than 6 saved connections are hidden silently on the landing | `view.rs:146` |
| F20 | Connection prompt errors do not say which part is wrong; Esc on a later step drops earlier answers; no example placeholder | `profiles.rs:1037,1232` |
| F21 | Naming drift (edits, changes, pending; profile vs connection) and "…" on pull-down buttons | `view.rs:38,262,450,559,632,565,741,772` |
| F22 | NULL, empty text and the text "NULL" differ only by tone in the grid | `view.rs:816-838` |

## Decisions

- **The SDK grows only these, all optional:**
  - `hint: Option<String>` on Button, TextInput, Checkbox and Select. It is shown as a tooltip and is the AX description; it shows whether or not the control is disabled.
  - `selected: bool` on Button.
  - `row-actions: Vec<Choice>` on Table.
  - `Event::RowAction { path, action, rows }`.
  - `Event::Cancel { path }`, sent by Escape inside a view when no control handled it.
- **Host view key context:** an extension view's root carries the key context `ExtView` plus its extension id. `gpui_when` accepts `view == '<extension id>.<view id>'` (exact shape is the implementer's call, documented in contributions.md).
- **Focus ring:** 2 px. On accent fills it uses a colour that contrasts with the accent in every bundled theme (for example `on_accent`, or an outer offset ring). Verify each theme.
- **Disabled stays focusable:** a disabled control that holds focus keeps it, but it is inert and announced as dimmed. Tab still skips disabled controls.
- **Grid copy:** cells are joined by tabs, rows by newlines, with a header row. Each cell is copied as the text it shows; the host knows nothing of NULL. Multi-line text is quoted the TSV way.
- **Grid display:** NULL shows as a muted icon labelled "SQL NULL" plus the muted text `NULL`. Empty text shows as `‹empty›`, muted. The literal text "NULL" stays plain.
- **Busy:** a re-entrancy guard (`acting`) replaces busy for double-submit protection. Busy starts when execution starts, and only that start clears the old error and status. A Dismiss button closes an error banner.
- **Copy:** use "Changes" and "Connection". Pull-down buttons have no ellipsis. Host strings go through `t()` and get `tr.tsv` rows.
- **The skill's attribution comments are not added to source**, by project style. Attribution lives in the audit report.

## Left to the builder

- Exact key choices for the bindings. They must not collide with built-ins; `cyx check` warns.
- Layout of the readable change table and the toolbar buttons.
- Whether the Escape event or the key binding drives query cancel (one of them must).
