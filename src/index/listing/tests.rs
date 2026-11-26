use super::super::{CHILD_STATS_QUERY, deduct_duplicate_hardlinks, requested};
use super::*;
use crate::path::{decode_lossless_path, encode_lossless_path};
use std::ffi::OsString;
use std::path::Path;

fn schema(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE dirs(id INTEGER PRIMARY KEY,path TEXT UNIQUE NOT NULL);
      CREATE TABLE dir_stats(dir_id INTEGER PRIMARY KEY,allocated_size INTEGER,files INTEGER,
        dirs INTEGER,missing_sizes INTEGER,missing_hardlink_metadata INTEGER);
      CREATE TABLE entries(dir_id INTEGER,kind INTEGER,allocated_size INTEGER,
        device INTEGER,inode INTEGER,link_count INTEGER);
      CREATE INDEX idx_entries_dirs ON entries(dir_id);
      CREATE INDEX idx_entries_hardlink_candidates ON entries(dir_id,device,inode,allocated_size)
        WHERE link_count>1 AND kind<>1;
      CREATE TABLE index_meta(key TEXT PRIMARY KEY,value TEXT);
      INSERT INTO index_meta VALUES('dir_stats_version','2');
      CREATE TABLE watch_state(root TEXT PRIMARY KEY,status TEXT,dirty INTEGER,online INTEGER,
        watcher_pid INTEGER,owner_boot_id TEXT,owner_starttime INTEGER,heartbeat INTEGER,
        generation INTEGER,last_event INTEGER,last_reconcile INTEGER);",
    )
    .unwrap();
}

fn range(root: &str) -> (String, String) {
    let prefix = if root == "/" {
        "/".to_owned()
    } else {
        format!("{root}/")
    };
    let end = format!("{}0", prefix.trim_end_matches('/'));
    (prefix, end)
}

// The pre-optimization SQL is intentionally a separate compatibility oracle:
// it does not use the ordered fold, bucket validation or directory-row guard.
fn original(conn: &Connection, root: &str) -> Option<RecursiveStatsBatch> {
    let (prefix, end) = range(root);
    let mut batch = RecursiveStatsBatch::default();
    let mut stmt = conn.prepare(CHILD_STATS_QUERY).ok()?;
    let mut rows = stmt.query(params![root, prefix, end]).ok()?;
    while let Some(row) = rows.next().ok()? {
        let name = row.get_ref(0).ok()?.as_str().ok()?;
        let stats = RecursiveStats {
            allocated_size: row.get(1).ok()?,
            files: row.get(2).ok()?,
            dirs: row.get(3).ok()?,
        };
        batch.root.allocated_size = batch
            .root
            .allocated_size
            .checked_add(stats.allocated_size)?;
        batch.root.files = batch.root.files.checked_add(stats.files)?;
        batch.root.dirs = batch.root.dirs.checked_add(stats.dirs)?;
        if !name.is_empty() {
            batch
                .children
                .insert(decode_lossless_path(name).into_os_string(), stats);
        }
    }
    Some(batch)
}

fn synthetic(paths: &[String], hardlinks: bool) -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    schema(&conn);
    let mut subdirs = HashMap::<&str, i64>::new();
    for path in paths {
        if path == "/" {
            continue;
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            *subdirs
                .entry(if parent.is_empty() { "/" } else { parent })
                .or_default() += 1;
        }
    }
    let tx = conn.transaction().unwrap();
    for (index, path) in paths.iter().enumerate() {
        let id = index as i64 + 1;
        let dirs = subdirs.get(path.as_str()).copied().unwrap_or(0);
        tx.execute("INSERT INTO dirs VALUES(?1,?2)", params![id, path])
            .unwrap();
        tx.execute(
            "INSERT INTO dir_stats VALUES(?1,?2,2,?3,0,0)",
            params![id, 4096 * (dirs + 2), dirs],
        )
        .unwrap();
        if hardlinks {
            // Each directory's two files alias one global inode. Both root and
            // child accounting must retain their own independent identity set.
            for _ in 0..2 {
                tx.execute("INSERT INTO entries VALUES(?1,0,4096,8,42,999999)", [id])
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    conn
}

fn small() -> Connection {
    synthetic(
        &["/r", "/r/a", "/r/a/z", "/r/a!", "/r/a!/z", "/r/ab", "/rr"].map(str::to_owned),
        true,
    )
}

#[test]
fn both_folds_match_original_and_independent_totals_with_noncontiguous_siblings() {
    let conn = small();
    let expected = RecursiveStatsBatch {
        root: RecursiveStats {
            allocated_size: 4096 * 17,
            files: 12,
            dirs: 5,
        },
        children: HashMap::from([
            (
                OsString::from("a"),
                RecursiveStats {
                    allocated_size: 4096 * 5,
                    files: 4,
                    dirs: 1,
                },
            ),
            (
                OsString::from("a!"),
                RecursiveStats {
                    allocated_size: 4096 * 5,
                    files: 4,
                    dirs: 1,
                },
            ),
            (
                OsString::from("ab"),
                RecursiveStats {
                    allocated_size: 4096 * 2,
                    files: 2,
                    dirs: 0,
                },
            ),
        ]),
    };
    assert_eq!(original(&conn, "/r"), Some(expected.clone()));
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        let mut batch =
            aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, true, strategy).unwrap();
        assert_eq!(batch, expected, "{strategy:?}");
        deduct_duplicate_hardlinks(&conn, "/r", "/r/", "/r0", &mut batch).unwrap();
        assert_eq!(
            batch.root,
            RecursiveStats {
                allocated_size: 4096 * 6,
                files: 12,
                dirs: 5
            }
        );
        assert_eq!(
            batch.children[&OsString::from("a")].allocated_size,
            4096 * 2
        );
        assert_eq!(
            batch.children[&OsString::from("a!")].allocated_size,
            4096 * 2
        );
        assert_eq!(batch.children[&OsString::from("ab")].allocated_size, 4096);
    }
}

#[test]
fn root_slash_does_not_double_count_the_exact_root_row() {
    let conn = synthetic(&["/", "/a", "/a!", "/a/z"].map(str::to_owned), false);
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        assert_eq!(
            aggregate_with_strategy(&conn, "/", "/", "0", true, false, strategy),
            original(&conn, "/")
        );
    }
}

#[cfg(unix)]
#[test]
fn encoded_invalid_bytes_and_literal_percent_names_remain_distinct() {
    use std::os::unix::ffi::OsStringExt;
    let raw = OsString::from_vec(b"raw-\xff".to_vec());
    let percent = OsString::from("raw-%FF");
    let paths = [
        Path::new("/r").to_path_buf(),
        Path::new("/r").join(&raw),
        Path::new("/r").join(&percent),
    ];
    let conn = synthetic(&paths.map(|path| encode_lossless_path(&path)), false);
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        let batch =
            aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, false, strategy).unwrap();
        assert_eq!(batch, original(&conn, "/r").unwrap());
        assert_eq!(batch.children.len(), 2);
        assert_eq!(batch.children[&raw].allocated_size, 8192);
        assert_eq!(batch.children[&percent].allocated_size, 8192);
    }
}

#[test]
fn malformed_or_missing_direct_facts_never_look_complete() {
    for mutation in [
        "UPDATE dir_stats SET allocated_size=NULL WHERE dir_id=2",
        "UPDATE dir_stats SET allocated_size=-1 WHERE dir_id=2",
        "UPDATE dir_stats SET allocated_size=1.5 WHERE dir_id=2",
        "UPDATE dir_stats SET allocated_size='garbage' WHERE dir_id=2",
        "UPDATE dir_stats SET files=NULL WHERE dir_id=2",
        "UPDATE dir_stats SET dirs=-1 WHERE dir_id=2",
        "UPDATE dir_stats SET missing_sizes=NULL WHERE dir_id=2",
        "UPDATE dir_stats SET missing_hardlink_metadata=-1 WHERE dir_id=2",
        "DELETE FROM dir_stats WHERE dir_id=2",
        "DELETE FROM dirs WHERE id=3",
        "DELETE FROM dirs WHERE id=1",
    ] {
        let conn = small();
        conn.execute(mutation, []).unwrap();
        for strategy in [Strategy::Grouped, Strategy::Ordered] {
            assert!(
                aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, true, strategy).is_none(),
                "{strategy:?}: {mutation}"
            );
        }
    }
    let conn = small();
    conn.execute(
        "UPDATE dir_stats SET allocated_size=?1 WHERE dir_id IN (2,3)",
        [i64::MAX],
    )
    .unwrap();
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        assert!(
            aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, false, strategy).is_none(),
            "{strategy:?}: overflow"
        );
    }
}

#[test]
fn absent_empty_facts_and_unknown_size_counts_keep_existing_semantics() {
    let conn = small();
    conn.execute(
        "UPDATE dir_stats SET missing_sizes=1,missing_hardlink_metadata=1",
        [],
    )
    .unwrap();
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        assert!(
            aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, false, strategy).is_none()
        );
        let batch =
            aggregate_with_strategy(&conn, "/r", "/r/", "/r0", false, true, strategy).unwrap();
        assert_eq!((batch.root.files, batch.root.dirs), (12, 5));
    }
    conn.execute("UPDATE dir_stats SET missing_sizes=0", [])
        .unwrap();
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        assert!(
            aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, false, strategy).is_some()
        );
        assert!(aggregate_with_strategy(&conn, "/r", "/r/", "/r0", true, true, strategy).is_none());
    }
    let empty = Connection::open_in_memory().unwrap();
    schema(&empty);
    empty
        .execute("INSERT INTO dirs VALUES(1,'/empty')", [])
        .unwrap();
    for strategy in [Strategy::Grouped, Strategy::Ordered] {
        assert_eq!(
            aggregate_with_strategy(&empty, "/empty", "/empty/", "/empty0", true, true, strategy),
            Some(RecursiveStatsBatch::default())
        );
    }
}

#[test]
fn ordered_query_uses_prefix_index_without_temporary_grouping_or_sorting() {
    let conn = small();
    for (query, temp_expected) in [(GROUPED, true), (ORDERED_ROWS, false)] {
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
            .unwrap()
            .query_map(["/r", "/r/", "/r0"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            plan.iter().any(|line| line.contains("TEMP B-TREE")),
            temp_expected,
            "{plan:?}"
        );
        if !temp_expected {
            assert!(
                plan.iter()
                    .any(|line| line.contains("INDEX") && line.contains("path>?")),
                "{plan:?}"
            );
        }
    }
}

#[test]
#[ignore = "isolated release aggregation benchmark; run explicitly with --release --nocapture"]
fn compare_listing_aggregation_strategies() {
    use std::time::Instant;
    let mut wide = vec!["/r".to_owned()];
    wide.extend((0..4096).map(|i| format!("/r/c{i:05}")));
    let mut deep = vec!["/r".to_owned()];
    for child in 0..64 {
        let mut path = format!("/r/c{child:03}");
        deep.push(path.clone());
        for depth in 0..127 {
            path.push_str(&format!("/d{depth:03}"));
            deep.push(path.clone());
        }
    }
    let mut mixed = vec!["/r".to_owned()];
    for child in 0..128 {
        let path = format!(
            "/r/λ-{:03}{}%25",
            child / 2,
            if child % 2 == 0 { "" } else { "!" }
        );
        mixed.push(path.clone());
        mixed.extend((0..31).map(|branch| format!("{path}/z{branch:03}")));
    }
    for (label, paths, hardlinks) in [
        ("empty", vec!["/r".to_owned()], false),
        (
            "tiny",
            (0..8)
                .map(|i| format!("/r/c{i}"))
                .chain(["/r".to_owned()])
                .collect(),
            false,
        ),
        (
            "medium",
            (0..256)
                .map(|i| format!("/r/c{i}"))
                .chain(["/r".to_owned()])
                .collect(),
            false,
        ),
        ("wide", wide, false),
        ("deep", deep, false),
        ("mixed", mixed, false),
        (
            "hardlinks",
            (0..4096)
                .map(|i| format!("/r/c{i:05}"))
                .chain(["/r".to_owned()])
                .collect(),
            true,
        ),
    ] {
        let conn = synthetic(&paths, hardlinks);
        let expected = original(&conn, "/r").unwrap();
        let mut times: [Vec<u128>; 3] = Default::default();
        for iteration in 0..13 {
            for offset in 0..3 {
                let variant = (iteration + offset) % 3;
                let start = Instant::now();
                let mut batch = match variant {
                    0 => original(&conn, "/r").unwrap(),
                    1 => aggregate_with_strategy(
                        &conn,
                        "/r",
                        "/r/",
                        "/r0",
                        true,
                        hardlinks,
                        Strategy::Grouped,
                    )
                    .unwrap(),
                    _ => aggregate_with_strategy(
                        &conn,
                        "/r",
                        "/r/",
                        "/r0",
                        true,
                        hardlinks,
                        Strategy::Ordered,
                    )
                    .unwrap(),
                };
                assert_eq!(batch, expected);
                if hardlinks {
                    deduct_duplicate_hardlinks(&conn, "/r", "/r/", "/r0", &mut batch).unwrap();
                }
                std::hint::black_box(batch);
                if iteration >= 2 {
                    times[variant].push(start.elapsed().as_nanos());
                }
            }
        }
        for (variant, time) in times.iter_mut().enumerate() {
            time.sort_unstable();
            println!(
                "fixture={label} directory_rows={} variant={} median_us={:.3}",
                paths.len(),
                ["original-group", "checked-group", "ordered-borrowed"][variant],
                time[time.len() / 2] as f64 / 1000.0
            );
        }
    }
}

// Full listing fixture uses real inode allocation and an independent live
// visitor; there is no environment-variable redirection or daemon involved.
#[cfg(unix)]
fn live_fixture(db_path: Option<&Path>) -> (tempfile::TempDir, Connection) {
    use std::os::unix::fs::MetadataExt;
    let temp = tempfile::tempdir().unwrap();
    for relative in ["a/z", "a!/z", "ab", "empty"] {
        std::fs::create_dir_all(temp.path().join(relative)).unwrap();
    }
    std::fs::write(temp.path().join("a/file"), [42u8; 5000]).unwrap();
    std::fs::hard_link(temp.path().join("a/file"), temp.path().join("a/z/alias")).unwrap();
    std::fs::hard_link(temp.path().join("a/file"), temp.path().join("ab/alias")).unwrap();
    std::fs::write(temp.path().join("a!/file"), [0u8; 9000]).unwrap();
    let conn = if let Some(path) = db_path {
        Connection::open(path).unwrap()
    } else {
        Connection::open_in_memory().unwrap()
    };
    schema(&conn);
    let mut pending = vec![temp.path().to_path_buf()];
    while let Some(directory) = pending.pop() {
        conn.execute(
            "INSERT INTO dirs(path) VALUES(?1)",
            [encode_lossless_path(&directory)],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        let mut direct = [0u64; 3];
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
            let kind = i64::from(metadata.is_dir());
            let size = crate::metadata::allocated_size(&metadata);
            direct[0] += size;
            direct[if metadata.is_dir() { 2 } else { 1 }] += 1;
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
        if direct[1] + direct[2] > 0 {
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
            encode_lossless_path(temp.path()),
            pid,
            boot.trim(),
            super::super::process_starttime(pid).unwrap(),
            super::super::unix_now()
        ],
    )
    .unwrap();
    (temp, conn)
}

#[cfg(unix)]
fn live_totals(root: &Path, dedupe: bool) -> RecursiveStats {
    use std::os::unix::fs::MetadataExt;
    let mut result = RecursiveStats::default();
    let mut pending = vec![root.to_path_buf()];
    let mut identities = std::collections::HashSet::new();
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
            if !dedupe
                || metadata.nlink() <= 1
                || identities.insert((metadata.dev(), metadata.ino()))
            {
                result.allocated_size += crate::metadata::allocated_size(&metadata);
            }
        }
    }
    result
}

#[cfg(unix)]
#[test]
fn full_listing_matches_live_inode_sizes_and_keeps_immediate_metadata_once() {
    let (temp, mut conn) = live_fixture(None);
    for version in ["1", "2"] {
        conn.execute("UPDATE index_meta SET value=?1", [version])
            .unwrap();
        for dedupe in [false, true] {
            let mut entries = Vec::new();
            let metadata = std::fs::symlink_metadata(temp.path()).unwrap();
            let batch = super::super::query_recursive_stats_connection(
                &mut conn,
                temp.path(),
                &metadata,
                dedupe,
                true,
                Some(&mut entries),
            )
            .unwrap();
            assert_eq!(batch.root, live_totals(temp.path(), dedupe));
            for (name, facts) in batch.children {
                assert_eq!(facts, live_totals(&temp.path().join(name), dedupe));
            }
            assert_eq!(entries.len(), 4);
            assert!(entries.iter().all(|(_, metadata)| metadata.is_dir()));
        }
    }
}

#[cfg(unix)]
#[test]
fn stale_dirty_offline_and_changed_owner_listing_facts_fall_back() {
    for mutation in [
        "UPDATE watch_state SET dirty=1",
        "UPDATE watch_state SET online=0",
        "UPDATE watch_state SET status='stopped'",
        "UPDATE watch_state SET heartbeat=0",
        "UPDATE watch_state SET generation=-1",
        "UPDATE watch_state SET owner_starttime=0",
        "UPDATE watch_state SET owner_boot_id='wrong'",
        "UPDATE index_meta SET value='0'",
    ] {
        let (temp, mut conn) = live_fixture(None);
        conn.execute(mutation, []).unwrap();
        let metadata = std::fs::symlink_metadata(temp.path()).unwrap();
        assert!(
            super::super::query_recursive_stats_connection(
                &mut conn,
                temp.path(),
                &metadata,
                true,
                true,
                None
            )
            .is_none(),
            "{mutation}"
        );
    }
}

#[cfg(unix)]
#[test]
fn wal_reader_has_one_snapshot_and_rejects_a_concurrent_committed_generation() {
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("fixture.db");
    let (temp, mut reader) = live_fixture(Some(&db_path));
    reader.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    let writer = Connection::open(&db_path).unwrap();
    let key = encode_lossless_path(temp.path());
    let (prefix, end) = range(&key);
    let tx = reader.transaction().unwrap();
    let proof = requested::coverage_proof(&tx, &key).unwrap();
    let original = aggregate(&tx, &key, &prefix, &end, true, true).unwrap();
    writer
        .execute_batch(
            "BEGIN IMMEDIATE;UPDATE dir_stats SET allocated_size=allocated_size+4096;
        UPDATE watch_state SET generation=generation+1,last_event=123;COMMIT",
        )
        .unwrap();
    assert_eq!(
        aggregate(&tx, &key, &prefix, &end, true, true),
        Some(original)
    );
    assert!(requested::coverage_proof(&tx, &key).unwrap() == proof);
    tx.commit().unwrap();
    assert!(requested::coverage_proof(&reader, &key).unwrap() != proof);
}

#[cfg(unix)]
#[test]
fn full_listing_rechecks_commits_during_aggregation_but_accepts_heartbeat_renewal() {
    use std::ffi::{CStr, c_void};

    struct Commit<'a> {
        writer: &'a Connection,
        mutation: &'a str,
        attempted: bool,
        succeeded: bool,
    }

    // SQLite's test-only statement trace calls an independent WAL writer just
    // after the reader establishes its snapshot/proof and starts aggregation.
    // This exercises the actual listing helper, not a mock of its post-check.
    unsafe extern "C" fn commit_on_aggregation(
        _: u32,
        context: *mut c_void,
        _: *mut c_void,
        sql: *mut c_void,
    ) -> i32 {
        // SAFETY: Context and SQL are valid throughout sqlite3_trace_v2's call;
        // the trace is unregistered before the borrowed stack context is dropped.
        let context = unsafe { &mut *context.cast::<Commit<'_>>() };
        let sql = unsafe { CStr::from_ptr(sql.cast()) }.to_bytes();
        if !context.attempted
            && (sql.starts_with(b"WITH subtree") || sql.starts_with(b"SELECT d.path"))
        {
            context.attempted = true;
            context.succeeded = context.writer.execute_batch(context.mutation).is_ok();
        }
        0
    }

    for (mutation, valid) in [
        (
            "UPDATE watch_state SET generation=generation+1,last_event=123",
            false,
        ),
        ("UPDATE watch_state SET dirty=1", false),
        ("UPDATE watch_state SET online=0", false),
        ("UPDATE watch_state SET last_reconcile=123", false),
        ("UPDATE watch_state SET heartbeat=heartbeat+1", true),
    ] {
        let db_dir = tempfile::tempdir().unwrap();
        let path = db_dir.path().join("fixture.db");
        let (temp, mut reader) = live_fixture(Some(&path));
        reader.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        // A renewal must stay within the accepted past-heartbeat interval;
        // incrementing a freshly set timestamp would be a future timestamp.
        reader
            .execute("UPDATE watch_state SET heartbeat=heartbeat-5", [])
            .unwrap();
        let writer = Connection::open(&path).unwrap();
        let mut commit = Commit {
            writer: &writer,
            mutation,
            attempted: false,
            succeeded: false,
        };
        // SAFETY: reader lives longer than the synchronous query and context;
        // SQLite never uses this stack pointer after trace unregistration below.
        unsafe {
            assert_eq!(
                rusqlite::ffi::sqlite3_trace_v2(
                    reader.handle(),
                    rusqlite::ffi::SQLITE_TRACE_STMT as u32,
                    Some(commit_on_aggregation),
                    (&mut commit as *mut Commit<'_>).cast()
                ),
                rusqlite::ffi::SQLITE_OK
            );
        }
        let metadata = std::fs::symlink_metadata(temp.path()).unwrap();
        let result = super::super::query_recursive_stats_connection(
            &mut reader,
            temp.path(),
            &metadata,
            true,
            true,
            None,
        );
        unsafe {
            rusqlite::ffi::sqlite3_trace_v2(reader.handle(), 0, None, std::ptr::null_mut());
        }
        assert!(commit.attempted && commit.succeeded, "{mutation}");
        assert_eq!(result.is_some(), valid, "{mutation}");
        if valid {
            assert_eq!(result.unwrap().root, live_totals(temp.path(), true));
        }
    }
}
