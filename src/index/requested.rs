//! Root-only index queries, without listing metadata or retained child maps.

use super::{RecursiveStats, database_read_path, hardlink_query, unix_now, watcher_owner_is_alive};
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
    let limit = request.retain_depth?;
    let root = &request.root;
    if root.canonicalize().ok()? != *root {
        return None;
    }
    let key = encode_lossless_path(root);
    let proof = coverage_proof(conn, &key)?;
    let mut result = DirectoryListing::default();
    let mut roots = vec![root.clone()];
    let mut pending = vec![(root.clone(), 0usize)];
    while let Some((path, depth)) = pending.pop() {
        if depth >= limit {
            continue;
        }
        let mut children = Vec::new();
        crate::scan::walk::read_for_metadata(&path, |entry| {
            let child = entry.path();
            let meta = child.symlink_metadata()?;
            if meta.is_dir() {
                if depth + 1 < limit {
                    pending.push((child.clone(), depth + 1));
                }
                roots.push(child);
            }
            children.push((entry.name.to_owned(), meta));
            Ok(crate::scan::walk::Action::Visit)
        })
        .ok()?;
        result.children.insert(path, children);
    }
    let requests = PathRequests::new(roots);
    let sizes = request.size_mode == SizeMode::Allocated;
    let dedupe = request.hardlinks == HardlinkMode::DeduplicateCandidates;
    let totals = query_canonical_roots(conn, &requests, dedupe, sizes)?;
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

#[derive(Eq, PartialEq)]
pub(super) struct CoverageProof {
    root: String,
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

const COVERAGE_BY_ROOT: &str = "SELECT watcher_pid, owner_boot_id, owner_starttime, heartbeat,
            generation, last_event, last_reconcile
     FROM watch_state
     WHERE root=?1 AND status='running' AND dirty=0 AND online=1";

fn coverage_proofs(conn: &Connection, roots: &[String]) -> Option<Vec<Rc<CoverageProof>>> {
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
                        if generation < 0
                            || !heartbeat
                                .is_some_and(|value| (0..=30).contains(&now.saturating_sub(value)))
                        {
                            return None;
                        }
                        let (pid, boot_id, starttime) = (pid?, boot_id?, starttime?);
                        let owner = (pid, boot_id, starttime);
                        let alive = *owners.entry(owner.clone()).or_insert_with(|| {
                            watcher_owner_is_alive(Some(pid), Some(&owner.1), Some(starttime))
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
        proofs.push(selected?);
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
    let tx = conn.transaction().ok()?;
    let coverage_roots: Vec<_> = requests
        .roots()
        .map(|(_, root)| encode_lossless_path(root))
        .collect();
    let proofs = coverage_proofs(&tx, &coverage_roots)?;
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
            let path = decode_lossless_path(&row.get::<_, String>(0).ok()?);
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
            let path = decode_lossless_path(&row.get::<_, String>(0).ok()?);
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
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn fixture() -> (tempfile::TempDir, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for name in ["a/deep", "a/empty", "b", "ab"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        std::fs::write(root.join("plain"), vec![7; 5000]).unwrap();
        std::fs::write(root.join("a/x"), vec![9; 6000]).unwrap();
        std::fs::hard_link(root.join("a/x"), root.join("a/deep/x")).unwrap();
        std::fs::hard_link(root.join("a/x"), root.join("b/x")).unwrap();
        std::fs::write(root.join("b/y"), b"another inode").unwrap();
        symlink("../a", root.join("b/link")).unwrap();
        let conn = index_fixture(root);
        (temp, conn)
    }

    #[cfg(feature = "scan")]
    #[test]
    fn visible_levels_match_live_and_reject_dirty_coverage() {
        use crate::scan::*;
        let (temp, mut conn) = fixture();
        let request = ScanRequest {
            root: temp.path().canonicalize().unwrap(),
            retain_depth: Some(2),
            count_dirs: true,
            count_files: true,
            size_mode: SizeMode::Allocated,
            hardlinks: HardlinkMode::DeduplicateCandidates,
            ..Default::default()
        };
        let live = physical_listing(&request).unwrap();
        let indexed = visible_levels(&mut conn, &request).unwrap();
        assert_eq!(live.totals.len(), indexed.totals.len());
        for (path, total) in live.totals {
            let actual = &indexed.totals[&path];
            assert_eq!(
                (actual.files, actual.dirs, actual.allocated_size),
                (total.files, total.dirs, total.allocated_size),
                "{path:?}"
            );
        }
        conn.execute("UPDATE watch_state SET dirty=1", []).unwrap();
        assert!(visible_levels(&mut conn, &request).is_none());
    }

    fn index_fixture(root: &Path) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dirs(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE);
             CREATE TABLE entries(dir_id INTEGER NOT NULL, kind INTEGER NOT NULL,
                 allocated_size INTEGER, device INTEGER, inode INTEGER, link_count INTEGER);
             CREATE INDEX idx_entries_dir ON entries(dir_id);
             CREATE INDEX idx_entries_hardlink_candidates
                 ON entries(dir_id, device, inode, allocated_size) WHERE link_count>1 AND kind<>1;
             CREATE TABLE dir_stats(dir_id INTEGER PRIMARY KEY, allocated_size INTEGER,
                 files INTEGER, dirs INTEGER, missing_sizes INTEGER, missing_hardlink_metadata INTEGER);
             CREATE TABLE index_meta(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO index_meta VALUES('dir_stats_version','1');
             CREATE TABLE watch_state(root TEXT PRIMARY KEY, status TEXT, dirty INTEGER,
                 online INTEGER, watcher_pid INTEGER, owner_boot_id TEXT, owner_starttime INTEGER,
                 heartbeat INTEGER, generation INTEGER, last_event INTEGER, last_reconcile INTEGER);",
        ).unwrap();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            conn.execute(
                "INSERT INTO dirs(path) VALUES(?1)",
                [encode_lossless_path(&directory)],
            )
            .unwrap();
            let id = conn.last_insert_rowid();
            let mut direct = [0u64; 3];
            for entry in std::fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
                let kind = i64::from(metadata.is_dir());
                let size = crate::metadata::allocated_size(&metadata);
                direct[0] += size;
                direct[if kind == 1 { 2 } else { 1 }] += 1;
                conn.execute(
                    "INSERT INTO entries VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        id,
                        kind,
                        size,
                        metadata.dev(),
                        metadata.ino(),
                        metadata.nlink()
                    ],
                )
                .unwrap();
                if metadata.is_dir() {
                    pending.push(entry.path());
                }
            }
            // Empty directories intentionally have no dir_stats row, as in a
            // newly indexed empty directory before any entry trigger fires.
            if direct[1] + direct[2] != 0 {
                conn.execute(
                    "INSERT INTO dir_stats VALUES(?1,?2,?3,?4,0,0)",
                    params![id, direct[0], direct[1], direct[2]],
                )
                .unwrap();
            }
        }
        let pid = i64::from(std::process::id());
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        conn.execute(
            "INSERT INTO watch_state VALUES(?1,'running',0,1,?2,?3,?4,?5,1,NULL,NULL)",
            params![
                encode_lossless_path(root),
                pid,
                boot.trim(),
                super::super::process_starttime(pid).unwrap(),
                unix_now()
            ],
        )
        .unwrap();
        conn
    }

    // Independent live oracle: visit the filesystem directly, including each
    // directory's own inode, without dir_stats, PathRequests or fold_children.
    fn live_totals(root: &Path, dedupe: bool) -> RecursiveStats {
        let mut result = RecursiveStats::default();
        let mut pending = vec![root.to_path_buf()];
        let mut seen = HashSet::new();
        while let Some(path) = pending.pop() {
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() {
                result.dirs += 1;
                result.allocated_size += crate::metadata::allocated_size(&metadata);
                pending.extend(
                    std::fs::read_dir(path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
            } else {
                result.files += 1;
                if !dedupe || metadata.nlink() <= 1 || seen.insert((metadata.dev(), metadata.ino()))
                {
                    result.allocated_size += crate::metadata::allocated_size(&metadata);
                }
            }
        }
        result
    }

    fn query(
        conn: &mut Connection,
        paths: &[PathBuf],
        dedupe: bool,
        sizes: bool,
    ) -> Option<Vec<RecursiveStats>> {
        let (requests, _) = canonical_requests(paths)?;
        query_canonical_roots(conn, &requests, dedupe, sizes)
    }

    #[test]
    fn overlapping_and_disjoint_roots_match_independent_live_totals_in_both_versions() {
        let (temp, mut conn) = fixture();
        for version in ["1", "2"] {
            conn.execute("UPDATE index_meta SET value=?1", [version])
                .unwrap();
            for paths in [
                vec![temp.path().to_path_buf()],
                vec![
                    temp.path().join("a"),
                    temp.path().join("ab"),
                    temp.path().join("b"),
                ],
                vec![
                    temp.path().to_path_buf(),
                    temp.path().join("a"),
                    temp.path().join("a/deep"),
                    temp.path().join("b"),
                ],
            ] {
                let requests = PathRequests::new(paths.clone());
                for dedupe in [false, true] {
                    let actual = query(&mut conn, &paths, dedupe, true).unwrap();
                    for (id, root) in requests.paths() {
                        assert_eq!(
                            actual[id],
                            live_totals(root, dedupe),
                            "root={} version={version} dedupe={dedupe}",
                            root.display()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn counts_do_not_require_size_or_hardlink_facts() {
        let (temp, mut conn) = fixture();
        conn.execute(
            "UPDATE dir_stats SET missing_sizes=1, missing_hardlink_metadata=2",
            [],
        )
        .unwrap();
        let paths = [temp.path().to_path_buf(), temp.path().join("a")];
        assert!(query(&mut conn, &paths, true, true).is_none());
        let actual = query(&mut conn, &paths, true, false).unwrap();
        for (id, root) in PathRequests::new(paths).paths() {
            let expected = live_totals(root, false);
            assert_eq!(
                (actual[id].files, actual[id].dirs),
                (expected.files, expected.dirs)
            );
        }
        conn.execute("UPDATE dir_stats SET missing_sizes=0", [])
            .unwrap();
        assert!(query(&mut conn, &[temp.path().to_path_buf()], false, true).is_some());
        assert!(query(&mut conn, &[temp.path().to_path_buf()], true, true).is_none());
    }

    #[test]
    fn missing_nonempty_rows_null_negative_and_overflow_facts_fall_back() {
        for invalid in [
            "DELETE FROM dir_stats WHERE dir_id=(SELECT id FROM dirs WHERE path=?1)",
            "UPDATE dir_stats SET files=NULL WHERE dir_id=(SELECT id FROM dirs WHERE path=?1)",
            "UPDATE dir_stats SET allocated_size=-1 WHERE dir_id=(SELECT id FROM dirs WHERE path=?1)",
            "UPDATE dir_stats SET missing_sizes=-1 WHERE dir_id=(SELECT id FROM dirs WHERE path=?1)",
        ] {
            let (temp, mut conn) = fixture();
            conn.execute(invalid, [encode_lossless_path(temp.path())])
                .unwrap();
            for paths in [
                vec![temp.path().to_path_buf()],
                vec![temp.path().to_path_buf(), temp.path().join("a")],
            ] {
                assert!(query(&mut conn, &paths, false, true).is_none(), "{invalid}");
            }
        }
        let (temp, mut conn) = fixture();
        conn.execute(
            "UPDATE dir_stats SET allocated_size=9223372036854775807",
            [],
        )
        .unwrap();
        assert!(query(&mut conn, &[temp.path().to_path_buf()], false, true).is_none());
        assert!(
            query(
                &mut conn,
                &[temp.path().to_path_buf(), temp.path().join("a")],
                false,
                true
            )
            .is_none()
        );
    }

    #[test]
    fn missing_directory_rows_and_unknown_stats_versions_fall_back() {
        let (temp, mut conn) = fixture();
        conn.execute(
            "DELETE FROM dirs WHERE path=?1",
            [encode_lossless_path(&temp.path().join("a/empty"))],
        )
        .unwrap();
        assert!(query(&mut conn, &[temp.path().to_path_buf()], false, true).is_none());
        assert!(
            query(
                &mut conn,
                &[temp.path().to_path_buf(), temp.path().join("a")],
                false,
                true
            )
            .is_none()
        );
        let (temp, mut conn) = fixture();
        conn.execute("UPDATE index_meta SET value='future'", [])
            .unwrap();
        assert!(query(&mut conn, &[temp.path().to_path_buf()], false, true).is_none());
        conn.execute("UPDATE index_meta SET value='1'", []).unwrap();
        conn.execute(
            "DELETE FROM dirs WHERE path=?1",
            [encode_lossless_path(temp.path())],
        )
        .unwrap();
        assert!(query(&mut conn, &[temp.path().to_path_buf()], false, true).is_none());
    }

    #[test]
    fn dirty_offline_expired_wrong_owner_and_uncovered_watchers_fall_back() {
        for invalid in [
            "UPDATE watch_state SET dirty=1",
            "UPDATE watch_state SET online=0",
            "UPDATE watch_state SET status='stopped'",
            "UPDATE watch_state SET heartbeat=0",
            "UPDATE watch_state SET owner_starttime=owner_starttime+1",
            "UPDATE watch_state SET owner_boot_id='wrong-boot'",
            "UPDATE watch_state SET watcher_pid=NULL",
            "UPDATE watch_state SET root=root||'/elsewhere'",
        ] {
            let (temp, mut conn) = fixture();
            conn.execute(invalid, []).unwrap();
            assert!(
                query(&mut conn, &[temp.path().to_path_buf()], true, true).is_none(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn watcher_proof_tracks_generation_not_harmless_heartbeat_renewals() {
        let (temp, conn) = fixture();
        let key = encode_lossless_path(temp.path());
        let original = coverage_proof(&conn, &key).unwrap();
        conn.execute("UPDATE watch_state SET heartbeat=heartbeat-1", [])
            .unwrap();
        assert!(coverage_proof(&conn, &key).unwrap() == original);
        conn.execute("UPDATE watch_state SET generation=generation+1", [])
            .unwrap();
        assert!(coverage_proof(&conn, &key).unwrap() != original);
    }

    #[test]
    fn disjoint_roots_share_coverage_without_crossing_component_boundaries() {
        let (temp, conn) = fixture();
        let root = encode_lossless_path(temp.path());
        let keys = [
            format!("{root}/a"),
            format!("{root}/ab"),
            format!("{root}/b"),
        ];
        let before = coverage_proofs(&conn, &keys).unwrap();
        assert_eq!(before[0].root, root);
        assert!(Rc::ptr_eq(&before[0], &before[1]));
        assert!(Rc::ptr_eq(&before[0], &before[2]));
        assert!(coverage_proof(&conn, &format!("{root}2/a")).is_none());

        conn.execute(
            "INSERT INTO watch_state SELECT root||'/a', status, dirty, online, watcher_pid,
                owner_boot_id, owner_starttime, heartbeat, generation+1, last_event, last_reconcile
             FROM watch_state WHERE root=?1",
            [&root],
        )
        .unwrap();
        let after = coverage_proofs(&conn, &keys).unwrap();
        assert_eq!(after[0].root, keys[0]);
        assert!(after[1] == before[1] && after[2] == before[2]);
        assert!(after != before);

        conn.execute("UPDATE watch_state SET heartbeat=0", [])
            .unwrap();
        assert!(coverage_proofs(&conn, &keys).is_none());
    }

    #[test]
    fn canonical_aliases_are_deduplicated_but_original_keys_are_preserved() {
        let (temp, mut conn) = fixture();
        let root = temp.path();
        let paths = [
            root.join("a"),
            root.join("b/link"),
            root.join("a/./deep/.."),
            root.join("a"),
        ];
        let (requests, aliases) = canonical_requests(&paths).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(aliases.len(), paths.len());
        let stats = query_canonical_roots(&mut conn, &requests, true, true).unwrap();
        let mapped: HashMap<_, _> = aliases
            .into_iter()
            .map(|(original, canonical)| (original, stats[requests.owner(&canonical).unwrap()]))
            .collect();
        assert_eq!(mapped.len(), 3); // The repeated exact argument has one key.
        for path in paths {
            assert_eq!(mapped[&path], live_totals(&root.join("a"), true));
        }
        assert!(query_recursive_roots(&[], true, true).unwrap().is_empty());
    }

    #[test]
    fn raw_bytes_percent_names_and_unicode_roots_are_lossless() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let temp = tempfile::tempdir().unwrap();
        for name in [
            OsString::from_vec(b"raw-\xff".to_vec()),
            OsString::from("raw-%FF"),
            OsString::from("λ"),
        ] {
            let root = temp.path().join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(root.join("child")).unwrap();
            std::fs::write(root.join("child/file"), b"data").unwrap();
            let mut conn = index_fixture(&root);
            let paths = [root.clone(), root.join("child")];
            let actual = query(&mut conn, &paths, true, true).unwrap();
            for (id, path) in PathRequests::new(paths).paths() {
                assert_eq!(actual[id], live_totals(path, true));
            }
        }
    }

    #[test]
    fn root_ranges_exclude_prefix_siblings_and_include_filesystem_root() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dirs(id INTEGER PRIMARY KEY, path TEXT UNIQUE);
             CREATE TABLE entries(dir_id INTEGER);
             CREATE INDEX idx_entries_dir ON entries(dir_id);
             CREATE TABLE dir_stats(dir_id INTEGER PRIMARY KEY, allocated_size INTEGER,
                 files INTEGER, dirs INTEGER, missing_sizes INTEGER, missing_hardlink_metadata INTEGER);
             INSERT INTO dirs VALUES(1,'/'),(2,'/a'),(3,'/ab'),(4,'/a/deep');
             INSERT INTO dir_stats VALUES(1,10,1,2,0,0),(2,20,2,1,0,0),
                 (3,30,3,0,0,0),(4,40,4,0,0,0);",
        ).unwrap();
        let requests = PathRequests::new([PathBuf::from("/a"), PathBuf::from("/ab")]);
        let mut totals = vec![DirectTotals::default(); requests.len()];
        aggregate_disjoint_roots(&conn, &requests, &mut totals).unwrap();
        assert_eq!(
            totals[0].stats(true, false).unwrap(),
            RecursiveStats {
                allocated_size: 60,
                files: 6,
                dirs: 1,
            }
        );
        assert_eq!(
            totals[1].stats(true, false).unwrap(),
            RecursiveStats {
                allocated_size: 30,
                files: 3,
                dirs: 0,
            }
        );
        let requests = PathRequests::new([PathBuf::from("/"), PathBuf::from("/a")]);
        let mut totals = vec![DirectTotals::default(); requests.len()];
        aggregate_union_forest(&conn, &requests, &mut totals).unwrap();
        assert_eq!(
            totals[0].stats(true, false).unwrap(),
            RecursiveStats {
                allocated_size: 100,
                files: 10,
                dirs: 3,
            }
        );
        assert_eq!(
            totals[1].stats(true, false).unwrap(),
            RecursiveStats {
                allocated_size: 60,
                files: 6,
                dirs: 1,
            }
        );
    }
}
