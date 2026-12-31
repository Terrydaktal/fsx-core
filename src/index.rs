use crate::metadata::EntryKind;
use std::path::PathBuf;
use std::time::SystemTime;

#[cfg(feature = "index")]
use std::collections::{HashMap, HashSet};
#[cfg(feature = "index")]
use std::ffi::OsString;
#[cfg(feature = "index")]
use std::path::{Component, Path};

#[cfg(feature = "index")]
mod listing;
#[cfg(feature = "index")]
mod requested;
#[cfg(feature = "scan")]
pub use requested::query_visible_levels;
#[cfg(feature = "index")]
pub use requested::{CoverageProof, query_prepared_roots, query_recursive_roots, watch_coverage};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexFreshness {
    pub root: PathBuf,
    pub generation: u64,
    pub complete: bool,
    pub updated: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct IndexedEntry {
    pub path: PathBuf,
    pub kind: EntryKind,
    pub logical_size: Option<u64>,
    pub allocated_size: Option<u64>,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IndexAggregate {
    pub logical_size: u64,
    pub allocated_size: u64,
    pub files: u64,
    pub dirs: u64,
}

pub trait IndexQuery {
    type Error;

    fn freshness(&self, root: &std::path::Path) -> Result<Option<IndexFreshness>, Self::Error>;

    fn entries(&self, root: &std::path::Path) -> Result<Vec<IndexedEntry>, Self::Error>;

    fn aggregate(&self, root: &std::path::Path) -> Result<Option<IndexAggregate>, Self::Error>;
}

#[cfg(feature = "index")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RecursiveStats {
    pub allocated_size: u64,
    pub files: u64,
    pub dirs: u64,
}

#[cfg(feature = "index")]
impl RecursiveStats {
    /// Inotify on a directory misses writes via an unwatched hardlink.
    /// Only probe groups that the watcher cannot fully account for.
    pub fn aliases_current(conn: &rusqlite::Connection, watch: &str) -> bool {
        Self::aliases_current_under(conn, watch, watch)
    }

    /// An unrelated inode elsewhere in a large watch must not force a
    /// live scan. Match *any* member under the requested subtree, not just
    /// the representative (which may be in a different directory).
    pub fn aliases_current_under(conn: &rusqlite::Connection, watch: &str, root: &str) -> bool {
        fn check(conn: &rusqlite::Connection, watch: &str, root: &str) -> Option<()> {
            let some = conn
                .prepare_cached("SELECT 1 FROM watch_alias_checks WHERE root=?1 LIMIT 1")
                .ok()?
                .exists([watch])
                .ok()?;
            if !some {
                return Some(());
            }
            let mut stmt = conn.prepare_cached(if root==watch {
                "SELECT path,value,device,inode,link_count,size,allocated_size,mtime
                 FROM watch_alias_probes WHERE root=?1"
            } else {
                "SELECT path,value,device,inode,link_count,size,allocated_size,mtime
                 FROM watch_alias_probes WHERE root=?1 AND (device,inode) IN (
                    SELECT e.device,e.inode FROM dirs d CROSS JOIN entries e INDEXED BY idx_entries_hardlink_candidates
                    ON e.dir_id=d.id WHERE e.kind<>1 AND e.link_count>1
                    AND (d.path=?2 OR (d.path>=?3 AND d.path<?4)))"
            }).ok()?;
            let mut rows = if root == watch {
                stmt.query([watch])
            } else {
                stmt.query(rusqlite::params![
                    watch,
                    root,
                    format!("{root}/"),
                    format!("{root}0")
                ])
            }
            .ok()?;
            let watched = crate::path::decode_lossless_path(watch);
            if !watched.is_absolute()
                || watched
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return None;
            }
            while let Some(row) = rows.next().ok()? {
                let mut path =
                    crate::path::decode_lossless_path(row.get_ref(0).ok()?.as_str().ok()?);
                let name = crate::path::decode_lossless_path(row.get_ref(1).ok()?.as_str().ok()?);
                if !path.starts_with(&watched)
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                    || name.file_name()? != name.as_os_str()
                {
                    return None;
                }
                path.push(name);
                let m = crate::metadata::metadata_snapshot_for(&path).ok()?;
                let modified = match m.modified?.duration_since(SystemTime::UNIX_EPOCH) {
                    Ok(delta) => i64::try_from(delta.as_nanos()).ok()?,
                    Err(before) => -i64::try_from(before.duration().as_nanos()).ok()?,
                };
                if m.device? != row.get::<_, u64>(2).ok()?
                    || m.inode? != row.get::<_, u64>(3).ok()?
                    || m.links? != row.get::<_, u64>(4).ok()?
                    || m.logical_size != row.get::<_, u64>(5).ok()?
                    || m.allocated_size != row.get::<_, u64>(6).ok()?
                    || modified != row.get::<_, i64>(7).ok()?
                {
                    return None;
                }
            }
            Some(())
        }
        // Older daemons have no probe view. Trust only fully accounted-for
        // groups inside this watch; an incomplete group needs a live scan.
        if conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='view' AND name='watch_alias_probes')",
            [],|r|r.get::<_,bool>(0)).unwrap_or(false) {
            conn.query_row("SELECT 1 FROM watch_alias_roots WHERE root=?1", [watch], |_| Ok(())).is_ok() && check(conn, watch, root).is_some()
        } else {
            let prefix = if watch == "/" { "/".to_owned() } else { format!("{watch}/") };
            let end = format!("{}0",watch.trim_end_matches('/'));
            conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM entries e JOIN dirs d ON d.id=e.dir_id
                WHERE e.link_count>1 AND e.kind<>1 AND (d.path=?1 OR (d.path>=?2 AND d.path<?3))
                GROUP BY e.device,e.inode HAVING count(*)<>max(e.link_count) OR min(e.link_count)<>max(e.link_count))",
                rusqlite::params![watch,prefix,end],|r|r.get::<_,bool>(0)).unwrap_or(false)
        }
    }
}

#[cfg(feature = "index")]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecursiveStatsBatch {
    pub root: RecursiveStats,
    pub children: HashMap<OsString, RecursiveStats>,
}

#[cfg(feature = "index")]
/// Query recursive allocated sizes from a clean, live fsxd index.
/// Returns `None` when the index is absent, stale, incomplete, or predates the
/// allocated-size column, allowing callers to use their live scanner safely.
pub fn query_recursive_stats(root: &Path) -> Option<RecursiveStats> {
    query_recursive_stats_batch(root, false).map(|batch| batch.root)
}

#[cfg(feature = "index")]
/// Query a root and all of its immediate directory children in one index pass.
/// When requested, hardlinks are deduplicated globally for the root and
/// independently inside each child, matching a live recursive scan.
pub fn query_recursive_stats_batch(
    root: &Path,
    dedupe_hardlinks: bool,
) -> Option<RecursiveStatsBatch> {
    query_recursive_stats_batch_with_metrics(root, dedupe_hardlinks, true, None)
}

#[cfg(feature = "index")]
/// Query recursive counts without requiring size or hard-link metadata.
/// Counts remain usable while an index is being refreshed for size facts.
pub fn query_recursive_counts_batch(
    root: &Path,
    dedupe_hardlinks: bool,
) -> Option<RecursiveStatsBatch> {
    query_recursive_stats_batch_with_metrics(root, dedupe_hardlinks, false, None)
}

#[cfg(feature = "index")]
/// Retain only the live immediate-child metadata already visited for a listing.
pub fn query_recursive_listing(
    root: &Path,
    dedupe_hardlinks: bool,
    require_sizes: bool,
) -> Option<(RecursiveStatsBatch, crate::metadata::TopLevelMetadata)> {
    let mut entries = Vec::new();
    let stats = query_recursive_stats_batch_with_metrics(
        root,
        dedupe_hardlinks,
        require_sizes,
        Some(&mut entries),
    )?;
    Some((stats, entries))
}

#[cfg(feature = "index")]
/// Listing variant for invocation-local, already resolved root facts.
/// `root` must be an absolute canonical directory path and `root_metadata` must
/// be its freshly read metadata. Descendant metadata and index freshness are
/// still checked by this function; these facts must not be cached between runs.
pub fn query_recursive_listing_prepared(
    root: &Path,
    root_metadata: &std::fs::Metadata,
    dedupe_hardlinks: bool,
    require_sizes: bool,
) -> Option<(RecursiveStatsBatch, crate::metadata::TopLevelMetadata)> {
    let mut entries = Vec::new();
    let stats = query_recursive_stats_canonical(
        root,
        root_metadata,
        dedupe_hardlinks,
        require_sizes,
        Some(&mut entries),
    )?;
    Some((stats, entries))
}

#[cfg(all(test, feature = "index"))]
const CHILD_STATS_QUERY: &str = "WITH subtree AS (
    SELECT CASE WHEN d.path = ?1 THEN '' ELSE substr(d.path, length(?2) + 1) END AS relative,
           s.allocated_size, s.files, s.dirs, s.missing_sizes, s.missing_hardlink_metadata
    FROM dirs d LEFT JOIN dir_stats s ON s.dir_id = d.id
    WHERE d.path = ?1 OR (d.path >= ?2 AND d.path < ?3)
)
SELECT CASE WHEN instr(relative, '/') = 0 THEN relative
            ELSE substr(relative, 1, instr(relative, '/') - 1) END AS child,
       COALESCE(SUM(allocated_size), 0), COALESCE(SUM(files), 0), COALESCE(SUM(dirs), 0),
       COALESCE(SUM(missing_sizes), 0), COALESCE(SUM(missing_hardlink_metadata), 0)
FROM subtree GROUP BY child";

#[cfg(feature = "index")]
fn query_recursive_stats_batch_with_metrics(
    root: &Path,
    dedupe_hardlinks: bool,
    require_sizes: bool,
    top_entries: Option<&mut crate::metadata::TopLevelMetadata>,
) -> Option<RecursiveStatsBatch> {
    let root = std::fs::canonicalize(root).ok()?;
    let metadata = std::fs::symlink_metadata(&root).ok()?;
    query_recursive_stats_canonical(
        &root,
        &metadata,
        dedupe_hardlinks,
        require_sizes,
        top_entries,
    )
}

#[cfg(feature = "index")]
fn query_recursive_stats_canonical(
    root: &Path,
    root_metadata: &std::fs::Metadata,
    dedupe_hardlinks: bool,
    require_sizes: bool,
    top_entries: Option<&mut crate::metadata::TopLevelMetadata>,
) -> Option<RecursiveStatsBatch> {
    if !root.is_absolute() || !root_metadata.is_dir() {
        return None;
    }
    let db_path = database_read_path()?;
    let mut conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    query_recursive_stats_connection(
        &mut conn,
        root,
        root_metadata,
        dedupe_hardlinks,
        require_sizes,
        top_entries,
    )
}

#[cfg(feature = "index")]
fn query_recursive_stats_connection(
    conn: &mut rusqlite::Connection,
    root: &Path,
    root_metadata: &std::fs::Metadata,
    dedupe_hardlinks: bool,
    require_sizes: bool,
    mut top_entries: Option<&mut crate::metadata::TopLevelMetadata>,
) -> Option<RecursiveStatsBatch> {
    let root_key = crate::path::encode_lossless_path(root);
    let prefix = if root_key == "/" {
        "/".to_owned()
    } else {
        format!("{root_key}/")
    };
    let prefix_end = format!("{}0", prefix.trim_end_matches('/'));
    let tx = conn.transaction().ok()?;
    let proof = requested::coverage_proof(&tx, &root_key)?;
    if require_sizes && !RecursiveStats::aliases_current_under(&tx, &proof.root, &root_key) {
        return None;
    }
    let stats_ready: bool = tx
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dir_stats'
             ) AND EXISTS(
                 SELECT 1 FROM index_meta
                 WHERE key = 'dir_stats_version' AND value IN ('1', '2')
             )",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if !stats_ready {
        return None;
    }

    let mut batch = listing::aggregate(
        &tx,
        &root_key,
        &prefix,
        &prefix_end,
        require_sizes,
        dedupe_hardlinks,
    )?;
    let root_size = crate::metadata::allocated_size(root_metadata);
    batch.root.allocated_size = batch.root.allocated_size.checked_add(root_size)?;
    batch.root.dirs = batch.root.dirs.checked_add(1)?;

    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        if top_entries.is_none() && !entry.file_type().ok()?.is_dir() {
            continue;
        }
        // DirEntry::metadata is no-follow. On Unix it can use the open
        // directory descriptor instead of rebuilding a path per child.
        let metadata = entry.metadata().ok()?;
        if metadata.is_dir() {
            let child = batch.children.entry(entry.file_name()).or_default();
            child.allocated_size = child
                .allocated_size
                .checked_add(crate::metadata::allocated_size(&metadata))?;
            child.dirs = child.dirs.checked_add(1)?;
        }
        if let Some(entries) = top_entries.as_deref_mut() {
            entries.push((entry.file_name(), metadata));
        }
    }

    if require_sizes && dedupe_hardlinks {
        deduct_duplicate_hardlinks(&tx, &root_key, &prefix, &prefix_end, &mut batch)?;
    }
    tx.commit().ok()?;
    if requested::coverage_proof(conn, &root_key)? != proof {
        return None;
    }
    Some(batch)
}

#[cfg(feature = "index")]
const HARDLINK_QUERY: &str = "SELECT d.path, e.device, e.inode, e.allocated_size
    FROM dirs d
    CROSS JOIN entries e INDEXED BY idx_entries_hardlink_candidates ON e.dir_id = d.id
    WHERE e.link_count > 1 AND e.kind <> 1
      AND (d.path = ?1 OR (d.path >= ?2 AND d.path < ?3))";

#[cfg(feature = "index")]
const CANDIDATE_FIRST_HARDLINK_QUERY: &str = "SELECT d.path, e.device, e.inode, e.allocated_size
    FROM entries e INDEXED BY idx_entries_hardlink_candidates
    CROSS JOIN dirs d ON d.id = e.dir_id
    WHERE e.link_count > 1 AND e.kind <> 1
      AND (d.path = ?1 OR (d.path >= ?2 AND d.path < ?3))";

#[cfg(feature = "index")]
fn hardlink_query(conn: &rusqlite::Connection, root: &str, directories: u64) -> &'static str {
    if root == "/" {
        return CANDIDATE_FIRST_HARDLINK_QUERY;
    }
    if directories >= 256 {
        // Broad listings can contain millions of directories but only a few
        // hardlinks. A bounded probe avoids replacing a cheap candidate walk
        // with a lookup for every directory. Small subtrees need no probe.
        let bound = directories.min(4096);
        let candidates: rusqlite::Result<u64> = conn.query_row(
            "SELECT COUNT(*) FROM (SELECT 1 FROM entries INDEXED BY idx_entries_hardlink_candidates
             WHERE link_count > 1 AND kind <> 1 LIMIT ?1)",
            [bound + 1],
            |row| row.get(0),
        );
        if candidates.is_ok_and(|count| count <= bound) {
            return CANDIDATE_FIRST_HARDLINK_QUERY;
        }
    }
    HARDLINK_QUERY
}

#[cfg(feature = "index")]
fn deduct_duplicate_hardlinks(
    conn: &rusqlite::Connection,
    root: &str,
    prefix: &str,
    prefix_end: &str,
    batch: &mut RecursiveStatsBatch,
) -> Option<()> {
    let mut stmt = conn
        .prepare(hardlink_query(conn, root, batch.root.dirs))
        .ok()?;
    let mut rows = stmt
        .query(rusqlite::params![root, prefix, prefix_end])
        .ok()?;
    let mut root_seen = HashSet::new();
    let mut child_seen: HashMap<OsString, HashSet<(i64, i64)>> = HashMap::new();
    while let Some(row) = rows.next().ok()? {
        let parent = row.get_ref(0).ok()?.as_str().ok()?;
        let device: i64 = row.get(1).ok()?;
        let inode: i64 = row.get(2).ok()?;
        let allocated_size: i64 = row.get(3).ok()?;
        if device < 0 || inode < 0 || allocated_size < 0 {
            return None;
        }
        let identity = (device, inode);
        if !root_seen.insert(identity) {
            batch.root.allocated_size = batch
                .root
                .allocated_size
                .checked_sub(allocated_size as u64)?;
        }
        if parent == root {
            continue;
        }
        let component = parent
            .strip_prefix(prefix)?
            .split('/')
            .next()
            .filter(|s| !s.is_empty())?;
        let decoded;
        let name = if component.contains('%') {
            decoded = indexed_child_name(parent, prefix)?;
            decoded.as_os_str()
        } else {
            std::ffi::OsStr::new(component)
        };
        let seen = if let Some(seen) = child_seen.get_mut(name) {
            seen
        } else {
            child_seen.entry(name.to_owned()).or_default()
        };
        if !seen.insert(identity) {
            let child = batch.children.get_mut(name)?;
            child.allocated_size = child.allocated_size.checked_sub(allocated_size as u64)?;
        }
    }
    Some(())
}

#[cfg(feature = "index")]
fn indexed_child_name(path: &str, prefix: &str) -> Option<OsString> {
    let encoded = path.strip_prefix(prefix)?.split('/').next()?;
    if encoded.is_empty() {
        return None;
    }
    let decoded = crate::path::decode_lossless_path(encoded);
    let mut components = decoded.components();
    let Component::Normal(name) = components.next()? else {
        return None;
    };
    components.next().is_none().then(|| name.to_os_string())
}

/// Return the canonical fsx cache directory.
#[cfg(feature = "index")]
pub use crate::snapshot::{cache_dir, legacy_cache_dir};

/// Return the canonical shared index database path.
#[cfg(feature = "index")]
pub fn database_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FSX_INDEX_DB") {
        return Some(PathBuf::from(path));
    }
    Some(cache_dir()?.join("index/fsx.db"))
}

/// Return the old database path when the caller needs to migrate or read it.
#[cfg(feature = "index")]
pub fn legacy_database_path() -> Option<PathBuf> {
    if std::env::var_os("FSX_INDEX_DB").is_some() {
        return None;
    }
    Some(legacy_cache_dir()?.join("index/unearth.db"))
}

/// Prefer the canonical database, falling back to the legacy database while
/// an installation is being migrated.
#[cfg(feature = "index")]
pub fn database_read_path() -> Option<PathBuf> {
    let canonical = database_path()?;
    if canonical.is_file() {
        return Some(canonical);
    }
    legacy_database_path()
        .filter(|legacy| legacy.is_file())
        .or(Some(canonical))
}

#[cfg(feature = "index")]
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(all(test, feature = "index"))]
fn process_starttime(pid: i64) -> Option<i64> {
    crate::process::starttime(u32::try_from(pid).ok()?).and_then(|t| i64::try_from(t).ok())
}

#[cfg(all(test, feature = "index"))]
mod tests {
    use super::*;

    #[test]
    fn alias_probes_scope_by_membership_not_representative() {
        // The representative is deliberately invalid. A query for a sibling
        // must not touch it, but *both* subtrees containing a member must.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("
            CREATE TABLE watch_alias_roots(root TEXT PRIMARY KEY);
            CREATE TABLE watch_alias_checks(root TEXT, device INTEGER, inode INTEGER);
            CREATE VIEW watch_alias_probes AS SELECT root,'../invalid' path,'name' value,device,inode,3 link_count,0 size,0 allocated_size,0 mtime FROM watch_alias_checks;
            CREATE TABLE dirs(id INTEGER PRIMARY KEY,path TEXT UNIQUE);
            CREATE TABLE entries(dir_id INTEGER,device INTEGER,inode INTEGER,kind INTEGER,link_count INTEGER);
            CREATE INDEX idx_entries_hardlink_candidates ON entries(dir_id,device,inode) WHERE link_count > 1 AND kind <> 1;
            INSERT INTO watch_alias_roots VALUES('/test');
            INSERT INTO watch_alias_checks VALUES('/test',7,11);
            INSERT INTO dirs VALUES(1,'/test/one'),(2,'/test/two/nested'),(3,'/test/tw');
            INSERT INTO entries VALUES(1,7,11,0,3),(2,7,11,0,3),(3,8,11,0,2);
        ").unwrap();
        for root in ["/test", "/test/one", "/test/two", "/test/two/nested"] {
            assert!(!RecursiveStats::aliases_current_under(&conn, "/test", root));
        }
        assert!(RecursiveStats::aliases_current_under(
            &conn, "/test", "/test/tw"
        ));
        assert!(!RecursiveStats::aliases_current(&conn, "/other"));
    }

    #[test]
    fn grouped_stats_return_one_row_per_child_and_preserve_missing_metadata() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE dirs(id INTEGER PRIMARY KEY, path TEXT UNIQUE);
            CREATE TABLE dir_stats(dir_id INTEGER PRIMARY KEY, allocated_size INTEGER, files INTEGER,
            dirs INTEGER, missing_sizes INTEGER, missing_hardlink_metadata INTEGER);
            INSERT INTO dirs VALUES(1, '/r'), (2, '/r/a'), (3, '/r/a/deep'), (4, '/r/ab'), (5, '/rr');
            INSERT INTO dir_stats VALUES(1, 10, 1, 2, 0, 0), (2, 20, 2, 1, 0, 0),
            (3, 30, 3, 0, 1, 2), (4, 40, 4, 0, 0, 0), (5, 999, 99, 99, 0, 0);").unwrap();
        let mut statement = conn.prepare(CHILD_STATS_QUERY).unwrap();
        let rows: Vec<_> = statement
            .query_map(["/r", "/r/", "/r0"], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u64>(3)?,
                    row.get::<_, u64>(4)?,
                    row.get::<_, u64>(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("".into(), 10, 1, 2, 0, 0),
                ("a".into(), 50, 5, 1, 1, 2),
                ("ab".into(), 40, 4, 0, 0, 0)
            ]
        );
    }

    #[test]
    fn hardlinks_are_deduped_globally_and_per_child() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dirs(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE);
             CREATE TABLE entries(
                 dir_id INTEGER NOT NULL,
                 kind INTEGER NOT NULL,
                 allocated_size INTEGER,
                 device INTEGER,
                 inode INTEGER,
                 link_count INTEGER
             );
             CREATE INDEX idx_entries_hardlink_candidates
                 ON entries(dir_id, device, inode, allocated_size)
                 WHERE link_count > 1 AND kind <> 1;
             INSERT INTO dirs(id, path) VALUES
                 (1, '/root'), (2, '/root/a'), (3, '/root/b');
             INSERT INTO entries(
                 dir_id, kind, allocated_size, device, inode, link_count
             ) VALUES
                 (2, 0, 100, 8, 42, 3),
                 (2, 0, 100, 8, 42, 3),
                 (3, 0, 100, 8, 42, 3);",
        )
        .unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {HARDLINK_QUERY}"))
            .unwrap()
            .query_map(["/root", "/root/", "/root0"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH e") && step.contains("dir_id=?")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|step| step.contains("SCAN e")), "{plan:?}");
        assert_eq!(hardlink_query(&conn, "/root/a", 1), HARDLINK_QUERY);
        assert_eq!(
            hardlink_query(&conn, "/root", 1024),
            CANDIDATE_FIRST_HARDLINK_QUERY
        );
        assert_eq!(
            hardlink_query(&conn, "/", 1),
            CANDIDATE_FIRST_HARDLINK_QUERY
        );
        let candidate_paths: Vec<String> = conn
            .prepare(CANDIDATE_FIRST_HARDLINK_QUERY)
            .unwrap()
            .query_map(["/root", "/root/", "/root0"], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(candidate_paths, ["/root/a", "/root/a", "/root/b"]);
        let mut batch = RecursiveStatsBatch {
            root: RecursiveStats {
                allocated_size: 300,
                files: 3,
                dirs: 3,
            },
            children: HashMap::from([
                (
                    OsString::from("a"),
                    RecursiveStats {
                        allocated_size: 200,
                        files: 2,
                        dirs: 1,
                    },
                ),
                (
                    OsString::from("b"),
                    RecursiveStats {
                        allocated_size: 100,
                        files: 1,
                        dirs: 1,
                    },
                ),
            ]),
        };

        deduct_duplicate_hardlinks(&conn, "/root", "/root/", "/root0", &mut batch).unwrap();

        assert_eq!(batch.root.allocated_size, 100);
        assert_eq!(batch.children[&OsString::from("a")].allocated_size, 100);
        assert_eq!(batch.children[&OsString::from("b")].allocated_size, 100);
    }

    #[cfg(unix)]
    #[test]
    fn indexed_child_names_round_trip_losslessly_without_percent_collisions() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let root = Path::new("/tmp/index-root");
        let prefix = format!("{}/", crate::path::encode_lossless_path(root));
        let raw_name = OsString::from_vec(b"raw-\xff".to_vec());
        let literal_name = OsString::from("raw-%FF");
        let raw_path = crate::path::encode_lossless_path(&root.join(&raw_name));
        let literal_path = crate::path::encode_lossless_path(&root.join(&literal_name));

        assert_ne!(raw_path, literal_path);
        assert_eq!(
            indexed_child_name(&raw_path, &prefix)
                .expect("decode raw child")
                .as_bytes(),
            raw_name.as_bytes()
        );
        assert_eq!(
            indexed_child_name(&literal_path, &prefix).expect("decode literal child"),
            literal_name
        );
    }
}
