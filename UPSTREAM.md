# Upstream relationship

This repository is a **fork** of [rufin-app/rufin](https://github.com/rufin-app/rufin) (GPL-3.0+)
that adds [musid-dli](https://crates.io/crates/musid-dli) as a streaming source and shows itself
as Musid.

## Baseline

| | |
|---|---|
| Upstream | `https://github.com/rufin-app/rufin` |
| Forked from commit | `55d944fe` ("Merge pull request #1866 from weblate/weblate-rufin-app", 2026-12-07) |
| Last merged | `origin/master` at `cc1a933c9` ("release: publish prep for v0.23.0 (#2263)", 2026-12-20) |
| What that merge brought | 101 commits since `7a9c1a9ee`: Luau plugins, offline mode, multiple local paths per server library, playback and casting changes, and translations |

## Why a fork instead of tracking upstream

Measured at fork time, on the files this fork changes:

| file | upstream commits (90 days) |
|---|---|
| `crates/rufin-core/src/source/mod.rs` | 124 |
| `crates/sources/src/source.rs` | 89 |
| `crates/rufin-core/src/settings/layout.rs` | 34 |
| `crates/sources/src/lib.rs` | 33 |
| `crates/playback-gstreamer/src/pipeline.rs` | 29 |
| `crates/rufin-core/src/runtime/source.rs` | 25 |
| `crates/sources/src/config.rs` | 20 |
| `crates/rufin-core/src/settings/sidebar.rs` | 17 |

Musid remains a native source: `SourceKind::Musid` and its `Implementation` arms preserve its
aggregated providers, discovery pages, and `TrackStore` behavior. Rufin 0.23.0 also accepts Luau
plugins for services and drives. Keep those separate from both the native source and its optional
LX Music scripts.

## How upstream is taken in

Upstream `master` is **merged whole**, on a branch of its own, and the merge is resolved by hand.

Until 2026-12-19 this file asked for the opposite: upstream as a cherry-pick source only, limited
to `crates/playback-gstreamer/`, `crates/audio-processing/` and `crates/library/src/catalog/`.
That was measured and dropped. The commits it meant to take (bit-perfect playback #1917 and the
28 playback pull requests after it) change 20488 lines in those three paths, and they do not
compile on their own: #1917 alone touches 112 files, among them the `playback` trait crate, the
`library` schema and its migrations, `rufin-core`'s playback state and settings, and every client.
A path-limited copy has no closure that builds, while the whole merge conflicted in 47 files, all
but a handful of them the same few kinds every time.

## Where a merge conflicts, and how it is resolved

- **The product's name.** `README.md`, `CMakeLists.txt`, `cmake/`, the build workflows, the issue
  templates, the metainfo file, `app-identity`, `windows-updater`, `about.rs` and
  `release_update.rs`. Take upstream's structure and name the product Musid again. What is
  installed keeps its identifiers: the app id `app.rufin.rufin`, the `rufin` binary, the
  `Rufin.Devel` bundle and project name, and the gettext domain. The update check and the Windows
  updater follow `emoeem/musid` and its `musid-vX.Y.Z` tags.
- **`crates/sources/src/source.rs`.** `SourceKind::Musid` adds an arm to each `Implementation`
  match; a new match from upstream gets its arm before it compiles.
- **`crates/playback-gstreamer/src/pipeline.rs`.** Keep the stream headers in the same
  `SourceSetup` snapshot as the URI's connection settings. The `source-setup` callbacks need
  the matching snapshot for initial playback, queued and gapless playback, and restarts.
- **`Cargo.lock`, `packaging/linux/Cargo.lock`.** Take upstream's and let Cargo resolve them again
  (`cargo metadata --format-version 1 > /dev/null` in the root); the Flatpak generator then
  prunes the Linux lockfile from that resolution and regenerates the vendoring manifest.
- **`locales/*.po`.** Never merged by hand. First `python3 scripts/brand-builder-strings.py
  --ui-only`, which names the product Musid in the translatable strings of the `.ui` files
  upstream brought; then regenerate the template
  (`cargo run -p xtask -- generate i18n-template`); then run
  `scripts/merge_catalogs.py . <merge-base> <fork-head> origin/master`, which builds each
  catalog entry by entry from the fork's, upstream's and the base's. A message is looked up
  under both spellings of the product's name, because the fork's builder strings say Musid where
  upstream's say Rufin.
- **Release pipeline.** `macos-build.yml` builds Apple-silicon packages only, matching upstream's
  removal of the Intel macOS leg (#2137). Homebrew moved Intel x86_64 to Tier 3 in September 2026
  and no longer provides bottles for macOS 15 Intel, so `brew install` builds the whole stack from
  source (CMake, LLVM and GStreamer take hours). `musid-release.yml` is the fork's own; upstream's
  `release.yml` and `nightly.yml` do not run here, since they trigger on `v*` tags and on a
  schedule forks do not start.

## What every change must keep

1. A stream's request headers (`ResolvedStream::headers()`) reach the HTTP source on every path
   that opens a stream: the playback pipeline's `source-setup`, `audio-processing` (decode,
   transcode, video frames), `downloads/track_download.rs`, `playback-cast/src/relay.rs` and
   the range reader used to probe the next track. Several services refuse requests without
   them.
2. `Track.extra` (the stream address, lyrics and hashes that KuGou, QQ Music, Migu and Jamendo
   read) is kept by the `TrackStore` sidecar (`<cache>/musid/tracks.json`), fed on every search,
   chart and playlist admission.
3. Manual offline mode also applies to Musid providers and LX network operations. Local
   settings and sign-out stay available.
4. The update check follows Musid's releases and never installs in place.

## Procedure

```bash
git fetch origin
git worktree add -b sync/upstream-<version> ../rufin-sync <development branch>
git -C ../rufin-sync merge --no-commit origin/master  # resolve as above
git -C ../rufin-sync checkout --theirs -- locales/   # until the catalogs are rebuilt
cd ../rufin-sync
python3 scripts/brand-builder-strings.py --ui-only
cargo metadata --format-version 1 > /dev/null
just generate
langs=()
for catalog in locales/*.po; do
  lang=${catalog##*/}
  langs+=("${lang%.po}")
done
python3 scripts/merge_catalogs.py . "$(git merge-base HEAD MERGE_HEAD)" HEAD MERGE_HEAD "${langs[@]}"
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo check --locked -p rufin-core --features bindings
```
