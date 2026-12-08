# Upstream relationship

This repository is a **fork** of [rufin-app/rufin](https://github.com/rufin-app/rufin) (GPL-3.0+)
that adds [musid-dli](https://crates.io/crates/musid-dli) as a streaming source.

## Baseline

| | |
|---|---|
| Upstream | `https://github.com/rufin-app/rufin` |
| Forked from commit | `55d944fe` ("Merge pull request #1866 from weblate/weblate-rufin-app", 2026-12-07) |
| Upstream activity at fork time | 635 commits / 30 days, 1874 commits / 90 days |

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

Adding `SourceKind::Musid` also forces a branch on all 13 `Implementation` matches in
`crates/sources/src/source.rs`, which is where most of this fork's deletions land. Upstream
has no third-party source plugin mechanism — `crates/sources/src/lib.rs` hardcodes
`mod listen_moe`-style submodules and `SourceKind` is a closed enum — so "make it an
upstream-acceptable plugin" is not an option.

## Cherry-pick policy

Upstream is a **cherry-pick source only**, whitelisted to the paths this fork does not
restructure and that decide whether audio actually comes out:

- `crates/playback-gstreamer/`
- `crates/audio-processing/`
- `crates/library/src/catalog/`

Everything else is fork-owned. Do not merge upstream wholesale.
