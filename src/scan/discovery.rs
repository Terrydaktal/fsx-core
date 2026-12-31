//! Directory scheduling and name matching. Keep scan policy in the caller.
use std::path::{Path, PathBuf};

/// Byte comparisons for literal portions of qualified name patterns.
/// The caller must handle any required Unicode folding separately.
#[derive(Debug, Clone, Copy)]
pub enum Literal<'a> {
    Exact(&'a [u8]),
    Prefix(&'a [u8]),
    Suffix(&'a [u8]),
    Contains(&'a [u8]),
}

impl Literal<'_> {
    pub fn matches(self, name: &[u8], fold_ascii: bool) -> bool {
        let equal = |a: &[u8], b: &[u8]| {
            if fold_ascii {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        match self {
            Self::Exact(s) => equal(name, s),
            Self::Prefix(s) => name.get(..s.len()).is_some_and(|n| equal(n, s)),
            Self::Suffix(s) => equal(&name[name.len().saturating_sub(s.len())..], s),
            Self::Contains(s) => s.is_empty() || name.windows(s.len()).any(|n| equal(n, s)),
        }
    }
}

/// Visit each directory once. The visitor appends children to the pending stack.
/// A chain or flat directory never starts a pool. After branching, each
/// worker keeps its own stack and shares wide frontiers with idle workers.
pub fn adaptive(
    root: PathBuf,
    threads: usize,
    serial: impl Fn(&Path) -> bool + Sync,
    visit: impl Fn(&Path, &mut Vec<PathBuf>) + Sync,
) -> Option<rayon::ThreadPool> {
    adaptive_tasks(
        root,
        threads,
        |dir| serial(dir),
        |dir, stack| visit(dir, stack),
    )
}

/// As in `adaptive`, but a queued directory can carry a parent handle alongside its path.
pub fn adaptive_tasks<T: Send>(
    root: T,
    threads: usize,
    serial: impl Fn(&T) -> bool + Sync,
    visit: impl Fn(&T, &mut Vec<T>) + Sync,
) -> Option<rayon::ThreadPool> {
    adaptive_batches(root, threads, serial, || &visit)
}

/// Create a local visitor for each independently scheduled stack. A visitor
/// may retain scratch space across siblings and flush pending work on drop.
pub fn adaptive_batches<T: Send, V: FnMut(&T, &mut Vec<T>)>(
    root: T,
    threads: usize,
    serial: impl Fn(&T) -> bool + Sync,
    make_visit: impl Fn() -> V + Sync,
) -> Option<rayon::ThreadPool> {
    scan_pending(vec![root], threads, 16, serial, make_visit)
}

pub(super) fn scan_pending<T: Send, V: FnMut(&T, &mut Vec<T>)>(
    pending: Vec<T>,
    threads: usize,
    grain: usize,
    serial: impl Fn(&T) -> bool + Sync,
    make_visit: impl Fn() -> V + Sync,
) -> Option<rayon::ThreadPool> {
    scan_with_pool(pending, threads, grain, serial, make_visit, || {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .ok()
    })
}

/// Visit directory batches using a caller-owned pool. A nested request on
/// that same pool stays serial, so it cannot starve its own workers.
pub fn with_pool<T: Send>(
    root: T,
    pool: Option<&rayon::ThreadPool>,
    visit: impl Fn(&T, &mut Vec<T>) + Sync,
) {
    let threads = pool
        .filter(|p| p.current_thread_index().is_none())
        .map_or(1, |p| p.current_num_threads());
    scan_with_pool(vec![root], threads, 16, |_| false, || &visit, || pool);
}

/// Defer pool acquisition until the frontier is wide enough to split.
/// Scans own their pool; repeated cleanup batches can borrow one instead.
pub(super) fn scan_with_pool<
    T: Send,
    V: FnMut(&T, &mut Vec<T>),
    P: std::borrow::Borrow<rayon::ThreadPool>,
>(
    mut pending: Vec<T>,
    threads: usize,
    grain: usize,
    serial: impl Fn(&T) -> bool + Sync,
    make_visit: impl Fn() -> V + Sync,
    create: impl FnOnce() -> Option<P>,
) -> Option<P> {
    let mut visit = make_visit();
    // A listing can arrive with an entire root's children already queued.
    // Check before popping: even the first directory may be very large.
    while threads <= 1 || pending.len() < threads.clamp(2, 8) {
        let dir = pending.pop()?;
        visit_subtree(&dir, &mut pending, &serial, &mut visit);
    }
    let Some(pool) = create() else {
        while let Some(dir) = pending.pop() {
            visit(&dir, &mut pending);
        }
        return None;
    };
    drop(visit);
    let workers = pool.borrow();
    workers.scope(|scope| {
        let serial = &serial;
        let make_visit = &make_visit;
        let batch_size = pending.len().div_ceil(threads * 4);
        while !pending.is_empty() {
            let batch = pending.split_off(pending.len().saturating_sub(batch_size));
            scope.spawn(move |s| descend(s, Some(workers), batch, grain, serial, make_visit));
        }
    });
    Some(pool)
}

/// For streaming producers already running inside a caller-selected Rayon pool.
/// Use explicit stacks even on a single worker: deep trees must not consume
/// one Rust call frame per directory. Subtrees can opt out of splitting.
pub fn current_tasks<T: Send>(
    root: T,
    serial: impl Fn(&T) -> bool + Sync,
    visit: impl Fn(&T, &mut Vec<T>) + Sync,
) {
    let make_visit = || &visit;
    if serial(&root) || rayon::current_num_threads() == 1 {
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            visit(&dir, &mut stack);
        }
        return;
    }
    rayon::scope(|scope| descend(scope, None, vec![root], 1, &serial, &make_visit));
}

fn visit_subtree<T>(
    dir: &T,
    stack: &mut Vec<T>,
    serial: &impl Fn(&T) -> bool,
    visit: &mut impl FnMut(&T, &mut Vec<T>),
) {
    let base = stack.len();
    visit(dir, stack);
    if stack.len() > base && serial(dir) {
        while stack.len() > base {
            let child = stack.pop().unwrap();
            visit(&child, stack);
        }
    }
}

fn descend<'scope, T: Send + 'scope, V: FnMut(&T, &mut Vec<T>)>(
    scope: &rayon::Scope<'scope>,
    pool: Option<&'scope rayon::ThreadPool>,
    mut stack: Vec<T>,
    grain: usize,
    serial: &'scope (impl Fn(&T) -> bool + Sync),
    make_visit: &'scope (impl Fn() -> V + Sync),
) {
    let mut visit = make_visit();
    while !stack.is_empty() {
        // Keep siblings sharing a descriptor on one worker while other work
        // is available. Split broad subtrees when the local queue runs dry.
        if stack.len() > grain
            && pool.is_none_or(|pool| pool.current_thread_has_pending_tasks() == Some(false))
        {
            let batch = stack.split_off(stack.len() / 2);
            scope.spawn(move |s| descend(s, pool, batch, grain, serial, make_visit));
        }
        let dir = stack.pop().unwrap();
        visit_subtree(&dir, &mut stack, serial, &mut visit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn literal_boundaries() {
        assert!(Literal::Exact(b"Foo").matches(b"foo", true));
        assert!(!Literal::Prefix(b"Foo").matches(b"foo", false));
        assert!(!Literal::Suffix(b"long").matches(b"lo", false));
        assert!(Literal::Contains(b"").matches(b"", true));
    }

    #[test]
    fn ready_frontier_starts_in_pool_before_first_visit() {
        let visited = Mutex::new(Vec::new());
        let pool = scan_pending(
            (0..8).collect(),
            4,
            2,
            |_| false,
            || {
                |dir: &usize, _: &mut Vec<usize>| {
                    assert_eq!(rayon::current_num_threads(), 4);
                    assert!(rayon::current_thread_index().is_some());
                    visited.lock().unwrap().push(*dir);
                }
            },
        );
        assert!(pool.is_some());
        let mut visited = visited.into_inner().unwrap();
        visited.sort_unstable();
        assert_eq!(visited, (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn serial_subtree_does_not_start_workers() {
        let pool = adaptive(
            "root".into(),
            4,
            |dir| dir == Path::new("root/media"),
            |path, pending| match path.to_str().unwrap() {
                "root" => pending.push(path.join("media")),
                "root/media" => pending.extend((0..16).map(|i| path.join(i.to_string()))),
                _ => {}
            },
        );
        assert!(pool.is_none());
    }

    #[test]
    fn adaptive_visits_each_directory_once() {
        for threads in [1, 4] {
            let seen = Mutex::new(Vec::new());
            let _ = adaptive(
                "root".into(),
                threads,
                |_| false,
                |path, children| {
                    seen.lock().unwrap().push(path.to_owned());
                    if path.components().count() < 3 {
                        children.extend((0..9).map(|i| path.join(i.to_string())));
                    }
                },
            );
            let mut paths = seen.into_inner().unwrap();
            assert_eq!(paths.len(), 91);
            paths.sort();
            paths.dedup();
            assert_eq!(paths.len(), 91);
        }
    }
}
