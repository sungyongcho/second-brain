# Third-Party Notices

Second Brain is released under the [MIT License](LICENSE). It bundles one font and is built from
third-party Rust crates, each under its own license. This file lists them. The crate list is
derived from `Cargo.lock`; a test (`crates/second-brain/tests/docs.rs`) fails when a locked
package is missing from the table below.

## Bundled assets

### Courier Prime (font)

`crates/sb-ui/assets/courier-prime-400.woff2` is Courier Prime Regular, embedded in the binary and
served by the local viewer (`second-brain ui`).

- Copyright 2015 The Courier Prime Project Authors
  (https://github.com/quoteunquoteapps/CourierPrime).
- Licensed under the SIL Open Font License, Version 1.1. The full license text ships next to the
  font in [`crates/sb-ui/assets/OFL.txt`](crates/sb-ui/assets/OFL.txt) and is served by the viewer
  at `/static/OFL.txt`.

No icon set is bundled; the viewer's interface uses text only.

## Native code compiled into the binary

- **SQLite** (default build): compiled from the amalgamation bundled with `libsqlite3-sys`
  (`rusqlite` feature `bundled`). SQLite is in the public domain.
- **Oniguruma** (`embed` feature only): compiled from the sources bundled with `onig_sys`, used by
  the `tokenizers` crate. BSD 2-Clause License, Copyright (c) 2002-2021 K.Kosako.

## Downloaded only with `--features embed`

The default build downloads nothing at build or run time. With `--features embed`:

- **ONNX Runtime** prebuilt libraries are downloaded by `ort-sys` at build time for supported
  targets (Linux glibc x86_64/aarch64, Apple Silicon macOS). ONNX Runtime is MIT licensed,
  Copyright (c) Microsoft Corporation.
- **`multilingual-e5-small`** model files are downloaded from Hugging Face by `fastembed` /
  `hf-hub` into the state directory's model cache only by `second-brain embed-pending` (never with
  `--offline`). Searches load an already-cached model and never download. The model is published
  under the MIT License by its authors. Model files are never redistributed in this repository or
  in the binary.

## Rust crates

`Cargo.lock` pins 299 third-party crates. Scope, measured with `cargo tree` on
`x86_64-unknown-linux-gnu`:

- **default**: compiled into the default build (113 crates);
- **embed**: compiled only with `--features embed` (89 crates);
- **other**: locked but not compiled into a Linux build: other targets (Windows, WebAssembly,
  Redox, UEFI), optional features left off, or development-only crates (97 crates).

Every crate permits redistribution under this project's MIT License. Where a crate offers a choice
(`MIT OR Apache-2.0` and similar), Second Brain uses it under MIT or Apache-2.0. Points worth
knowing:

- `option-ext` (embed only) is MPL-2.0, a file-level copyleft; it is used unmodified, and its
  source is available from crates.io.
- `webpki-roots` (embed only) carries the Mozilla root certificate list under
  CDLA-Permissive-2.0.
- `ring` (embed only) is `Apache-2.0 AND ISC`; `rustls-webpki`, `untrusted` and `hmac-sha256`
  (embed only) are ISC; `subtle` (embed only) is BSD-3-Clause.
- `matchit` (default) includes BSD-3-Clause portions; `unicode-ident`,
  `unicode-normalization` and the ICU4X crates include data under Unicode-3.0.
- `r-efi` offers LGPL-2.1-or-later only as one alternative to MIT or Apache-2.0 and is not
  compiled into a Linux build.

### License summary: default build

| License expression | Crates |
|---|---|
| `MIT OR Apache-2.0` | 66 |
| `MIT` | 23 |
| `Apache-2.0 OR MIT` | 8 |
| `MIT/Apache-2.0` | 5 |
| `(MIT OR Apache-2.0) AND Unicode-3.0` | 2 |
| `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | 2 |
| `Unlicense OR MIT` | 2 |
| `Apache-2.0` | 1 |
| `Apache-2.0 OR BSL-1.0` | 1 |
| `MIT AND BSD-3-Clause` | 1 |
| `Zlib` | 1 |
| `Zlib OR Apache-2.0 OR MIT` | 1 |

### License summary: added by `--features embed`

| License expression | Crates |
|---|---|
| `MIT OR Apache-2.0` | 45 |
| `MIT` | 12 |
| `Apache-2.0` | 7 |
| `MIT/Apache-2.0` | 7 |
| `Apache-2.0 OR MIT` | 3 |
| `ISC` | 3 |
| `Apache-2.0 OR MIT OR Zlib` | 2 |
| `0BSD OR MIT OR Apache-2.0` | 1 |
| `Apache-2.0 / MIT` | 1 |
| `Apache-2.0 AND ISC` | 1 |
| `Apache-2.0 OR ISC OR MIT` | 1 |
| `Apache-2.0/MIT` | 1 |
| `BSD-2-Clause OR Apache-2.0 OR MIT` | 1 |
| `BSD-3-Clause` | 1 |
| `CDLA-Permissive-2.0` | 1 |
| `MIT OR Zlib OR Apache-2.0` | 1 |
| `MPL-2.0` | 1 |

### License summary: locked, not compiled on Linux

| License expression | Crates |
|---|---|
| `MIT OR Apache-2.0` | 53 |
| `Unicode-3.0` | 18 |
| `MIT` | 10 |
| `Apache-2.0 OR MIT` | 7 |
| `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | 3 |
| `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | 2 |
| `Apache-2.0 OR ISC OR MIT` | 1 |
| `BSD-2-Clause OR Apache-2.0 OR MIT` | 1 |
| `MIT OR Apache-2.0 OR Zlib` | 1 |
| `Zlib` | 1 |

### Full crate list

| Crate | Version | License | Scope |
|---|---|---|---|
| `adler2` | 2.0.1 | 0BSD OR MIT OR Apache-2.0 | embed |
| `ahash` | 0.8.14 | MIT OR Apache-2.0 | embed |
| `aho-corasick` | 1.1.5 | Unlicense OR MIT | default |
| `allocator-api2` | 0.2.21 | MIT OR Apache-2.0 | embed |
| `anstream` | 1.0.0 | MIT OR Apache-2.0 | default |
| `anstyle` | 1.0.14 | MIT OR Apache-2.0 | default |
| `anstyle-parse` | 1.0.0 | MIT OR Apache-2.0 | default |
| `anstyle-query` | 1.1.5 | MIT OR Apache-2.0 | default |
| `anstyle-wincon` | 3.0.11 | MIT OR Apache-2.0 | other |
| `anyhow` | 1.0.105 | MIT OR Apache-2.0 | embed |
| `arraydeque` | 0.5.1 | MIT/Apache-2.0 | default |
| `atomic-waker` | 1.1.2 | Apache-2.0 OR MIT | default |
| `autocfg` | 1.5.1 | Apache-2.0 OR MIT | default |
| `axum` | 0.8.9 | MIT | default |
| `axum-core` | 0.5.6 | MIT | default |
| `base64` | 0.13.1 | MIT/Apache-2.0 | embed |
| `base64` | 0.22.1 | MIT OR Apache-2.0 | other |
| `base64` | 0.23.1 | MIT OR Apache-2.0 | embed |
| `bit-set` | 0.8.0 | Apache-2.0 OR MIT | default |
| `bit-vec` | 0.8.0 | Apache-2.0 OR MIT | default |
| `bitflags` | 2.13.2 | MIT OR Apache-2.0 | default |
| `block-buffer` | 0.12.1 | MIT OR Apache-2.0 | default |
| `bumpalo` | 3.20.4 | MIT OR Apache-2.0 | other |
| `bytes` | 1.12.2 | MIT | default |
| `castaway` | 0.2.4 | MIT | embed |
| `cc` | 1.12.0 | MIT OR Apache-2.0 | default |
| `cfg-if` | 1.0.5 | MIT OR Apache-2.0 | default |
| `cfg_aliases` | 0.2.2 | MIT | other |
| `chacha20` | 0.10.2 | MIT OR Apache-2.0 | other |
| `clap` | 4.6.10 | MIT OR Apache-2.0 | default |
| `clap_builder` | 4.6.10 | MIT OR Apache-2.0 | default |
| `clap_derive` | 4.6.9 | MIT OR Apache-2.0 | default |
| `clap_lex` | 1.1.2 | MIT OR Apache-2.0 | default |
| `colorchoice` | 1.0.5 | MIT OR Apache-2.0 | default |
| `compact_str` | 0.9.1 | MIT | embed |
| `console` | 0.16.6 | MIT | embed |
| `const-oid` | 0.10.3 | Apache-2.0 OR MIT | default |
| `cookie` | 0.18.3 | MIT OR Apache-2.0 | other |
| `cookie_store` | 0.22.1 | MIT OR Apache-2.0 | other |
| `cpufeatures` | 0.3.1 | MIT OR Apache-2.0 | default |
| `crc32fast` | 1.5.6 | MIT OR Apache-2.0 | embed |
| `crossbeam-deque` | 0.8.8 | MIT OR Apache-2.0 | embed |
| `crossbeam-epoch` | 0.9.21 | MIT OR Apache-2.0 | embed |
| `crossbeam-utils` | 0.8.23 | MIT OR Apache-2.0 | embed |
| `crypto-common` | 0.2.2 | MIT OR Apache-2.0 | default |
| `darling` | 0.20.11 | MIT | embed |
| `darling_core` | 0.20.11 | MIT | embed |
| `darling_macro` | 0.20.11 | MIT | embed |
| `dary_heap` | 0.3.9 | MIT OR Apache-2.0 | embed |
| `deranged` | 0.5.9 | MIT OR Apache-2.0 | other |
| `derive_builder` | 0.20.2 | MIT OR Apache-2.0 | embed |
| `derive_builder_core` | 0.20.2 | MIT OR Apache-2.0 | embed |
| `derive_builder_macro` | 0.20.2 | MIT OR Apache-2.0 | embed |
| `digest` | 0.11.3 | MIT OR Apache-2.0 | default |
| `dirs` | 6.0.0 | MIT OR Apache-2.0 | embed |
| `dirs-sys` | 0.5.0 | MIT OR Apache-2.0 | embed |
| `displaydoc` | 0.2.7 | MIT OR Apache-2.0 | other |
| `document-features` | 0.2.12 | MIT OR Apache-2.0 | other |
| `either` | 1.19.0 | MIT OR Apache-2.0 | embed |
| `encode_unicode` | 1.0.0 | Apache-2.0 OR MIT | other |
| `equivalent` | 1.0.3 | Apache-2.0 OR MIT | embed |
| `errno` | 0.3.15 | MIT OR Apache-2.0 | default |
| `esaxx-rs` | 0.1.10 | Apache-2.0 | embed |
| `fallible-iterator` | 0.3.0 | MIT/Apache-2.0 | default |
| `fallible-streaming-iterator` | 0.1.9 | MIT/Apache-2.0 | default |
| `fancy-regex` | 0.20.2 | MIT | default |
| `fastembed` | 5.17.4 | Apache-2.0 | embed |
| `fastrand` | 2.5.0 | Apache-2.0 OR MIT | default |
| `find-msvc-tools` | 0.1.16 | MIT OR Apache-2.0 | default |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 | embed |
| `fnv` | 1.0.7 | Apache-2.0 / MIT | embed |
| `foldhash` | 0.2.0 | Zlib | default |
| `form_urlencoded` | 1.2.3 | MIT OR Apache-2.0 | default |
| `futures-channel` | 0.3.34 | MIT OR Apache-2.0 | other |
| `futures-core` | 0.3.34 | MIT OR Apache-2.0 | default |
| `futures-io` | 0.3.34 | MIT OR Apache-2.0 | other |
| `futures-macro` | 0.3.34 | MIT OR Apache-2.0 | other |
| `futures-sink` | 0.3.34 | MIT OR Apache-2.0 | other |
| `futures-task` | 0.3.34 | MIT OR Apache-2.0 | default |
| `futures-util` | 0.3.34 | MIT OR Apache-2.0 | default |
| `getrandom` | 0.2.17 | MIT OR Apache-2.0 | embed |
| `getrandom` | 0.3.4 | MIT OR Apache-2.0 | embed |
| `getrandom` | 0.4.3 | MIT OR Apache-2.0 | default |
| `hashbrown` | 0.16.1 | MIT OR Apache-2.0 | embed |
| `hashbrown` | 0.17.2 | MIT OR Apache-2.0 | default |
| `heck` | 0.5.0 | MIT OR Apache-2.0 | default |
| `hf-hub` | 0.5.0 | Apache-2.0 | embed |
| `hmac-sha256` | 1.1.15 | ISC | embed |
| `http` | 1.5.0 | MIT OR Apache-2.0 | default |
| `http-body` | 1.1.0 | MIT | default |
| `http-body-util` | 0.1.5 | MIT | default |
| `httparse` | 1.10.1 | MIT OR Apache-2.0 | default |
| `httpdate` | 1.0.3 | MIT OR Apache-2.0 | default |
| `hybrid-array` | 0.4.15 | MIT OR Apache-2.0 | default |
| `hyper` | 1.12.0 | MIT | default |
| `hyper-rustls` | 0.27.10 | Apache-2.0 OR ISC OR MIT | other |
| `hyper-util` | 0.1.21 | MIT | default |
| `icu_collections` | 2.4.0 | Unicode-3.0 | other |
| `icu_locale_core` | 2.4.0 | Unicode-3.0 | other |
| `icu_normalizer` | 2.4.0 | Unicode-3.0 | other |
| `icu_normalizer_data` | 2.4.0 | Unicode-3.0 | other |
| `icu_properties` | 2.4.0 | Unicode-3.0 | other |
| `icu_properties_data` | 2.4.0 | Unicode-3.0 | other |
| `icu_provider` | 2.4.0 | Unicode-3.0 | other |
| `ident_case` | 1.0.1 | MIT/Apache-2.0 | embed |
| `idna` | 1.1.0 | MIT OR Apache-2.0 | other |
| `idna_adapter` | 1.2.2 | Apache-2.0 OR MIT | other |
| `include_dir` | 0.7.4 | MIT | default |
| `include_dir_macros` | 0.7.4 | MIT | default |
| `indexmap` | 2.14.2 | Apache-2.0 OR MIT | other |
| `indicatif` | 0.18.6 | MIT | embed |
| `ipnet` | 2.12.2 | MIT OR Apache-2.0 | other |
| `is_terminal_polyfill` | 1.70.2 | MIT OR Apache-2.0 | default |
| `itertools` | 0.14.0 | MIT OR Apache-2.0 | embed |
| `itoa` | 1.0.19 | MIT OR Apache-2.0 | default |
| `js-sys` | 0.3.107 | MIT OR Apache-2.0 | other |
| `libc` | 0.2.191 | MIT OR Apache-2.0 | default |
| `libredox` | 0.1.25 | MIT | other |
| `libsqlite3-sys` | 0.40.0 | MIT | default |
| `linux-raw-sys` | 0.12.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | default |
| `litemap` | 0.8.3 | Unicode-3.0 | other |
| `litrs` | 1.0.1 | MIT OR Apache-2.0 | other |
| `log` | 0.4.35 | MIT OR Apache-2.0 | embed |
| `lru-slab` | 0.1.3 | MIT OR Apache-2.0 OR Zlib | other |
| `lzma-rust2` | 0.15.8 | Apache-2.0 | embed |
| `macro_rules_attribute` | 0.2.3 | Apache-2.0 OR MIT OR Zlib | embed |
| `macro_rules_attribute-proc_macro` | 0.2.3 | Apache-2.0 OR MIT OR Zlib | embed |
| `matchit` | 0.8.4 | MIT AND BSD-3-Clause | default |
| `matrixmultiply` | 0.3.11 | MIT/Apache-2.0 | embed |
| `memchr` | 2.8.3 | Unlicense OR MIT | default |
| `mime` | 0.3.18 | MIT OR Apache-2.0 | default |
| `minimal-lexical` | 0.2.1 | MIT/Apache-2.0 | embed |
| `miniz_oxide` | 0.9.1 | MIT OR Zlib OR Apache-2.0 | embed |
| `mio` | 1.2.5 | MIT | default |
| `monostate` | 0.1.18 | MIT OR Apache-2.0 | embed |
| `monostate-impl` | 0.1.18 | MIT OR Apache-2.0 | embed |
| `ndarray` | 0.17.2 | MIT OR Apache-2.0 | embed |
| `nom` | 7.1.3 | MIT | embed |
| `num-complex` | 0.4.6 | MIT OR Apache-2.0 | embed |
| `num-conv` | 0.2.2 | MIT OR Apache-2.0 | other |
| `num-integer` | 0.1.47 | MIT OR Apache-2.0 | embed |
| `num-traits` | 0.2.19 | MIT OR Apache-2.0 | default |
| `once_cell` | 1.21.4 | MIT OR Apache-2.0 | default |
| `once_cell_polyfill` | 1.70.2 | MIT OR Apache-2.0 | other |
| `onig` | 6.5.3 | MIT | embed |
| `onig_sys` | 69.9.3 | MIT | embed |
| `option-ext` | 0.2.0 | MPL-2.0 | embed |
| `ort` | 2.0.0-rc.13 | MIT OR Apache-2.0 | embed |
| `ort-sys` | 2.0.0-rc.13 | MIT OR Apache-2.0 | embed |
| `paste` | 1.0.15 | MIT OR Apache-2.0 | embed |
| `pastey` | 0.2.3 | MIT OR Apache-2.0 | embed |
| `percent-encoding` | 2.3.2 | MIT OR Apache-2.0 | default |
| `pin-project-lite` | 0.2.18 | Apache-2.0 OR MIT | default |
| `pkg-config` | 0.3.34 | MIT OR Apache-2.0 | default |
| `portable-atomic` | 1.15.0 | Apache-2.0 OR MIT | embed |
| `portable-atomic-util` | 0.2.8 | Apache-2.0 OR MIT | other |
| `potential_utf` | 0.1.6 | Unicode-3.0 | other |
| `powerfmt` | 0.2.1 | MIT OR Apache-2.0 | other |
| `ppv-lite86` | 0.2.21 | MIT OR Apache-2.0 | embed |
| `proc-macro2` | 1.0.107 | MIT OR Apache-2.0 | default |
| `pulldown-cmark` | 0.13.6 | MIT | default |
| `quinn` | 0.11.12 | MIT OR Apache-2.0 | other |
| `quinn-proto` | 0.11.19 | MIT OR Apache-2.0 | other |
| `quinn-udp` | 0.5.16 | MIT OR Apache-2.0 | other |
| `quote` | 1.0.47 | MIT OR Apache-2.0 | default |
| `r-efi` | 5.3.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | other |
| `r-efi` | 6.0.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | other |
| `rand` | 0.10.4 | MIT OR Apache-2.0 | other |
| `rand` | 0.9.5 | MIT OR Apache-2.0 | embed |
| `rand_chacha` | 0.9.0 | MIT OR Apache-2.0 | embed |
| `rand_core` | 0.10.1 | MIT OR Apache-2.0 | other |
| `rand_core` | 0.9.5 | MIT OR Apache-2.0 | embed |
| `rand_pcg` | 0.10.3 | MIT OR Apache-2.0 | other |
| `rawpointer` | 0.2.1 | MIT/Apache-2.0 | embed |
| `rayon` | 1.12.0 | MIT OR Apache-2.0 | embed |
| `rayon-cond` | 0.4.0 | Apache-2.0/MIT | embed |
| `rayon-core` | 1.13.0 | MIT OR Apache-2.0 | embed |
| `redox_users` | 0.5.3 | MIT | other |
| `regex` | 1.13.2 | MIT OR Apache-2.0 | default |
| `regex-automata` | 0.4.19 | MIT OR Apache-2.0 | default |
| `regex-syntax` | 0.8.12 | MIT OR Apache-2.0 | default |
| `reqwest` | 0.12.28 | MIT OR Apache-2.0 | other |
| `ring` | 0.17.14 | Apache-2.0 AND ISC | embed |
| `rusqlite` | 0.43.0 | MIT | default |
| `rustc-hash` | 2.1.3 | Apache-2.0 OR MIT | other |
| `rustix` | 1.1.6 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | default |
| `rustls` | 0.23.46 | Apache-2.0 OR ISC OR MIT | embed |
| `rustls-pki-types` | 1.16.0 | MIT OR Apache-2.0 | embed |
| `rustls-webpki` | 0.103.17 | ISC | embed |
| `rustversion` | 1.0.23 | MIT OR Apache-2.0 | default |
| `ryu` | 1.0.23 | Apache-2.0 OR BSL-1.0 | default |
| `safetensors` | 0.8.0 | Apache-2.0 | embed |
| `saphyr-parser` | 0.4.1 | MIT OR Apache-2.0 | default |
| `serde` | 1.0.229 | MIT OR Apache-2.0 | default |
| `serde_core` | 1.0.229 | MIT OR Apache-2.0 | default |
| `serde_derive` | 1.0.229 | MIT OR Apache-2.0 | default |
| `serde_json` | 1.0.154 | MIT OR Apache-2.0 | default |
| `serde_path_to_error` | 0.1.20 | MIT OR Apache-2.0 | default |
| `serde_spanned` | 1.1.3 | MIT OR Apache-2.0 | default |
| `serde_urlencoded` | 0.7.1 | MIT/Apache-2.0 | default |
| `sha1` | 0.11.0 | MIT OR Apache-2.0 | default |
| `sha2` | 0.11.2 | MIT OR Apache-2.0 | default |
| `shlex` | 2.0.1 | MIT OR Apache-2.0 | default |
| `signal-hook-registry` | 1.4.8 | MIT OR Apache-2.0 | default |
| `simd-adler32` | 0.3.10 | MIT | embed |
| `slab` | 0.4.12 | MIT | default |
| `smallvec` | 1.16.6 | MIT OR Apache-2.0 | default |
| `socket2` | 0.6.5 | MIT OR Apache-2.0 | default |
| `spm_precompiled` | 0.1.4 | Apache-2.0 | embed |
| `stable_deref_trait` | 1.2.1 | MIT OR Apache-2.0 | other |
| `static_assertions` | 1.1.0 | MIT OR Apache-2.0 | embed |
| `strsim` | 0.11.1 | MIT | default |
| `subtle` | 2.6.1 | BSD-3-Clause | embed |
| `syn` | 2.0.119 | MIT OR Apache-2.0 | embed |
| `syn` | 3.0.10 | MIT OR Apache-2.0 | default |
| `sync_wrapper` | 1.0.2 | Apache-2.0 | default |
| `synstructure` | 0.14.0 | MIT | other |
| `tempfile` | 3.27.0 | MIT OR Apache-2.0 | default |
| `thiserror` | 2.0.21 | MIT OR Apache-2.0 | default |
| `thiserror-impl` | 2.0.21 | MIT OR Apache-2.0 | default |
| `time` | 0.3.55 | MIT OR Apache-2.0 | other |
| `time-core` | 0.1.9 | MIT OR Apache-2.0 | other |
| `time-macros` | 0.2.32 | MIT OR Apache-2.0 | other |
| `tinystr` | 0.8.5 | Unicode-3.0 | other |
| `tinyvec` | 1.13.3 | Zlib OR Apache-2.0 OR MIT | default |
| `tokenizers` | 0.22.2 | Apache-2.0 | embed |
| `tokio` | 1.54.1 | MIT | default |
| `tokio-macros` | 2.7.2 | MIT | default |
| `tokio-rustls` | 0.26.6 | MIT OR Apache-2.0 | other |
| `tokio-util` | 0.7.20 | MIT | other |
| `toml` | 1.2.2+spec-1.1.0 | MIT OR Apache-2.0 | default |
| `toml_datetime` | 1.1.3+spec-1.1.0 | MIT OR Apache-2.0 | default |
| `toml_parser` | 1.1.6+spec-1.1.0 | MIT OR Apache-2.0 | default |
| `toml_writer` | 1.2.0+spec-1.1.0 | MIT OR Apache-2.0 | default |
| `tower` | 0.5.3 | MIT | default |
| `tower-http` | 0.6.11 | MIT | other |
| `tower-layer` | 0.3.3 | MIT | default |
| `tower-service` | 0.3.3 | MIT | default |
| `tracing` | 0.1.44 | MIT | other |
| `tracing-core` | 0.1.36 | MIT | other |
| `try-lock` | 0.2.5 | MIT | other |
| `typenum` | 1.20.1 | MIT OR Apache-2.0 | default |
| `unicase` | 2.10.0 | MIT OR Apache-2.0 | default |
| `unicode-ident` | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 | default |
| `unicode-normalization` | 0.1.26 | (MIT OR Apache-2.0) AND Unicode-3.0 | default |
| `unicode-normalization-alignments` | 0.1.12 | MIT/Apache-2.0 | embed |
| `unicode-segmentation` | 1.13.3 | MIT OR Apache-2.0 | embed |
| `unicode-width` | 0.2.3 | MIT OR Apache-2.0 | embed |
| `unicode_categories` | 0.1.1 | MIT OR Apache-2.0 | embed |
| `unit-prefix` | 0.5.2 | MIT | embed |
| `untrusted` | 0.9.0 | ISC | embed |
| `ureq` | 3.5.2 | MIT OR Apache-2.0 | embed |
| `ureq-proto` | 0.7.1 | MIT OR Apache-2.0 | embed |
| `url` | 2.5.9 | MIT OR Apache-2.0 | other |
| `utf8-zero` | 0.8.1 | MIT OR Apache-2.0 | embed |
| `utf8_iter` | 1.1.0 | Apache-2.0 OR MIT | other |
| `utf8parse` | 0.2.2 | Apache-2.0 OR MIT | default |
| `utf_types` | 1.0.0 | Apache-2.0 OR MIT | other |
| `vcpkg` | 0.2.15 | MIT/Apache-2.0 | default |
| `version_check` | 0.9.5 | MIT/Apache-2.0 | embed |
| `want` | 0.3.2 | MIT | other |
| `wasi` | 0.11.1+wasi-snapshot-preview1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | other |
| `wasip2` | 1.0.4+wasi-0.2.12 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | other |
| `wasm-bindgen` | 0.2.130 | MIT OR Apache-2.0 | other |
| `wasm-bindgen-futures` | 0.4.80 | MIT OR Apache-2.0 | other |
| `wasm-bindgen-macro` | 0.2.130 | MIT OR Apache-2.0 | other |
| `wasm-bindgen-macro-support` | 0.2.130 | MIT OR Apache-2.0 | other |
| `wasm-bindgen-shared` | 0.2.130 | MIT OR Apache-2.0 | other |
| `wasm-streams` | 0.4.2 | MIT OR Apache-2.0 | other |
| `web-sys` | 0.3.107 | MIT OR Apache-2.0 | other |
| `web-time` | 1.1.0 | MIT OR Apache-2.0 | other |
| `webpki-roots` | 1.0.12 | CDLA-Permissive-2.0 | embed |
| `windows-link` | 0.2.1 | MIT OR Apache-2.0 | other |
| `windows-sys` | 0.52.0 | MIT OR Apache-2.0 | other |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 | other |
| `windows-targets` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_aarch64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_aarch64_msvc` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_i686_gnu` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_i686_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_i686_msvc` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_x86_64_gnu` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_x86_64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 | other |
| `windows_x86_64_msvc` | 0.52.6 | MIT OR Apache-2.0 | other |
| `winnow` | 1.0.5 | MIT | default |
| `wit-bindgen` | 0.57.1 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | other |
| `writeable` | 0.6.4 | Unicode-3.0 | other |
| `yoke` | 0.8.4 | Unicode-3.0 | other |
| `yoke-derive` | 0.8.4 | Unicode-3.0 | other |
| `zerocopy` | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT | embed |
| `zerocopy-derive` | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT | other |
| `zerofrom` | 0.1.8 | Unicode-3.0 | other |
| `zerofrom-derive` | 0.1.8 | Unicode-3.0 | other |
| `zeroize` | 1.9.2 | Apache-2.0 OR MIT | embed |
| `zerotrie` | 0.2.5 | Unicode-3.0 | other |
| `zerovec` | 0.11.9 | Unicode-3.0 | other |
| `zerovec-derive` | 0.11.7 | Unicode-3.0 | other |
| `zlib-rs` | 0.6.9 | Zlib | other |
| `zmij` | 1.0.23 | MIT | default |

Each crate's license text is distributed with its source on crates.io
(`https://crates.io/crates/<name>/<version>`).
