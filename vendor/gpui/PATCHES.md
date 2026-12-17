# gpui 0.2.2, patched copy

Source: crates.io `gpui = "=0.2.2"` (Apache-2.0). Only what the build needs was copied (src, resources, build.rs).
It is used through `[patch.crates-io]` in the root `Cargo.toml`. The patches below must be re-applied on every GPUI upgrade.

| file | change | why |
| --- | --- | --- |
| build.rs, Cargo.toml | Windows build helper also runs on cross hosts; optional `GPUI_PRECOMPILED_SHADERS` supplies same-source FXC output | benchmark Linux → Windows MSVC while retaining manifest embedding |
| Cargo.toml | `[lints.rust] warnings = "allow"` | keep upstream warnings out of the build output |
| Cargo.toml | pin Taffy to `=0.9.2` | compatible patch moves layout storage to fixed `grid >=1.0.1`; older grid has integer-overflow UB ([GHSA-38c5-483c-4qqp](https://github.com/becheran/grid/security/advisories/GHSA-38c5-483c-4qqp)). `deny.toml` rejects vulnerable grid versions. |
| src/platform/mac/metal_renderer.rs | `set_maximum_drawable_count(3)` → `2` | saves ~16 MB of screen buffers per window on Retina.  Measured: budget table in docs/architecture.md (`scripts/memcheck.sh`). |
| src/window.rs | `DispatchEventResult` `pub(crate)` → `pub` | `Window::dispatch_event` is already pub, but its return type could not be named. Needed to send mouse events to a real window from inside the app (`--do drag:…`) |
| src/platform.rs | Convert SVG image pixels from premultiplied RGBA to straight BGRA | SVG file/Markdown previews otherwise swap red and blue and darken translucent pixels. Matches the existing SVG resource decoder. |
| src/gpui.rs, src/svg_renderer.rs | `use svg_renderer::*` → `pub use svg_renderer::*`, with `#[allow(missing_docs)]` on `mod svg_renderer`; `SvgRenderer::restricted()` (no `<image>` href is resolved: no files, URLs or `data:` pictures) | `App::svg_renderer()` is public but its type `SvgRenderer` and `SvgSize` could not be named. The image viewer draws an SVG again at the zoom asked for, so it sharpens when zoomed in, and uses `restricted()` so an opened SVG cannot read other local files or decode a huge embedded picture. The shared renderer is the restricted one too (see the next row). |
| src/app.rs | the application's shared `SvgRenderer` (`App::svg_renderer()`, used by `img()` for Markdown previews and extension pictures, and by `svg()` for icons) is built with `.restricted()` in `Application::with_assets` and `App::new_app` | SVG files that are not ours (a README's picture, an extension's image) must not read other local files or decode huge embedded pictures through `<image href>`. The bundled icons use no `<image>`. A caller that really needs hrefs builds its own `SvgRenderer::new(cx.asset_source().clone())`. |
| src/elements/text.rs | Register both link click handlers per frame, accept only left clicks, clear cancelled presses | Right-clicks followed links and a release before the next paint could be lost. A cancelled press must not survive to a later release. |
| src/elements/text.rs | `TextLayoutInner` keeps the `truncate_width` the text was cut to; a cached measurement is reused only when it matches | Text that does not wrap (`whitespace_nowrap`) was measured once with no width (a flex item has none at first) and that answer was reused when the final width came, so `text_ellipsis` never cut anything: long names ran to the box's edge and were clipped in the middle of a letter. |
| src/elements/text.rs | the measuring closure of `TextLayout::layout` cuts a clone of the text's runs on every call, not the runs it captured | Cutting text with an ellipsis shortens its runs. Once the text could be measured again with a second width, the second cut started from runs already shortened by the first and ended inside a letter of more than one byte (`end byte index 3 is not a char boundary`, a panic in `layout_line` on a name such as "Doğancan"). |
| src/platform/windows/clipboard.rs | Read CF_DIB and CF_DIBV5 clipboard images and convert them to PNG, with size limits | Windows screenshots may provide DIB data without a PNG clipboard format; terminal image paste needs portable encoded bytes. |
| src/platform.rs and platform credential implementations | Add noninteractive credential reads, exact macOS and Windows credential deletion, and a private macOS Keychain fixture | Scheduled recovery reads saved credentials without prompting. Desktop cleanup can retry removing an exact URL and account without authentication UI. The macOS fixture scopes live compatibility tests to a private keychain file. |
| src/ui_scale.rs, src/app.rs, src/window.rs, src/platform.rs | Logical interface scale: `App::set_ui_scale`, `Window::ui_scale`; the window renders with display scale × interface scale, its viewport and incoming mouse/scroll/drop/IME positions are divided by it, and IME bounds, `Window::resize`, the window menu and client insets are multiplied by it | Interface zoom (`ui.scale`) at one boundary: layout, hit testing, text, accessibility geometry and the IME stay in one logical coordinate space, and the display's own DPI stays separate. Scale 1.0 is a no-op. The app's `ui_scale_tests.rs` covers the transforms, input, hit testing and IME bounds. `sync_ui_scale` also sends the client inset again in the new platform points. |
| src/platform/mac/events.rs | `key_char` is translated with Caps Lock (`ALPHA_LOCK_MOD`) as well as Shift and Option | Keystrokes that are not routed through the text input system (the terminal types `key_char`) typed lowercase letters while Caps Lock was on. |
| src/text_system.rs | `raster_bounds` cache bounded by `MAX_RASTER_BOUNDS` (cleared when full) | Glyphs are keyed by scale factor, so each interface or display scale adds entries for the life of the process. Sprite-atlas tiles are not evicted: `PlatformAtlas::remove` keeps keys whose texture is still referenced and decrements again on a repeated call, so per-scale eviction would risk freeing textures in use. The app rounds `ui.scale` to whole percent instead, which bounds the number of scales. |
| src/app/test_context.rs, src/platform/test/window.rs, src/platform.rs | Test support: `platform_bounds_for_range`, `platform_character_index_for_point`, `simulate_display_scale`, `platform_client_inset`, `atlas_tile_count`, `raster_bounds_count` | Lets the app's tests check the platform side of the interface scale. |
| src/app/test_context.rs, src/platform/test/platform.rs | Test support for the native Open dialog with `simulate_path_selection` | Lets application tests select a file or dismiss the dialog through the normal command flow. |
| src/platform.rs, src/window.rs, src/platform/mac/window.rs | `PlatformWindow::{platform_frame, place_at, order_out}` (defaults: `None`, no-op, no-op) and `Window::{platform_frame, place_window_at, hide_window}`; macOS: `NSWindow frame` + `windowNumber`, then `setAnimationBehavior: None`, `setFrame:display:` and `orderWindow:NSWindowBelow relativeTo:`; `orderOut:` without animation (deferred like `activate`) | The selected project takes the current window's frame. The previous window hides when the new one takes the keyboard. |
| src/platform/mac/window.rs | Reuse the display link while the window is visible or key, rebuild it on a screen change and request a fresh frame on reactivation. Recheck key status before delivering deferred focus changes. | AppKit can still report the incoming project as covered when it receives the keyboard. Stopping its display link at that point can leave old terminal output on screen. |
| src/app.rs | `read_window`: reading a window from inside its own update is `debug_assert!`ed and otherwise returns an error instead of `expect`ing | A walk over all windows that forgot to skip the one being updated (the Welcome page listing the last projects) aborted Codeyard at every start. Debug builds and tests still panic, so the bug is found; a release build skips that window. |

`vendor/xattr` is patched the same way (`libc::ENOATTR` does not exist on Linux, `ENODATA` is used; the deprecated
`libc::uint32_t` alias is written `u32` in `sys/linux_macos/macos.rs`); it has nothing to do with
GPUI, but the same script checks it. Update the table and `scripts/check-gpui-patches.sh` together; the script runs from
`scripts/arch-check.sh` (and so in CI) and goes red when a patch is lost.

## GPUI upgrade checklist

1. **Get the new version.** Download and unpack the `gpui-X.Y.Z` source from crates.io
   (`curl -L https://crates.io/api/v1/crates/gpui/X.Y.Z/download | tar xz`); copy only what the build needs (`src`, `resources`,
   `build.rs`, `Cargo.toml`, licences) over `vendor/gpui`. Check with `git diff --stat vendor/gpui` that only the expected
   upstream changes came in.
2. **Pin the version.** `gpui = "=X.Y.Z"` in `crates/app/Cargo.toml` (two places: dependency and dev-dependency) and the version
   in the title of this file. The `[patch.crates-io]` path in the root `Cargo.toml` stays the same.
3. **Re-apply the patches** (table above):
   - `Cargo.toml`: add `warnings = "allow"` to a `[lints.rust]` section (upstream may already have
     `[lints.rust.unexpected_cfgs]`; add a separate `[lints.rust]` table or merge).
   - `Cargo.toml`: retain Taffy `=0.9.2` or verify an upgraded layout engine uses a fixed `grid` version.
   - `src/platform/mac/metal_renderer.rs`: `layer.set_maximum_drawable_count(3)` → `(2)`.
   - `src/window.rs`: `pub(crate) struct DispatchEventResult` → `pub struct` (with a doc line).
   - `src/platform.rs`: preserve the SVG image pixel conversion; the app's `svg_pixels_use_the_same_bgra_channels_and_straight_alpha_as_raster_images` test checks it.
   - `src/gpui.rs`: `use svg_renderer::*;` → `pub use svg_renderer::*;`, and keep `SvgRenderer::restricted`.
   - `src/app.rs`: the two places that build the shared renderer (`with_assets`, `new_app`) end in `.restricted()`; the app's `markdown_svg_*` and `an_svg_cannot_draw_other_files_or_embedded_pictures` tests check it.
   - `src/elements/text.rs`: retain same-frame link press/release handlers and cancellation; `markdown_links_open_local_files_with_one_fast_left_click` covers them.
   - `src/platform/windows/clipboard.rs`: retain bounded CF_DIB and CF_DIBV5 conversion to PNG for Windows clipboard images.
   - Interface scale: keep `src/ui_scale.rs`, `App::set_ui_scale`, `Window::sync_ui_scale` (called first in `Window::draw`), `PlatformInput::to_logical` in the `on_input` callback, and the conversions in `Window::resize`, `show_window_menu`, `set_client_inset`, `invalidate_character_coordinates` and `PlatformInputHandler::{bounds_for_range, character_index_for_point}`; `sync_ui_scale` re-sends the client inset; keep the `MAX_RASTER_BOUNDS` bound in `TextSystem::raster_bounds`. Check any new platform → window coordinate path; `ui_scale_tests.rs` in the app must pass.
   - Run `scripts/check-gpui-patches.sh`: everything must say `ok`. If upstream now contains a patch itself or moved the code,
     update the pattern in the script and this table.
4. **Build and check** (merge only when all are green): `cargo build -p app`, `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo test --workspace`, `scripts/arch-check.sh`, `scripts/docs-check.sh`.
5. **Dependency gates.** `cargo deny check` and `scripts/audit.sh`. For a new RustSec warning, add it to `.cargo/audit.toml` with a
   reason; delete IDs that no longer appear (`cargo audit` does not report unused exceptions, so review by hand).
   For a new licence, widen `[licenses].allow` in `deny.toml` deliberately. Update the "unmaintained crates that come only
   through GPUI" list in the `deny.toml` comment.
6. **Measure.** `scripts/memcheck.sh` (in particular, does the `set_maximum_drawable_count` patch still save ~16 MB) and one
   manual round in a real window: `cargo run --release -p app -- .`, the mouse event path with `--do drag:…`, VoiceOver
   (`docs/accessibility.md`).
7. **Document.** One line under *Unreleased* in `CHANGELOG.md`; update documents that mention the GPUI version
   (`grep -rn "0.2.2" docs README.md`).

If an upgrade shows that a patch is no longer needed: remove it from the table and the script first, then revert the code to upstream.

## Unmaintained-crate warnings (cargo-deny / cargo-audit)

`async-std`, `paste`, `proc-macro-error2`, `rustls-pemfile`, `rustybuzz`, `ttf-parser`, `instant`, `zbus_names`, `zvariant` and
`git2` (only through the `gpui_util` test helper) are transitive dependencies of GPUI; since we pin GPUI, the fix waits for an
upgrade. `deny.toml` makes them red only for direct dependencies (`unmaintained = "workspace"`); `cargo audit` reports all of
them, so `.cargo/audit.toml` excepts each ID individually, with a reason.

## What needs no patch

- **Accessibility (AccessKit, macOS):** no change in GPUI. `accesskit_macos::SubclassingAdapter` dynamically subclasses the
  GPUIView through `Window: HasWindowHandle` (AppKit `ns_view`); actions and activation reach GPUI through `AsyncApp`. App side:
  `crates/app/src/a11y.rs`, details: `docs/accessibility.md`. Note: `window_handle()` of the GPUI test window is
  `unimplemented!()`, so `a11y::attach` is skipped in tests.
