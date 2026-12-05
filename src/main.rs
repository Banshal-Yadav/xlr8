mod cli;
mod diff;
mod github;
mod log;
mod mirror;
mod repo;
mod rewrite;
mod search;
mod server;
mod tree;

use anyhow::{bail, Result};

#[derive(Clone)]
pub struct AppState {
    pub gh: github::GitHubClient,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = cli::parse()?;
    let state = AppState {
        gh: github::GitHubClient::new(),
    };

    let repos_to_sync: Vec<mirror::RepoRef> = match &cli.repo {
        Some(input) => vec![mirror::RepoRef::parse(input)?],
        None if cli.serve => mirror::cached_repos(),
        None => {
            let cached = mirror::cached_repos();
            if cached.is_empty() {
                bail!(
                    "no repositories yet\n\nusage:\n  xlr8 owner/repo          open a repository\n  xlr8 https://github.com/owner/repo\n  xlr8 --serve             serve previously opened repos"
                );
            }
            cached
        }
    };

    let mut opened = Vec::new();
    for r in &repos_to_sync {
        let handle = tokio::task::spawn_blocking({
            let r = r.clone();
            move || mirror::sync(&r)
        });
        match handle.await? {
            Ok(p) => {
                crate::info!("ready: {}", p.display());
                server::note_sync();
                opened.push(p);
            }
            Err(e) => crate::warn!("sync failed for {}: {e}", r.canonical()),
        }
    }

    // prewarm: open the mirror + read HEAD before serving, so the first
    // request skips repo open + pack index load (measured ~50 ms on a laptop).
    // Only prewarm when a repo was given explicitly on the CLI — `--serve`
    // with no repo must boot fast and not pay tree-walk + index cost for
    // every mirror (measured 6 mirrors → +31 MB RSS).
    if cli.repo.is_some() {
        for p in &opened {
            let p = p.clone();
            tokio::task::spawn_blocking(move || prewarm(&p)).await?;
        }
    }

    let addr = server::serve(state, cli.port).await?;
    let url = format!("http://{addr}");
    crate::info!("xlr8 serving at {url}");
    if !cli.no_open {
        open_url(&url);
    }

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

/// HEAD content warmed into the blob cache at boot. Capped so a repo with
/// vendored assets cannot stall startup or evict the entries it just filled.
const PREWARM_BYTES: usize = 24 << 20;
/// A blob this large is cold on arrival anyway; skip it rather than pay for
/// the inflate twice.
const PREWARM_MAX_BLOB: u64 = 1 << 20;

/// Open the mirror up front (repo handle gets cached in `REPOS`) and touch
/// HEAD + tree so first-request work — `gix::open`, pack index load, ref
/// peel — happens at boot instead. Reads HEAD's blobs into the blob cache so
/// the first compare does not pay pack decompression for its head side, and
/// builds the HEAD search index so the first `/search` skips its tree walk.
fn prewarm(path: &std::path::Path) {
    let t = std::time::Instant::now();
    let Ok(tsr) = repo::get(path) else {
        return;
    };
    let handle = repo::handle(&tsr);
    let warmed = (|| -> anyhow::Result<()> {
        let head = handle.head_id()?;
        let commit = handle.find_object(head)?.peel_to_commit()?;
        let tree = commit.tree()?;
        let mut budget = PREWARM_BYTES;
        let (files, bytes) = warm_tree(path, &handle, &tree, &mut budget)?;
        crate::debug!("prewarm blobs: {files} files, {} KB", bytes / 1024);
        // build search path index for HEAD while we're here
        search::prewarm_index(path, &handle, commit.id().detach());
        Ok(())
    })();
    if let Err(e) = warmed {
        crate::debug!("prewarm {}: {e}", path.display());
    } else {
        crate::debug!("prewarm {} in {:?}", path.display(), t.elapsed());
    }
}

/// Walk HEAD's tree once, reading blobs into the per-mirror memo until the
/// budget runs out. Tree decode errors surface here (debug log) instead of on
/// the first request.
fn warm_tree(
    mirror: &std::path::Path,
    repo: &gix::Repository,
    tree: &gix::Tree,
    budget: &mut usize,
) -> anyhow::Result<(usize, usize)> {
    let (mut files, mut bytes) = (0, 0);
    for entry in tree.iter() {
        if *budget == 0 {
            break;
        }
        let entry = entry?;
        let mode = entry.mode();
        let id = entry.id().detach();
        if mode.is_tree() {
            if let Ok(obj) = repo.find_object(id) {
                if let Ok(sub) = obj.try_into_tree() {
                    let (f, b) = warm_tree(mirror, repo, &sub, budget)?;
                    files += f;
                    bytes += b;
                }
            }
            continue;
        }
        if !mode.is_blob() || repo::blob_get(mirror, id).is_some() {
            continue;
        }
        let Ok(header) = repo.find_header(id) else {
            continue;
        };
        if header.size() > PREWARM_MAX_BLOB || header.size() as usize > *budget {
            continue;
        }
        let Ok(Some(data)) = diff::blob_bytes(mirror, repo, id) else {
            continue;
        };
        *budget -= data.len();
        bytes += data.len();
        files += 1;
    }
    Ok((files, bytes))
}

fn open_url(url: &str) {
    use std::process::{Command, Stdio};
    let mut cmd = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
