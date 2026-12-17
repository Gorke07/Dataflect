# Built-in themes

Each file is one theme. The keys are Codeyard's colour roles (see `docs/design-tokens.md`), not the keys of any
other editor. A theme is checked by the contrast test in the theme crate.

## Themes based on a published palette

These use the colours of a well-known palette, mapped onto Codeyard's roles. Where a role has no counterpart in the
original (for example `surface-raised`, `diff-added`), the value was chosen by hand. Do not read these files as an
exact copy of the upstream theme.

| File | Palette | Author | Licence of the upstream project |
| --- | --- | --- | --- |
| `dracula.json` | Dracula | Zeno Rocha and contributors | MIT |
| `nord.json` | Nord | Sven Greb (Arctic Ice Studio) | MIT |
| `solarized-dark.json`, `solarized-light.json` | Solarized | Ethan Schoonover | MIT |
| `one-dark.json` | One Dark (Atom) | GitHub Inc. | MIT |
| `github-dark.json`, `github-light.json` | GitHub (Primer) | GitHub Inc. / Primer | MIT |
| `catppuccin-mocha.json` | [Catppuccin Mocha](https://github.com/catppuccin/catppuccin) | Catppuccin | MIT |
| `tokyo-night.json` | [Tokyo Night](https://github.com/tokyo-night/tokyo-night-vscode-theme) | Enkia | MIT |
| `gruvbox-dark.json` | [Gruvbox Dark](https://github.com/morhetz/gruvbox) | morhetz | MIT/X11 |
| `catppuccin-latte.json` | [Catppuccin Latte](https://github.com/catppuccin/palette) | Catppuccin | MIT |
| `rose-pine.json`, `rose-pine-dawn.json` | [Rosé Pine](https://github.com/rose-pine/neovim) (main and Dawn) | Rosé Pine | MIT |
| `everforest-dark.json` | [Everforest](https://github.com/sainnhe/everforest) (dark, medium) | sainnhe | MIT |
| `kanagawa-wave.json` | [Kanagawa](https://github.com/rebelot/kanagawa.nvim) (wave) | Tommaso Laurenzi | MIT |

Every shipped theme defines all 30 roles and passes all 103 contrast pairs as written, before the runtime
contrast guard. Two more checks catch what AA alone lets through: body text must stand clearly above muted text and
comments (`body_text_stands_above_muted_text_and_comments_in_every_theme`), and diff backgrounds must lean green for
added and red for removed lines (`diff_backgrounds_read_as_added_and_removed`).

How the published palettes were adapted: backgrounds and surfaces keep the upstream values (or sit between two of them);
a foreground that falls short of a pair was moved along lightness only, keeping its hue and chroma, by the smallest step
that passes. That is why the light palettes (Catppuccin Latte, Rosé Pine Dawn, Solarized Light) show deeper accents than
their upstream screenshots: their published yellows, greens and pinks are below 4.5:1 on their own backgrounds.
Latte maps mauve to keywords and the accent, blue to functions, green to strings, peach to numbers; Rosé Pine uses pine
for keywords, rose for functions, gold for strings, foam for types and its newer `leaf` for success (the palette has no
green); Everforest keeps its red keywords, green functions and aqua strings; Kanagawa keeps oniViolet keywords,
crystalBlue functions, springGreen strings and roninYellow for the active line number. Mocha uses mauve accents and pastel syntax; Tokyo Night pairs indigo surfaces with blue accents;
Gruvbox Dark uses warm charcoal, amber and earthy syntax; GitHub Dark uses neutral surfaces and restrained blue accents.
Selection, gutter and comment colours are adjusted where necessary to keep them readable across Codeyard's surfaces.

## Codeyard's own themes

`dataflect-dark.json` and `dataflect-light.json` follow `crates/theme/design/tokens*.json`. `high-contrast-dark.json` and
`high-contrast-light.json` are for people who need the strongest separation (see `ACCESSIBILITY.md`). They were written for this
project; no upstream palette is claimed for them.

Licence texts and the full attribution are in `THIRD_PARTY_NOTICES.md` at the repository root.

All 21 built-in choices (19 JSON palettes plus Midnight and Daylight, which are the Codeyard Dark and Codeyard Light tokens under
their older ids) use the shared spacing and icon system. A short list on purpose: each palette is kept to a standard of
polish and contrast, and more can be added as a theme file or an extension.
GitHub variants follow current Primer neutral surfaces and separators, adapted for editor and terminal contrast.
Terminal text additionally receives a 4.5:1 contrast floor against its final cell background, including faint text,
selection and search highlights. Explicit equal foreground/background pairs and hidden text remain hidden.
