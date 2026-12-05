<p align="center"><img src="assets/xlr8_repo_banner.png" alt="xlr8" width="100%"></p>

# xlr8

**GitHub in a box.** One command mirrors any GitHub repo to your machine and serves an instant local viewer for commits, diffs, search and pull requests.

```
xlr8 owner/repo
```

- **Repeat views in ~0.1 ms.** Results are cached in memory and on disk, so they survive restarts.
- **First compare beats `git diff` on 7 of 8 benchmark ranges**, 1.1x to 2.6x on git's own internal time (16 threads, Windows 11). Caveats below.
- **Git-accurate.** Exact totals on synthetic ranges, within 0.15% of additions and 0.65% of deletions on real repos, identical rename pairs (29/29 on tokio).

## Install

Download a prebuilt binary from [Releases](https://github.com/Banshal-Yadav/xlr8/releases): Windows and Linux, x86_64 and aarch64. Unzip and run.

Or build from source:

```bash
git clone https://github.com/Banshal-Yadav/xlr8.git
cd xlr8
cargo build --release
```

Building needs [rustup](https://rustup.rs). Running needs `git` on your `PATH`, which xlr8 calls for cloning and syncing. The binary is ~4.5 MB.

## Usage

```
xlr8 owner/repo                 # open one repo (ephemeral port, browser opened)
xlr8 owner/repo --port 7782     # pin the port
xlr8 --serve --port 7782        # serve every previously opened repo
```

The port is ephemeral unless you pass `--port`; the URL is printed and opened. Mirrors live in the platform cache directory: `%LOCALAPPDATA%\xlr8` on Windows, `~/Library/Caches/xlr8` on macOS, `$XDG_CACHE_HOME/xlr8` (`~/.cache/xlr8`) elsewhere. A repo is mirrored once and synced on demand.

Flags: `--port <p>` (default: ephemeral), `--serve` (multi-repo), `--no-open`, `-V, --version`.

## What you get

- **Commits**: paginate, per-commit +/-, activity strip, author rank
- **Compare**: rename detection, edit-script diffs, windowed rendering
- **Search**: fuzzy path matching, in-repo grep, blob viewer
- **Pulls**: browse open PRs, click one for its files changed (`GITHUB_TOKEN` raises the rate limit)
- **Perf bar**: live latency sparkline, cache meter, RAM/CPU

<p align="center"><img src="assets/screenshot_commits.png" alt="Commits view" width="100%"></p>
<p align="center">
  <img src="assets/screenshot_compare.png" alt="Compare view" width="49%">
  <img src="assets/screenshot_code_search.png" alt="Code search" width="49%">
</p>

## Performance

Windows 11, Ryzen 7 7735HS (8C/16T), NVMe. Every xlr8 figure is a **median of 3 harness passes**: cold compare swings up to 2x between runs, so a single run is not quotable. `git` is `git diff --numstat -M` on the same packed mirror: **wall** includes ~28 ms of process spawn, **internal** is `GIT_TRACE_PERFORMANCE` (git's own work). Compare xlr8 against internal, that is the per-core number. Cold is a fresh process with all caches wiped; warm is 200 repeats over one keep-alive connection.

| Range | Files | git wall | git internal | xlr8 cold | cold, 1 thread | warm |
| -------------------------------- | ----- | -------- | ------------ | --------------- | -------------- | ------ |
| ripgrep 14.1..15.1 | 91 | 47 ms | 20 ms | 66 ms (0.3x) | 68 ms (0.3x) | 0.12 ms |
| ripgrep 0.1..15.2 | 252 | 68 ms | 39 ms | 28 ms (1.4x) | 45 ms (0.9x) | 0.13 ms |
| tokio 1.0..1.53 | 867 | 119 ms | 90 ms | 43 ms (2.1x) | 109 ms (0.8x) | 0.16 ms |
| libuv v1.0..v1.53 | 495 | 96 ms | 68 ms | 37 ms (1.8x) | 80 ms (0.8x) | 0.13 ms |
| stress, deep deltas (synthetic) | 2000 | 63 ms | 37 ms | 34 ms (1.1x) | 205 ms (0.2x) | 0.18 ms |
| 20k-line file (synthetic) | 2002 | 68 ms | 40 ms | 26 ms (1.5x) | 39 ms (1.0x) | 0.17 ms |
| +1M lines added (synthetic) | 2500 | 121 ms | 94 ms | 68 ms (1.4x) | 120 ms (0.8x) | 0.18 ms |
| +/-250k lines modified (synthetic) | 1250 | 107 ms | 81 ms | 31 ms (2.6x) | 88 ms (0.9x) | 0.17 ms |

Re-checked 2026-12-05 for the 0.2.5 size build: same-session interleaved runs found no regression (see docs/BENCHMARKS.md).

The `(x)` factors are **git internal divided by xlr8 cold**; above 1 means xlr8 is faster.

- **Repeats are free:** ~0.1 ms from memory, and compare results are also cached on disk by commit id.
- **Part of the first-view lead is git's ~28 ms process spawn**, which a running server never pays. Against internal time the margin is 1.1x to 2.6x, and on the smallest range (91 files) xlr8 loses outright: fixed repo-open cost is not amortized there.
- **Single-threaded (equal cores) xlr8 mostly loses:** 0.2x to 0.9x on seven ranges, within 4% on the 20k-line case. The cold margin is a parallel-diffing claim, not a per-core one.
- **Known weak spots:** small ranges, and single-threaded deep delta chains, where gix's pack reader has no match for git's C delta resolver.

Full tables and method: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

Also runs on Android via Termux (tested on a Snapdragon 695); those early numbers use an older harness and are not comparable.

## HTTP API

| Endpoint | Purpose |
| ------------------------------------------------ | ---------------------- |
| `GET /api/repos` | list mirrored repos |
| `POST /api/sync` | mirror or sync a repo |
| `GET /api/stats` | version, RSS, CPU, cache, uptime |
| `GET /api/{owner}/{repo}/refs` | branches and tags |
| `GET /api/{owner}/{repo}/meta?ref&path` | file metadata |
| `GET /api/{owner}/{repo}/tree?ref&path` | directory listing |
| `GET /api/{owner}/{repo}/files?ref` | full file list |
| `GET /api/{owner}/{repo}/blob?ref&path` | file contents |
| `GET /api/{owner}/{repo}/commits?limit&ref&stats&count` | commit list |
| `GET /api/{owner}/{repo}/diff?base&head` | per-file +/- summary |
| `GET /api/{owner}/{repo}/search?q&ref` | path and grep search |
| `GET /api/{owner}/{repo}/file?base&head&path` | file hunks |
| `GET /api/{owner}/{repo}/pulls` | open pull requests |
| `POST /api/{owner}/{repo}/pr/{n}/prepare?base&head` | fetch a PR head, return its merge base |

## Built with

gix, axum, tokio, imara-diff, vanilla HTML/JS

## License

(c) 2026 Banshal-Yadav, MIT.
