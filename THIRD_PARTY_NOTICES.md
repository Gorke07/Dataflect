# Third-party notices

Dataflect is dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`). This file lists the material
that is not ours and ships in the repository or in a release build.

## Rust dependencies

Every third-party crate in `Cargo.lock`, with its version and SPDX licence expression, is in `THIRD_PARTY_CRATES.md`
(888 crates; the three vendored ones are marked). Regenerate it with `scripts/crate-licenses.py` after a dependency change.
It is generated from the `license` field of each crate's `Cargo.toml`
and covers all target platforms. `deny.toml` only allows these licences: MIT, MIT-0, Apache-2.0
(also with the LLVM exception), BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0, Unlicense, CC0-1.0, 0BSD, BSL-1.0
and MPL-2.0, and CDLA-Permissive-2.0 for `webpki-roots` alone (below). `cargo deny check` runs in CI and before each
release.

The table lists the licence expression each crate declares; it does not reproduce each crate's own licence file. The
crates' licence files, with their copyright lines, are in the packages on crates.io (and in `vendor/` for the three
vendored crates). Release artifacts ship the vendored and project licence texts (see `docs/releasing.md`), not the
licence file of every crate.

### MPL-2.0 crates

Five crates are MPL-2.0 (file-level copyleft): `nucleo-matcher` 0.3.1 and `spellbook` 0.4.2 (direct dependencies), and
`dwrote` 0.11.5, `option-ext` 0.2.0 and `cbindgen` 0.28.0 (through GPUI; `cbindgen` is a build tool and is not
linked into the app). All are used unmodified, as crates.io dependencies. Their source is available from the repositories below and from crates.io. The licence text is the `LICENSE` file in
each crate package (confirmed for `nucleo-matcher` and `spellbook`; the `license` field of all five is `MPL-2.0`).

- [nucleo-matcher](https://github.com/helix-editor/nucleo), used for the fuzzy matching in the pickers.
- [spellbook](https://github.com/helix-editor/spellbook), the spell-check engine.
- [dwrote](https://github.com/servo/dwrote-rs), [option-ext](https://github.com/soc/option-ext) and
  [cbindgen](https://github.com/mozilla/cbindgen).

### MongoDB driver

The database driver (`crates/driver`) reads MongoDB through the official
[`mongodb`](https://github.com/mongodb/mongo-rust-driver) 3.11.0 and [`bson`](https://github.com/mongodb/bson-rust) 3.1.0
crates (Apache-2.0), used unmodified. Their TLS backend brings two crates with notices of their own:

- [`aws-lc-rs`](https://github.com/aws/aws-lc-rs) 1.20.0 and `aws-lc-sys` 0.48.0, rustls's cryptography provider for the
  MongoDB connection. `aws-lc-sys` compiles the AWS-LC C library (derived from BoringSSL and OpenSSL) into the driver
  binary; its declared licence is `ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND
  (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)`, and the full texts with their copyright lines are the
  `LICENSE` file and the `aws-lc/LICENSE` file in the crate package.
- [`webpki-roots`](https://github.com/rustls/webpki-roots) 1.0.12, the Mozilla root certificate list, under
  CDLA-Permissive-2.0 (Community Data License Agreement – Permissive, version 2.0). It is compiled in because the
  crate's rustls backend requires it, but Dataflect never uses it: a MongoDB connection is verified against the
  profile's CA only.

## Icons

The interface glyphs in `crates/app/assets/icons/*.svg` are adapted from
[Tabler Icons](https://github.com/tabler/tabler-icons), MIT, Copyright (c) 2020–2026 Paweł Kuna.
Source revision: `85e870dbe8680c2d6deefd062122d30ef1544a41`. Outline glyphs use a normalized 1.65 px stroke on a 24 px grid.
The upstream licence is preserved in `crates/app/assets/TABLER-LICENSE`.
The logo in `crates/app/assets/brand` is the project's own and remains under the project licence.
The previous Lucide licence remains in `crates/app/assets/icons/LICENSE` for provenance.

### File icon sets

The file and folder icons of the four upstream icon themes (`crates/app/assets/file-icons/`, about 1,300 SVG files; not the
drawn `prism` and `line` folders, which are original) are a selection from
these open-source projects, all MIT. They are copied unmodified, except that Seti's single-colour icons get their colour
written into the file. Each project's licence, with its copyright line, is in `crates/app/assets/file-icons/LICENSES/` and
ships with every release.

- [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme) 5.40.0 (npm `material-icon-theme`),
  by Philipp Kief and contributors.
- [Catppuccin Icons](https://github.com/catppuccin/vscode-icons), Copyright (c) Catppuccin, in the Mocha and Latte palettes.
- [vscode-icons](https://github.com/vscode-icons/vscode-icons), by Roberto Huertas and contributors. Some icons depict
  trademarks of their owners (languages, frameworks, products); they are shown only to mark files of that kind.
- [Seti UI](https://github.com/jesseweed/seti-ui), by Jesse Weed.

## Themes

See `crates/theme/themes/README.md`. Palettes inspired by Dracula (MIT, Zeno Rocha), Nord (MIT, Sven Greb /
Arctic Ice Studio), Solarized (MIT, Copyright (c) 2011 Ethan Schoonover), One Dark (MIT, Copyright (c) 2016 GitHub
Inc., Atom) and GitHub Light / Primer (MIT, Copyright (c) 2018 GitHub Inc.). The licence files of Dracula,
Solarized, one-dark-syntax and primer/primitives were read from their GitHub repositories. Nord's licence was
confirmed only through the `license` field of its `package.json`.

Nord needs a caveat. The Nord repository's licence file was not read; only the `license` field of its
`package.json` says MIT.

The Midnight and Daylight themes are original palettes written for this project and are not derived from any other
theme. The Dataflect Prism and Dataflect Line file icon sets (`crates/app/assets/file-icons/prism` and `line`) are
original artwork for this project as well.

The following additional palettes are mapped onto Dataflect's colour roles, with selection, text and status colours
adjusted for contrast. They are adaptations, not exact copies of the upstream editor themes:

- Catppuccin Mocha: [Catppuccin palette](https://github.com/catppuccin/palette), MIT,
  Copyright (c) 2021 Catppuccin.
- Tokyo Night: [Tokyo Night](https://github.com/tokyo-night/tokyo-night-vscode-theme), MIT,
  Copyright (c) 2018-present Enkia.
- Gruvbox Dark: [Gruvbox](https://github.com/morhetz/gruvbox), by morhetz. The upstream README declares MIT/X11;
  the palette comes from `colors/gruvbox.vim`.
- GitHub Dark: [GitHub's VS Code theme](https://github.com/primer/github-vscode-theme) and Primer,
  MIT, Copyright (c) 2020 Primer; the Primer primitives attribution above also applies.
- Catppuccin Latte: the same [Catppuccin palette](https://github.com/catppuccin/palette) (`palette.json`, Latte flavor) and licence.
- Rosé Pine and Rosé Pine Dawn: [rose-pine/neovim](https://github.com/rose-pine/neovim) (`lua/rose-pine/palette.lua`), MIT,
  Copyright (c) 2023 Rosé Pine.
- Everforest Dark: [Everforest](https://github.com/sainnhe/everforest) (`palette.md`, dark, medium contrast), MIT,
  Copyright (c) 2019 sainnhe.
- Kanagawa Wave: [kanagawa.nvim](https://github.com/rebelot/kanagawa.nvim) (`lua/kanagawa/colors.lua`), MIT,
  Copyright (c) 2021 Tommaso Laurenzi.

The licence files of catppuccin/palette, rose-pine/neovim, sainnhe/everforest and rebelot/kanagawa.nvim were read from their
GitHub repositories (all MIT).

MIT permission and warranty notice for these palette adaptations:

```text
Copyright (c) 2021 Catppuccin
Copyright (c) 2018-present Enkia
Copyright (c) 2020 Primer
Copyright (c) 2023 Rosé Pine
Copyright (c) 2019 sainnhe
Copyright (c) 2021 Tommaso Laurenzi

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Spell-check dictionary

`crates/spell/dicts/en/` holds the `en_US` Hunspell dictionary derived from SCOWL (Spell Checker Oriented Word
Lists), version 2020.12.07, http://wordlist.sourceforge.net. Its licence and the credits for the word sources
are in `crates/spell/dicts/en/license`. Keep that file with the dictionary.

## Spell-check engine

[spellbook](https://github.com/helix-editor/spellbook) 0.4.2, MPL-2.0, used unmodified as a dependency. Its licence
is the `LICENSE` file in the crate; source is available from the repository above. See also "MPL-2.0 crates" above.

## Syntax highlighting

[tree-sitter](https://github.com/tree-sitter/tree-sitter) 0.27.1 (MIT) and these grammar crates, all MIT according
to their `Cargo.toml`:

bash, c, c-sharp, cpp, css, dockerfile, go, html, java, javascript, json, kotlin-ng, lua, make, md (markdown), php,
python, ruby, rust, sequel (SQL), swift, toml-ng, typescript, yaml.

The licence text of the runtime, `tree-sitter-language` and every grammar crate is in `crates/syntax/LICENSES/<crate>.txt`
(25 files, each with its own copyright line). Twelve crates ship no LICENSE file in the crates.io package: cpp, html,
java, json, kotlin-ng, lua, make, md, ruby, sequel, toml-ng and typescript. For those the text was taken from the
upstream repository at the release tag (`LICENSE`, or `LICENSE.md` for lua); for md the tag is v0.5.4, the version in
`Cargo.lock`. The other 13 were copied from the unpacked crates.io packages. The `license` field of each of these
crates is `MIT`.

Highlight queries: the grammar crates ship their own queries and the app uses them as they are, except for two
files in `crates/syntax/queries/`:

- `dockerfile.scm` is byte-for-byte identical to `queries/highlights.scm` of tree-sitter-dockerfile 0.2.0 (MIT,
  Copyright (c) 2021 Camden Cheek; compared with the crates.io package). The licence text is the one under
  `crates/syntax/grammars/dockerfile/LICENSE`.
- `kotlin.scm` is original to this project: it was written from the node types of tree-sitter-kotlin-ng, which ships
  no highlight query.

`crates/syntax/grammars/dockerfile/` contains `parser.c` and `scanner.c` from
[tree-sitter-dockerfile](https://github.com/camdencheek/tree-sitter-dockerfile) 0.2.0 (MIT, Copyright (c) 2021 Camden
Cheek), copied unchanged. The licence text is `crates/syntax/grammars/dockerfile/LICENSE`, fetched from the upstream
`v0.2.0` tag; see also `NOTICE` there.

## Tables taken from Go projects

The database driver (`crates/driver`) writes values byte for byte as the Go program it replaced did. Two of its tables
come from Go projects; no Go code ships:

- `crates/driver/src/tds_codepages.bin` is generated by `crates/driver/scripts/tds-codepages.py` from the
  `internal/cp` code page tables of [go-mssqldb](https://github.com/microsoft/go-mssqldb) v1.12.0 (BSD-3-Clause,
  Copyright (c) 2012 The Go Authors, Copyright (c) Microsoft Corporation). The licence is
  `crates/driver/LICENSES/go-mssqldb.txt`.
- The character ranges of `strconv.IsPrint` (`crates/driver/src/go_text.rs`) and of `unicode.IsControl` with the
  Cf, Zl and Zp classes (`refused_character` in `crates/driver/src/browse.rs`) were generated from the tables of Go 1.27
  (BSD-3-Clause, Copyright 2009 The Go Authors). The licence is `crates/driver/LICENSES/go.txt`.

## Bundled C and C++ code

The database driver (`crates/driver`, the `dataflect-database-driver` binary; not the app) compiles in the source of
[DuckDB](https://github.com/duckdb/duckdb) v2.0.1 through the `libduckdb-sys` crate's `bundled` feature, to read
DuckDB files. DuckDB is MIT, Copyright 2021-2026 Stichting DuckDB Foundation; its licence is the `LICENSE` file of the
`libduckdb-sys` package on crates.io. The amalgamated source includes code from other projects, kept in DuckDB's
`third_party/` tree under their own permissive licences (as DuckDB's repository lists them): brotli, concurrentqueue,
fast_float, fastpforlib, fmt, fsst, httplib, hyperloglog, jaro_winkler, lz4, mbedtls, miniz, parquet, pcg, pdqsort,
re2, ska_sort, skiplist, snappy, tdigest, thrift, utf8proc, vergesort, yyjson and zstd. Only the `json` extension is
linked in; the driver opens files with network access, file access beyond the file itself and extension loading
turned off (`docs/design/2026-12-22-duckdb.md`).

## Vendored code

- `vendor/gpui/`: GPUI 0.2.2 from Zed Industries, Apache-2.0, Copyright 2022 - 2025 Zed Industries, Inc., with local
  patches listed in `vendor/gpui/PATCHES.md`. The licence is `vendor/gpui/LICENSE-APACHE`.
- `vendor/xattr/`: xattr 0.2.3 by Steven Allen, MIT or Apache-2.0, with a one-line Linux patch. Licences are
  `vendor/xattr/LICENSE-MIT` and `vendor/xattr/LICENSE-APACHE`.
- `vendor/tokio-postgres/`: tokio-postgres 0.7.19 by Steven Fackler, MIT or Apache-2.0, with two added functions that
  send text or NULL parameters and ask for each result column in its own format, listed in `vendor/tokio-postgres/PATCH.md`. Licences are
  `vendor/tokio-postgres/LICENSE-MIT` and `vendor/tokio-postgres/LICENSE-APACHE`.
