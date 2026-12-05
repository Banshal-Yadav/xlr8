use gix::object::tree::diff::ChangeDetached as Change;
use gix::object::tree::EntryKind;
use gix::ObjectId;
use std::collections::HashMap;
use std::sync::Arc;

const PERCENTAGE: f32 = 0.5;
const RENAME_LIMIT: usize = 32767;
/// git-style hash-estimate band: below EST_LOW the Myers score cannot reach
/// PERCENTAGE (estimate ≥ Myers once tokens match imara's exactly);
/// at/above EST_HIGH the byte-weighted hash estimate IS the decision —
/// same as git's diffcore_count_changes scoring, which never runs a diff.
const EST_LOW: f32 = PERCENTAGE;
const EST_HIGH: f32 = 0.70;

/// XLR8_RENAME_MYS=1 → score every surviving pair with Myers (pre-band behavior)
fn myers_only() -> bool {
    static X: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *X.get_or_init(|| {
        std::env::var_os("XLR8_RENAME_MYS").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

/// (hash, byte-len) per line, terminator kept, empty lines included —
/// exactly the token partition imara_diff interns, so the estimate bounds
/// the Myers score below. Fx-style rolling hash: SipHash measured ~40 ms of
/// the renames phase on 252-file ranges (PRoot); this is ~10× cheaper and
/// collisions only shift estimate bytes, never correctness of accepted diffs.
fn line_hashes(data: &[u8]) -> Vec<(u64, u32)> {
    data.split_inclusive(|&b| b == b'\n')
        .map(|l| (fx64(l), l.len() as u32))
        .collect()
}

/// FxHasher core (multiply-rotate-xor, constant seed) over one line.
fn fx64(data: &[u8]) -> u64 {
    const SEED: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = SEED;
    for &b in data {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(SEED);
    }
    h.wrapping_add(data.len() as u64)
}

/// git-style one-sided byte-weighted similarity estimate:
/// matched = Σ_h min(count_a, count_b) · len(line_h); est = matched / max(len).
/// Identical-content lines share a hash, so Myers-kept bytes ⊆ matched bytes
/// ⇒ est ≥ Myers-sim for every pair (skip below 0.5 is lossless).
fn similarity_estimate(a: &[(u64, u32)], b: &[(u64, u32)], a_len: usize, b_len: usize) -> f32 {
    let max_len = a_len.max(b_len);
    if max_len == 0 {
        return 1.0;
    }
    if a_len == 0 || b_len == 0 {
        return 0.0;
    }
    let mut counts: HashMap<u64, u32> = HashMap::with_capacity(a.len());
    for &(h, _) in a {
        *counts.entry(h).or_default() += 1;
    }
    let mut matched = 0u64;
    for &(h, l) in b {
        if let Some(c) = counts.get_mut(&h) {
            if *c > 0 {
                *c -= 1;
                matched += l as u64;
            }
        }
    }
    matched as f32 / max_len as f32
}

struct Item {
    change_idx: usize,
    dest: bool,
    id: ObjectId,
    mode: gix::object::tree::EntryMode,
    path: gix::bstr::BString,
    emitted: bool,
}

fn pairable(mode: gix::object::tree::EntryMode) -> bool {
    matches!(
        mode.kind(),
        EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link
    )
}

fn compatible(a: gix::object::tree::EntryMode, b: gix::object::tree::EntryMode) -> bool {
    matches!(
        (a.kind(), b.kind()),
        (
            EntryKind::Blob | EntryKind::BlobExecutable,
            EntryKind::Blob | EntryKind::BlobExecutable
        ) | (EntryKind::Link, EntryKind::Link)
    )
}

fn load(
    mirror: &std::path::Path,
    repo: &gix::Repository,
    id: ObjectId,
) -> Option<std::sync::Arc<[u8]>> {
    if let Some(b) = super::repo::blob_get(mirror, id) {
        return Some(b);
    }
    let mut obj = repo.find_object(id).ok()?;
    if !obj.kind.is_blob() {
        return None;
    }
    let data: std::sync::Arc<[u8]> = std::mem::take(&mut obj.data).into();
    super::repo::blob_put(mirror, id, data.clone());
    Some(data)
}

fn dir_of(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(p) => &path[..p],
        None => b"",
    }
}

/// Score every (dest, src) pair for one slice of dests; one thread's worth of
/// work. Loads blobs up front (cache fills on first load), interns each src
/// once, skips binaries and sub-50% size pairs. When the full cross product
/// exceeds RENAME_LIMIT, `same_dir_only` restricts pairs to one directory —
/// git's own windowing fallback for oversized rename detection.
fn score_part(
    mirror: &std::path::Path,
    tsr: &Arc<gix::ThreadSafeRepository>,
    part: Vec<(usize, ObjectId, gix::object::tree::EntryMode)>,
    srcs: &[(usize, ObjectId, gix::object::tree::EntryMode)],
    dirs: &[gix::bstr::BString],
    same_dir_only: bool,
) -> Vec<(usize, usize, f32)> {
    let repo = super::repo::handle(tsr);

    let mut blobs: HashMap<ObjectId, (std::sync::Arc<[u8]>, bool)> = HashMap::new();
    for (_, did, _) in &part {
        if !blobs.contains_key(did) {
            if let Some(b) = load(mirror, &repo, *did) {
                let bin = super::diff::has_nul(&b);
                blobs.insert(*did, (b, bin));
            }
        }
    }
    for (_, sid, _) in srcs.iter() {
        if !blobs.contains_key(sid) {
            if let Some(b) = load(mirror, &repo, *sid) {
                let bin = super::diff::has_nul(&b);
                blobs.insert(*sid, (b, bin));
            }
        }
    }

    let mut input: imara_diff::intern::InternedInput<&[u8]> = Default::default();
    let mut src_ids: HashMap<usize, Vec<imara_diff::intern::Token>> = HashMap::new();
    let mut out: Vec<(usize, usize, f32)> = Vec::new();
    let (mut est_skip, mut est_accept, mut myers_runs) = (0usize, 0usize, 0usize);

    // byte-weighted hash estimate per file (git's diffcore_count_changes
    // shape): decides most pairs outright; only pairs in [EST_LOW, EST_HIGH)
    // pay a Myers diff
    let mut dest_hashes: HashMap<usize, Vec<(u64, u32)>> = HashMap::new();
    let mut src_hashes: HashMap<usize, Vec<(u64, u32)>> = HashMap::new();
    for (di, did, dmode) in &part {
        if dmode.is_blob() {
            if let Some((bytes, bin)) = blobs.get(did) {
                if !bin {
                    dest_hashes.insert(*di, line_hashes(bytes));
                }
            }
        }
    }
    for (si, sid, smode) in srcs.iter() {
        if smode.is_blob() {
            if let Some((bytes, bin)) = blobs.get(sid) {
                if !bin {
                    src_hashes.insert(*si, line_hashes(bytes));
                }
            }
        }
    }

    for (di, did, dmode) in &part {
        if !dmode.is_blob() {
            continue;
        }
        let Some((dbytes, dbin)) = blobs.get(did) else {
            continue;
        };
        if *dbin {
            continue;
        }
        input.update_before(imara_diff::sources::byte_lines_with_terminator(dbytes));
        for (si, sid, smode) in srcs.iter() {
            if !compatible(*smode, *dmode) {
                continue;
            }
            if same_dir_only && dirs[*si] != dirs[*di] {
                continue;
            }
            let Some((sbytes, sbin)) = blobs.get(sid) else {
                continue;
            };
            if *sbin {
                continue;
            }
            // similarity <= min/max, so pairs smaller than 50% size can never match
            if sbytes.len().min(dbytes.len()) * 2 < sbytes.len().max(dbytes.len()) {
                continue;
            }
            if !myers_only() {
                if let (Some(dh), Some(sh)) = (dest_hashes.get(di), src_hashes.get(si)) {
                    let est = similarity_estimate(dh, sh, dbytes.len(), sbytes.len());
                    if est < EST_LOW {
                        est_skip += 1;
                        continue;
                    }
                    if est >= EST_HIGH {
                        est_accept += 1;
                        out.push((*di, *si, est));
                        continue;
                    }
                }
            }
            myers_runs += 1;
            if let Some(ids) = src_ids.get(si) {
                input.after.clear();
                input.after.extend_from_slice(ids);
            } else {
                input.update_after(imara_diff::sources::byte_lines_with_terminator(sbytes));
                src_ids.insert(*si, input.after.clone());
            }
            let mut removed = 0usize;
            imara_diff::diff(
                imara_diff::Algorithm::Myers,
                &input,
                |before: std::ops::Range<u32>, _after: std::ops::Range<u32>| {
                    removed += (before.start as usize..before.end as usize)
                        .map(|i| input.interner[input.before[i]].len())
                        .sum::<usize>();
                },
            );
            let sim = (dbytes.len() - removed) as f32 / dbytes.len().max(sbytes.len()) as f32;
            if sim >= PERCENTAGE {
                out.push((*di, *si, sim));
            }
        }
    }
    crate::debug!(
        "rename-score part: {} pairs, est-skip {}, est-accept {}, myers {}",
        out.len(),
        est_skip,
        est_accept,
        myers_runs
    );
    out
}

pub fn detect(
    tsr: &Arc<gix::ThreadSafeRepository>,
    mirror: &std::path::Path,
    changes: &mut Vec<(usize, Change)>,
) -> anyhow::Result<()> {
    let t0 = std::time::Instant::now();

    // early exit: no additions or no deletions means no rename possible
    let has_add = changes
        .iter()
        .any(|(_, c)| matches!(c, Change::Addition { .. }));
    let has_del = changes
        .iter()
        .any(|(_, c)| matches!(c, Change::Deletion { .. }));
    if !has_add || !has_del {
        crate::debug!(
            "renames: skipped (no {} side)",
            if !has_add { "addition" } else { "deletion" }
        );
        return Ok(());
    }

    let mut items: Vec<Item> = Vec::new();
    for (i, (_, change)) in changes.iter().enumerate() {
        match change {
            Change::Addition {
                location,
                entry_mode,
                id,
                ..
            } => {
                if pairable(*entry_mode) && !id.is_empty_blob() {
                    items.push(Item {
                        change_idx: i,
                        dest: true,
                        id: *id,
                        mode: *entry_mode,
                        path: location.clone(),
                        emitted: false,
                    });
                }
            }
            Change::Deletion {
                location,
                entry_mode,
                id,
                ..
            } if pairable(*entry_mode) && !id.is_empty_blob() => {
                items.push(Item {
                    change_idx: i,
                    dest: false,
                    id: *id,
                    mode: *entry_mode,
                    path: location.clone(),
                    emitted: false,
                });
            }
            _ => {}
        }
    }
    items.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.path.cmp(&b.path)));

    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut dest_ofs = 0;
    while let Some(di) = (dest_ofs..items.len()).find(|&i| !items[i].emitted && items[i].dest) {
        dest_ofs = di + 1;
        if let Some(si) = (0..items.len()).find(|&si| {
            si != di
                && !items[si].emitted
                && !items[si].dest
                && items[si].id == items[di].id
                && compatible(items[si].mode, items[di].mode)
        }) {
            items[di].emitted = true;
            items[si].emitted = true;
            pairs.push((di, si));
        }
    }

    let srcs: Vec<(usize, ObjectId, gix::object::tree::EntryMode)> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| !it.emitted && !it.dest)
        .map(|(i, it)| (i, it.id, it.mode))
        .collect();
    let dests: Vec<(usize, ObjectId, gix::object::tree::EntryMode)> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| !it.emitted && it.dest)
        .map(|(i, it)| (i, it.id, it.mode))
        .collect();

    // dir-windowed fallback: over the renameLimit git scores only same-directory
    // pairs (its diffcore-rename windows) instead of skipping detection entirely
    let n_cross = srcs.len() * dests.len();
    let same_dir_only = n_cross > RENAME_LIMIT;
    if !dests.is_empty() && !srcs.is_empty() {
        let srcs = Arc::new(srcs);
        let dirs: Arc<Vec<gix::bstr::BString>> =
            Arc::new(items.iter().map(|it| dir_of(&it.path).into()).collect());
        // rename scoring caps at 8: more threads regressed scoring (60→76 ms
        // measured — memory-bound blob loads, SMT contention), while stats
        // fill scales with every thread. Split caps.
        let n_threads = crate::repo::n_threads().min(8).min(dests.len());

        let mut fuzzy: Vec<(usize, usize, f32)> = Vec::new();
        // thread spawn costs more than scoring a handful of pairs
        if n_threads <= 1 || n_cross <= 64 {
            fuzzy.extend(score_part(mirror, tsr, dests, &srcs, &dirs, same_dir_only));
        } else {
            let chunk = dests.len().div_ceil(n_threads).max(1);
            let mut handles = Vec::with_capacity(n_threads);
            let mut rest = dests.into_iter();
            loop {
                let part: Vec<(usize, ObjectId, gix::object::tree::EntryMode)> =
                    rest.by_ref().take(chunk).collect();
                if part.is_empty() {
                    break;
                }
                let tsr = tsr.clone();
                let srcs = srcs.clone();
                let dirs = dirs.clone();
                let mirror = mirror.to_path_buf();
                handles.push(std::thread::spawn(move || {
                    score_part(&mirror, &tsr, part, &srcs, &dirs, same_dir_only)
                }));
            }
            for h in handles {
                let part = h
                    .join()
                    .map_err(|_| anyhow::anyhow!("rename worker panicked"))?;
                fuzzy.extend(part);
            }
        }
        // highest similarity claims contested sources first (git's
        // diffcore_rename order), ties broken by item index
        fuzzy.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        for (di, si, _) in fuzzy {
            if !items[di].emitted && !items[si].emitted {
                items[di].emitted = true;
                items[si].emitted = true;
                pairs.push((di, si));
            }
        }
    }

    if !pairs.is_empty() {
        let mut drop_src: Vec<usize> = pairs.iter().map(|&(_, si)| items[si].change_idx).collect();
        drop_src.sort_unstable();
        let mut dest_of_change: HashMap<usize, (usize, usize)> = HashMap::new();
        for (di, si) in &pairs {
            dest_of_change.insert(items[*di].change_idx, (*di, *si));
        }

        let mut out: Vec<(usize, Change)> = Vec::with_capacity(changes.len() - drop_src.len());
        for (pos, (orig, change)) in std::mem::take(changes).into_iter().enumerate() {
            if drop_src.binary_search(&pos).is_ok() {
                continue;
            }
            if let Some((di, si)) = dest_of_change.get(&pos) {
                out.push((
                    orig,
                    Change::Rewrite {
                        location: items[*di].path.clone(),
                        entry_mode: items[*di].mode,
                        source_location: items[*si].path.clone(),
                        source_entry_mode: items[*si].mode,
                        source_id: items[*si].id,
                        id: items[*di].id,
                        source_relation: None,
                        relation: None,
                        diff: None,
                        copy: false,
                    },
                ));
            } else {
                out.push((orig, change));
            }
        }
        *changes = out;
    }

    crate::debug!(
        "renames: {} pairs from {} candidates in {:?}",
        pairs.len(),
        items.len(),
        t0.elapsed()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_blobs_are_full_similarity() {
        let a = line_hashes(b"fn main() {\n    println!(\"hi\");\n}\n");
        let b = a.clone();
        let len = a.iter().map(|&(_, l)| l as usize).sum();
        assert_eq!(similarity_estimate(&a, &b, len, len), 1.0);
    }

    #[test]
    fn disjoint_blobs_are_zero() {
        let a = line_hashes(b"alpha\nbeta\n");
        let b = line_hashes(b"gamma\ndelta\n");
        assert_eq!(similarity_estimate(&a, &b, 11, 12), 0.0);
    }

    #[test]
    fn empty_side_is_not_similar_to_a_real_blob() {
        assert_eq!(similarity_estimate(&[], &[], 0, 0), 1.0);
        let a = line_hashes(b"a\n");
        assert_eq!(similarity_estimate(&a, &[], 2, 0), 0.0);
        assert_eq!(similarity_estimate(&[], &a, 0, 2), 0.0);
    }

    #[test]
    fn similarity_is_byte_weighted_not_line_counted() {
        // one shared long line out of two lines each side: line-count
        // similarity would say 0.5, git's byte weighting says ~0.92
        let keep: &[u8] = b"keep_me_long_line_here\n";
        let old = [keep, b"x\n".as_slice()].concat();
        let new = [keep, b"y\n".as_slice()].concat();
        let est = similarity_estimate(&line_hashes(&old), &line_hashes(&new), old.len(), new.len());
        assert!(est > 0.9 && est < 1.0, "byte-weighted estimate was {est}");
    }

    #[test]
    fn line_hashes_keep_terminators() {
        assert_eq!(line_hashes(b"").len(), 0);
        assert_eq!(line_hashes(b"a\nb\n").len(), 2);
        assert_eq!(line_hashes(b"a\nb").len(), 2);
        assert_eq!(line_hashes(b"\n\n").len(), 2);
        let lens: Vec<u32> = line_hashes(b"ab\nc\n").iter().map(|&(_, l)| l).collect();
        assert_eq!(lens, vec![3, 2]);
    }

    #[test]
    fn line_hash_separates_content_and_length() {
        assert_eq!(fx64(b"abc"), fx64(b"abc"));
        assert_ne!(fx64(b"abc"), fx64(b"abd"));
        // the length is folded in, so a stripped terminator changes the hash
        assert_ne!(fx64(b"abc"), fx64(b"abc\n"));
    }

    #[test]
    fn dir_of_splits_at_last_slash() {
        assert_eq!(dir_of(b"src/main.rs"), b"src".as_slice());
        assert_eq!(dir_of(b"a/b/c.rs"), b"a/b".as_slice());
        assert_eq!(dir_of(b"main.rs"), b"".as_slice());
    }
}
