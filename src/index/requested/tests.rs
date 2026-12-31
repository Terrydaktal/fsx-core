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
    )
    .unwrap();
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
            if !dedupe || metadata.nlink() <= 1 || seen.insert((metadata.dev(), metadata.ino())) {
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
fn prepared_queries_return_only_covered_roots() {
    let (temp, mut conn) = fixture();
    let other = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let paths = [
        root.clone(),
        other.path().into(),
        root.join("a"),
        root.clone(),
        root.join("missing"),
    ];
    let result = query_covered(&mut conn, &paths, true, true).unwrap();
    assert_eq!(result.len(), 2);
    for (path, stats) in result {
        assert_eq!(stats, live_totals(&path, true));
    }
    assert!(conn.is_autocommit());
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
    )
    .unwrap();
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
