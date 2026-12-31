//! Root-only index queries, without listing metadata or retained child maps.

use super::{RecursiveStats, database_read_path, hardlink_query, unix_now};
use crate::hierarchy::PathRequests;
use crate::path::{decode_lossless_path, encode_lossless_path};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Query independently accounted totals for all requested directory roots.
///
/// Overlapping subtrees are visited once, and hardlinks are deduplicated
/// independently for each requested root. Counts include the root directory.
/// The database is opened read-only, and absent, incomplete, stale or invalid
/// facts return `None` so callers can fall back to a live scan.
pub fn query_recursive_roots(
    paths: &[PathBuf],
    dedupe_hardlinks: bool,
    require_sizes: bool,
) -> Option<HashMap<PathBuf, RecursiveStats>> {
    if paths.is_empty() {
        return Some(HashMap::new());
    }
    let (requests, aliases) = canonical_requests(paths)?;
    let mut conn = Connection::open_with_flags(
        database_read_path()?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let totals = query_canonical_roots(&mut conn, &requests, dedupe_hardlinks, require_sizes)?;
    aliases
        .into_iter()
        .map(|(original, canonical)| Some((original, totals[requests.owner(&canonical)?])))
        .collect()
}

/// Query already canonical, physical directories with a single database open.
/// Missing coverage is normal: callers scan just the unreturned paths live.
/// Corrupt data or an ownership transition invalidates the entire indexed set.
pub fn query_prepared_roots(
    paths: &[PathBuf],
    dedupe_hardlinks: bool,
    require_sizes: bool,
) -> Option<HashMap<PathBuf, RecursiveStats>> {
    if paths.is_empty() {
        return Some(HashMap::new());
    }
    let mut conn = Connection::open_with_flags(
        database_read_path()?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    query_covered(&mut conn, paths, dedupe_hardlinks, require_sizes)
}

fn query_covered(
    conn: &mut Connection,
    paths: &[PathBuf],
    dedupe_hardlinks: bool,
    require_sizes: bool,
) -> Option<HashMap<PathBuf, RecursiveStats>> {
    let tx = conn.unchecked_transaction().ok()?;
    let keys: Vec<_> = paths.iter().map(|p| encode_lossless_path(p)).collect();
    let coverage = coverage_matches(&tx, &keys)?;
    let mut valid = HashMap::new();
    for ((path, key), proof) in paths.iter().zip(keys).zip(coverage) {
        if let Some(proof) = proof
            && path.is_absolute()
            && let Ok(meta) = path.symlink_metadata()
            && meta.is_dir()
        {
            valid.insert(
                path.as_path(),
                (key, proof, crate::metadata::allocated_size(&meta)),
            );
        }
    }
    if valid.is_empty() {
        return Some(HashMap::new());
    }
    let requests = PathRequests::new(valid.keys().map(|p| p.to_path_buf()));
    let root_sizes = requests.paths().map(|(_, p)| valid[p].2).collect();
    let (roots, proofs) = requests
        .roots()
        .map(|(_, p)| (valid[p].0.clone(), valid[p].1.clone()))
        .unzip();
    let totals = query_proven(
        conn,
        tx,
        &requests,
        dedupe_hardlinks,
        require_sizes,
        root_sizes,
        (roots, proofs),
    )?;
    Some(
        requests
            .paths()
            .map(|(id, p)| (p.to_owned(), totals[id]))
            .collect(),
    )
}

/// Enumerate only the visible levels, then aggregate all visible directory
/// roots in one read transaction. No stale or partial listing is returned.
#[cfg(feature = "scan")]
pub fn query_visible_levels(
    request: &crate::scan::ScanRequest,
) -> Option<crate::scan::DirectoryListing> {
    use crate::scan::{SizeMode, SymlinkMode};
    if !request.show_hidden
        || request.symlinks != SymlinkMode::DoNotFollow
        || request.max_depth.is_some()
        || request.size_mode == SizeMode::Logical
    {
        return None;
    }
    let mut conn = Connection::open_with_flags(
        database_read_path()?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    visible_levels(&mut conn, request)
}

#[cfg(feature = "scan")]
fn visible_levels(
    conn: &mut Connection,
    request: &crate::scan::ScanRequest,
) -> Option<crate::scan::DirectoryListing> {
    use crate::scan::{Aggregate, DirectoryListing, HardlinkMode, SizeMode};
    let root = &request.root;
    if root.canonicalize().ok()? != *root {
        return None;
    }
    let key = encode_lossless_path(root);
    let proof = coverage_proof(conn, &key)?;
    let mut known = HashMap::new();
    let root_metadata = root.symlink_metadata().ok()?;
    if !root_metadata.is_dir() {
        return None;
    }
    known.insert(
        root.clone(),
        crate::metadata::allocated_size(&root_metadata),
    );
    let mut result = DirectoryListing {
        children: DirectoryListing::visible_metadata(request)?,
        ..DirectoryListing::default()
    };
    for (path, children) in &result.children {
        for (name, meta) in children {
            if meta.is_dir() {
                known.insert(path.join(name), crate::metadata::allocated_size(meta));
            }
        }
    }
    let requests = PathRequests::new(known.keys().cloned());
    let root_sizes = requests.paths().map(|(_, path)| known[path]).collect();
    drop(known);
    let sizes = request.size_mode == SizeMode::Allocated;
    let dedupe = request.hardlinks == HardlinkMode::DeduplicateCandidates;
    let totals = query_with_sizes(conn, &requests, dedupe, sizes, root_sizes)?;
    if coverage_proof(conn, &key)? != proof {
        return None;
    }
    for (id, path) in requests.paths() {
        let stats = totals[id];
        result.totals.insert(
            path.to_owned(),
            Aggregate {
                allocated_size: if sizes { stats.allocated_size } else { 0 },
                files: if request.count_files { stats.files } else { 0 },
                dirs: if request.count_dirs {
                    stats.dirs.checked_sub(1)?
                } else {
                    0
                },
                ..Aggregate::default()
            },
        );
    }
    Some(result)
}

fn canonical_requests(paths: &[PathBuf]) -> Option<(PathRequests, Vec<(PathBuf, PathBuf)>)> {
    let aliases = paths
        .iter()
        .map(|path| Some((path.clone(), std::fs::canonicalize(path).ok()?)))
        .collect::<Option<Vec<_>>>()?;
    let requests = PathRequests::new(aliases.iter().map(|(_, path)| path.clone()));
    Some((requests, aliases))
}

#[derive(Debug, Eq, PartialEq)]
pub struct CoverageProof {
    pub(super) root: String,
    pid: i64,
    boot_id: String,
    starttime: i64,
    generation: i64,
    last_event: Option<i64>,
    last_reconcile: Option<i64>,
}

/// Use the same clean/online, heartbeat, boot and process-identity requirements
/// as the listing query. Retain only a proof, not heartbeat time, so a harmless
/// heartbeat renewal does not invalidate a query. A changed generation/event
/// does invalidate its snapshot even if reconciliation has already finished.
pub(super) fn coverage_proof(conn: &Connection, root: &str) -> Option<CoverageProof> {
    Rc::try_unwrap(coverage_proofs(conn, &[root.to_owned()])?.pop()?).ok()
}

/// A read is usable only while the same clean watcher still covers it.
/// Heartbeat renewals do not invalidate unchanged data.
pub fn watch_coverage(conn: &Connection, root: &str, need_metadata: bool) -> Option<CoverageProof> {
    let proof = coverage_proof(conn, root)?;
    if need_metadata && !RecursiveStats::aliases_current_under(conn, &proof.root, root) {
        return None;
    }
    Some(proof)
}

const COVERAGE_BY_ROOT: &str = "SELECT watcher_pid, owner_boot_id, owner_starttime, heartbeat,
            generation, last_event, last_reconcile
     FROM watch_state
     WHERE root=?1 AND status='running' AND dirty=0 AND online=1";

fn coverage_proofs(conn: &Connection, roots: &[String]) -> Option<Vec<Rc<CoverageProof>>> {
    coverage_matches(conn, roots)?.into_iter().collect()
}

fn coverage_matches(conn: &Connection, roots: &[String]) -> Option<Vec<Option<Rc<CoverageProof>>>> {
    let mut stmt = conn.prepare_cached(COVERAGE_BY_ROOT).ok()?;
    // Both the positive and negative ancestor lookups are reusable within one
    // phase. The post-commit phase deliberately creates new maps and rechecks
    // the current watcher heartbeat, owner and generation.
    let mut watches = HashMap::<&str, Option<Rc<CoverageProof>>>::new();
    let mut owners = HashMap::new();
    let now = unix_now();
    let mut proofs = Vec::with_capacity(roots.len());
    for root in roots {
        let ancestors = std::iter::once(root.as_str()).chain(
            root.rmatch_indices('/')
                .filter(|&(index, _)| index != 0)
                .map(|(index, _)| &root[..index])
                .chain((root != "/").then_some("/")),
        );
        let mut selected = None;
        for watched in ancestors {
            if !watches.contains_key(watched) {
                let record = stmt
                    .query_row([watched], |row| {
                        Ok((
                            row.get::<_, Option<i64>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                            row.get::<_, Option<i64>>(6)?,
                        ))
                    })
                    .optional()
                    .ok()?;
                let proof = record.and_then(
                    |(
                        pid,
                        boot_id,
                        starttime,
                        heartbeat,
                        generation,
                        last_event,
                        last_reconcile,
                    )| {
                        if generation < 0 || !crate::process::fresh_heartbeat(now, heartbeat) {
                            return None;
                        }
                        let (pid, boot_id, starttime) = (pid?, boot_id?, starttime?);
                        let owner = (pid, boot_id, starttime);
                        let alive = *owners.entry(owner.clone()).or_insert_with(|| {
                            crate::process::watch_status(Some(pid), Some(&owner.1), Some(starttime))
                                == crate::process::Owner::Alive
                        });
                        alive.then(|| {
                            Rc::new(CoverageProof {
                                root: watched.to_owned(),
                                pid,
                                boot_id: owner.1,
                                starttime,
                                generation,
                                last_event,
                                last_reconcile,
                            })
                        })
                    },
                );
                watches.insert(watched, proof);
            }
            if let Some(proof) = &watches[watched] {
                selected = Some(Rc::clone(proof));
                break;
            }
        }
        proofs.push(selected);
    }
    Some(proofs)
}

fn range(root: &Path) -> (String, String, String) {
    let key = encode_lossless_path(root);
    let prefix = if key == "/" {
        "/".to_owned()
    } else {
        format!("{key}/")
    };
    let end = format!("{}0", prefix.trim_end_matches('/'));
    (key, prefix, end)
}

#[derive(Clone, Copy, Default)]
struct DirectTotals {
    // Directory stats contain their immediate entries, not their own inode.
    values: [u64; 5],
    directory_rows: u64,
    saw_root: bool,
}

impl DirectTotals {
    fn add(&mut self, values: [u64; 5], directory_rows: u64) -> Option<()> {
        for (total, value) in self.values.iter_mut().zip(values) {
            *total = total.checked_add(value)?;
        }
        self.directory_rows = self.directory_rows.checked_add(directory_rows)?;
        Some(())
    }

    fn stats(self, require_sizes: bool, dedupe_hardlinks: bool) -> Option<RecursiveStats> {
        let [
            allocated_size,
            files,
            dirs,
            missing_sizes,
            missing_hardlinks,
        ] = self.values;
        if !self.saw_root
            || dirs.checked_add(1)? != self.directory_rows
            || require_sizes && missing_sizes != 0
            || require_sizes && dedupe_hardlinks && missing_hardlinks != 0
        {
            return None;
        }
        Some(RecursiveStats {
            allocated_size,
            files,
            dirs,
        })
    }
}

// An absent stats row is normal for an empty directory. A missing row for a
// nonempty directory, a NULL counter, or a negative counter is not a zero.
const INVALID_STATS: &str = "CASE
    WHEN s.dir_id IS NULL THEN EXISTS(SELECT 1 FROM entries e WHERE e.dir_id=d.id)
    WHEN s.allocated_size IS NULL OR s.files IS NULL OR s.dirs IS NULL
      OR s.missing_sizes IS NULL OR s.missing_hardlink_metadata IS NULL
      OR s.allocated_size<0 OR s.files<0 OR s.dirs<0
      OR s.missing_sizes<0 OR s.missing_hardlink_metadata<0 THEN 1 ELSE 0 END";

fn query_canonical_roots(
    conn: &mut Connection,
    requests: &PathRequests,
    dedupe_hardlinks: bool,
    require_sizes: bool,
) -> Option<Vec<RecursiveStats>> {
    let root_sizes = requests
        .paths()
        .map(|(_, path)| {
            let metadata = std::fs::symlink_metadata(path).ok()?;
            metadata
                .is_dir()
                .then(|| crate::metadata::allocated_size(&metadata))
        })
        .collect::<Option<Vec<_>>>()?;
    query_with_sizes(conn, requests, dedupe_hardlinks, require_sizes, root_sizes)
}

fn query_with_sizes(
    conn: &mut Connection,
    requests: &PathRequests,
    dedupe_hardlinks: bool,
    require_sizes: bool,
    root_sizes: Vec<u64>,
) -> Option<Vec<RecursiveStats>> {
    let tx = conn.unchecked_transaction().ok()?;
    let coverage_roots: Vec<_> = requests
        .roots()
        .map(|(_, root)| encode_lossless_path(root))
        .collect();
    let proofs = coverage_proofs(&tx, &coverage_roots)?;
    query_proven(
        conn,
        tx,
        requests,
        dedupe_hardlinks,
        require_sizes,
        root_sizes,
        (coverage_roots, proofs),
    )
}

fn query_proven(
    conn: &Connection,
    tx: rusqlite::Transaction<'_>,
    requests: &PathRequests,
    dedupe_hardlinks: bool,
    require_sizes: bool,
    root_sizes: Vec<u64>,
    (coverage_roots, proofs): (Vec<String>, Vec<Rc<CoverageProof>>),
) -> Option<Vec<RecursiveStats>> {
    if require_sizes {
        for (proof, key) in proofs.iter().zip(&coverage_roots) {
            if !RecursiveStats::aliases_current_under(&tx, &proof.root, key) {
                return None;
            }
        }
    }
    let ready: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='dir_stats')
                AND EXISTS(SELECT 1 FROM index_meta WHERE key='dir_stats_version' AND value IN ('1','2'))",
            [], |row| row.get(0),
        )
        .ok()?;
    if !ready {
        return None;
    }
    let mut direct = vec![DirectTotals::default(); requests.len()];
    if requests.roots().count() == requests.len() {
        // The usual single-root/disjoint-root path stays in SQLite's aggregate
        // loop instead of exporting every indexed directory path into Rust.
        aggregate_disjoint_roots(&tx, requests, &mut direct)?;
    } else {
        aggregate_union_forest(&tx, requests, &mut direct)?;
    }
    let mut totals = direct
        .into_iter()
        .map(|value| value.stats(require_sizes, dedupe_hardlinks))
        .collect::<Option<Vec<_>>>()?;
    // Do not fold these additions: parent entries already count a requested
    // child's directory and inode, and would otherwise count it twice.
    for (stats, size) in totals.iter_mut().zip(root_sizes) {
        stats.allocated_size = stats.allocated_size.checked_add(size)?;
        stats.dirs = stats.dirs.checked_add(1)?;
    }
    if require_sizes && dedupe_hardlinks {
        deduct_hardlinks(&tx, requests, &mut totals)?;
    }
    tx.commit().ok()?;
    // The transaction gives all forest roots one snapshot. Recheck its proof
    // outside the snapshot so a concurrent dirty/offline/expired watcher or
    // completed generation change forces a live fallback.
    if coverage_proofs(conn, &coverage_roots)? != proofs {
        return None;
    }
    Some(totals)
}

fn aggregate_disjoint_roots(
    conn: &Connection,
    requests: &PathRequests,
    totals: &mut [DirectTotals],
) -> Option<()> {
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(s.allocated_size),0), COALESCE(SUM(s.files),0),
             COALESCE(SUM(s.dirs),0), COALESCE(SUM(s.missing_sizes),0),
             COALESCE(SUM(s.missing_hardlink_metadata),0),
             COALESCE(SUM({INVALID_STATS}),0), COALESCE(SUM(d.path=?1),0)
         FROM dirs d LEFT JOIN dir_stats s ON s.dir_id=d.id
         WHERE d.path=?1 OR (d.path>=?2 AND d.path<?3)"
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    for (id, root) in requests.roots() {
        let (key, prefix, end) = range(root);
        let value = stmt
            .query_row(params![key, prefix, end], |row| {
                let directory_rows = row.get::<_, u64>(0)?;
                let values = [
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ];
                let invalid: u64 = row.get(6)?;
                let root_rows: u64 = row.get(7)?;
                Ok((
                    DirectTotals {
                        values,
                        directory_rows,
                        saw_root: root_rows == 1,
                    },
                    invalid,
                ))
            })
            .ok()?;
        if value.1 != 0 {
            return None;
        }
        totals[id] = value.0;
    }
    Some(())
}

fn row_path<'a>(row: &'a rusqlite::Row<'_>) -> Option<std::borrow::Cow<'a, Path>> {
    let text = row.get_ref(0).ok()?.as_str().ok()?;
    Some(if text.contains('%') {
        std::borrow::Cow::Owned(decode_lossless_path(text))
    } else {
        std::borrow::Cow::Borrowed(Path::new(text))
    })
}

fn aggregate_union_forest(
    conn: &Connection,
    requests: &PathRequests,
    totals: &mut [DirectTotals],
) -> Option<()> {
    let sql = format!(
        "SELECT d.path, COALESCE(s.allocated_size,0), COALESCE(s.files,0),
             COALESCE(s.dirs,0), COALESCE(s.missing_sizes,0),
             COALESCE(s.missing_hardlink_metadata,0), {INVALID_STATS}
         FROM dirs d LEFT JOIN dir_stats s ON s.dir_id=d.id
         WHERE d.path=?1 OR (d.path>=?2 AND d.path<?3)"
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    for (_, root) in requests.roots() {
        let (key, prefix, end) = range(root);
        let mut rows = stmt.query(params![key, prefix, end]).ok()?;
        while let Some(row) = rows.next().ok()? {
            if row.get::<_, bool>(6).ok()? {
                return None;
            }
            let path = row_path(row)?;
            let id = requests.owner(&path)?;
            let values = [
                row.get(1).ok()?,
                row.get(2).ok()?,
                row.get(3).ok()?,
                row.get(4).ok()?,
                row.get(5).ok()?,
            ];
            totals[id].add(values, 1)?;
            totals[id].saw_root |= path == requests.path(id);
        }
    }
    let mut overflow = false;
    requests.fold_children(|parent, child| {
        let value = totals[child];
        overflow |= totals[parent]
            .add(value.values, value.directory_rows)
            .is_none();
    });
    (!overflow).then_some(())
}

fn deduct_hardlinks(
    conn: &Connection,
    requests: &PathRequests,
    totals: &mut [RecursiveStats],
) -> Option<()> {
    let mut seen: Vec<HashSet<(i64, i64)>> = (0..requests.len()).map(|_| HashSet::new()).collect();
    for (root_id, root) in requests.roots() {
        let (key, prefix, end) = range(root);
        let mut stmt = conn
            .prepare(hardlink_query(conn, &key, totals[root_id].dirs))
            .ok()?;
        let mut rows = stmt.query(params![key, prefix, end]).ok()?;
        while let Some(row) = rows.next().ok()? {
            let path = row_path(row)?;
            let device: i64 = row.get(1).ok()?;
            let inode: i64 = row.get(2).ok()?;
            let size: u64 = row.get(3).ok()?;
            if device < 0 || inode < 0 {
                return None;
            }
            let mut owner = Some(requests.owner(&path)?);
            while let Some(id) = owner {
                if !seen[id].insert((device, inode)) {
                    totals[id].allocated_size = totals[id].allocated_size.checked_sub(size)?;
                }
                owner = requests.parent(id);
            }
        }
    }
    Some(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests;
