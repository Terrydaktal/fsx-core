//! Allocated listing aggregation; no recursive rollups or writer-side state.

use super::{RecursiveStats, RecursiveStatsBatch};
use rusqlite::{Connection, Row, params};
use std::collections::HashMap;

// Keep the original GROUP BY query as an independent compatibility oracle in
// index.rs. Production additionally rejects malformed direct facts instead of
// letting SQLite's SUM silently discard NULLs or coerce non-integer values.
#[cfg(test)]
const GROUPED: &str = "WITH subtree AS (
 SELECT CASE WHEN d.path=?1 THEN '' ELSE substr(d.path,length(?2)+1) END AS relative,
 s.allocated_size,s.files,s.dirs,s.missing_sizes,s.missing_hardlink_metadata,
 CASE WHEN s.dir_id IS NULL THEN EXISTS(SELECT 1 FROM entries WHERE dir_id=d.id LIMIT 1)
 ELSE typeof(s.allocated_size)<>'integer' OR typeof(s.files)<>'integer'
 OR typeof(s.dirs)<>'integer' OR typeof(s.missing_sizes)<>'integer'
 OR typeof(s.missing_hardlink_metadata)<>'integer' OR s.allocated_size<0
 OR s.files<0 OR s.dirs<0 OR s.missing_sizes<0 OR s.missing_hardlink_metadata<0 END AS invalid
 FROM dirs d LEFT JOIN dir_stats s ON s.dir_id=d.id
 WHERE d.path=?1 OR (d.path>=?2 AND d.path<?3))
 SELECT CASE WHEN instr(relative,'/')=0 THEN relative ELSE substr(relative,1,instr(relative,'/')-1) END,
 COALESCE(SUM(allocated_size),0),COALESCE(SUM(files),0),COALESCE(SUM(dirs),0),
 COALESCE(SUM(missing_sizes),0),COALESCE(SUM(missing_hardlink_metadata),0),COUNT(*),SUM(invalid)
 FROM subtree GROUP BY 1";

const ROOT_ROW: &str = "SELECT d.path,COALESCE(s.allocated_size,0),COALESCE(s.files,0),
 COALESCE(s.dirs,0),COALESCE(s.missing_sizes,0),COALESCE(s.missing_hardlink_metadata,0),
 1,CASE WHEN s.dir_id IS NULL THEN EXISTS(SELECT 1 FROM entries WHERE dir_id=d.id LIMIT 1)
 ELSE typeof(s.allocated_size)<>'integer' OR typeof(s.files)<>'integer'
 OR typeof(s.dirs)<>'integer' OR typeof(s.missing_sizes)<>'integer'
 OR typeof(s.missing_hardlink_metadata)<>'integer' OR s.allocated_size<0
 OR s.files<0 OR s.dirs<0 OR s.missing_sizes<0 OR s.missing_hardlink_metadata<0 END
 FROM dirs d LEFT JOIN dir_stats s ON s.dir_id=d.id WHERE d.path=?1";

const ORDERED_ROWS: &str = "SELECT d.path,COALESCE(s.allocated_size,0),COALESCE(s.files,0),
 COALESCE(s.dirs,0),COALESCE(s.missing_sizes,0),COALESCE(s.missing_hardlink_metadata,0),
 1,CASE WHEN s.dir_id IS NULL THEN EXISTS(SELECT 1 FROM entries WHERE dir_id=d.id LIMIT 1)
 ELSE typeof(s.allocated_size)<>'integer' OR typeof(s.files)<>'integer'
 OR typeof(s.dirs)<>'integer' OR typeof(s.missing_sizes)<>'integer'
 OR typeof(s.missing_hardlink_metadata)<>'integer' OR s.allocated_size<0
 OR s.files<0 OR s.dirs<0 OR s.missing_sizes<0 OR s.missing_hardlink_metadata<0 END
 FROM dirs d LEFT JOIN dir_stats s ON s.dir_id=d.id
 WHERE d.path>=?2 AND d.path<?3 AND d.path<>?1 ORDER BY d.path";

#[derive(Clone, Copy, Debug)]
enum Strategy {
    #[cfg(test)]
    Grouped,
    Ordered,
}

#[derive(Default)]
struct Bucket {
    values: [i64; 5],
    directory_rows: u64,
}

impl Bucket {
    fn add(&mut self, row: &Row<'_>) -> Option<()> {
        if row.get::<_, bool>(7).ok()? {
            return None;
        }
        for (index, total) in self.values.iter_mut().enumerate() {
            let value = row.get::<_, i64>(index + 1).ok()?;
            if value < 0 {
                return None;
            }
            *total = total.checked_add(value)?;
        }
        self.directory_rows = self
            .directory_rows
            .checked_add(row.get::<_, u64>(6).ok()?)?;
        Some(())
    }

    fn stats(&self) -> RecursiveStats {
        RecursiveStats {
            allocated_size: self.values[0] as u64,
            files: self.values[1] as u64,
            dirs: self.values[2] as u64,
        }
    }
}

pub(super) fn aggregate(
    conn: &Connection,
    root: &str,
    prefix: &str,
    end: &str,
    require_sizes: bool,
    dedupe: bool,
) -> Option<RecursiveStatsBatch> {
    // Release comparisons on tiny, wide, deep and hardlink-heavy fixtures found
    // this faster than GROUP BY, without its temporary grouping B-tree. Retain
    // both grouped queries in tests as correctness/performance oracles.
    aggregate_with_strategy(
        conn,
        root,
        prefix,
        end,
        require_sizes,
        dedupe,
        Strategy::Ordered,
    )
}

fn aggregate_with_strategy(
    conn: &Connection,
    root: &str,
    prefix: &str,
    end: &str,
    require_sizes: bool,
    dedupe: bool,
    strategy: Strategy,
) -> Option<RecursiveStatsBatch> {
    let mut buckets: HashMap<String, Bucket> = HashMap::new();
    match strategy {
        #[cfg(test)]
        Strategy::Grouped => {
            let mut stmt = conn.prepare(GROUPED).ok()?;
            let mut rows = stmt.query(params![root, prefix, end]).ok()?;
            while let Some(row) = rows.next().ok()? {
                let name = row.get_ref(0).ok()?.as_str().ok()?;
                buckets.entry(name.to_owned()).or_default().add(row)?;
            }
        }
        Strategy::Ordered => {
            let mut stmt = conn.prepare(ROOT_ROW).ok()?;
            let mut rows = stmt.query([root]).ok()?;
            let row = rows.next().ok()??;
            buckets.entry(String::new()).or_default().add(row)?;
            drop(rows);
            let mut stmt = conn.prepare(ORDERED_ROWS).ok()?;
            let mut rows = stmt.query(params![root, prefix, end]).ok()?;
            while let Some(row) = rows.next().ok()? {
                let path = row.get_ref(0).ok()?.as_str().ok()?;
                let name = path.strip_prefix(prefix)?.split('/').next()?;
                if name.is_empty() {
                    return None;
                }
                // A child's own row and descendants can be separated by a
                // sibling such as a!, so transition-only reduction is invalid.
                if let Some(bucket) = buckets.get_mut(name) {
                    bucket.add(row)?;
                } else {
                    let mut bucket = Bucket::default();
                    bucket.add(row)?;
                    buckets.insert(name.to_owned(), bucket);
                }
            }
        }
    }
    if !buckets.contains_key("") {
        return None;
    }
    let mut batch = RecursiveStatsBatch::default();
    let mut directory_rows = 0u64;
    for (name, bucket) in buckets {
        if require_sizes && bucket.values[3] != 0
            || require_sizes && dedupe && bucket.values[4] != 0
        {
            return None;
        }
        let stats = bucket.stats();
        batch.root.allocated_size = batch
            .root
            .allocated_size
            .checked_add(stats.allocated_size)?;
        batch.root.files = batch.root.files.checked_add(stats.files)?;
        batch.root.dirs = batch.root.dirs.checked_add(stats.dirs)?;
        directory_rows = directory_rows.checked_add(bucket.directory_rows)?;
        if !name.is_empty() {
            batch.children.insert(
                crate::path::decode_lossless_path(&name).into_os_string(),
                stats,
            );
        }
    }
    // Missing directory facts must not look like a complete empty subtree.
    if batch.root.dirs.checked_add(1)? != directory_rows {
        return None;
    }
    Some(batch)
}

#[cfg(test)]
mod tests;
