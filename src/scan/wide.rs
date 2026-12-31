//! Small directories stay synchronous. Large single directories can use
//! available workers even when there are no subdirectories to fan out over.
use super::{ScanRequest, TopLevelMetadata, record_scan_error, walk};
use rayon::prelude::*;
use std::{
    path::Path,
    sync::{OnceLock, atomic::AtomicU64},
};

// Keep small directories allocation-free. For wide ones, reuse a packed
// buffer of NUL-terminated names while the directory descriptor stays open.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn read_directory<A: Default + Send, D: Send>(
    dir: &Path,
    pool: &WidePool,
    pending: &mut Vec<D>,
    delta: &mut A,
    account: impl Fn(&walk::Entry<'_>, &mut A, &mut Vec<D>) + Sync,
    publish: impl Fn(A) + Sync,
) -> std::io::Result<()> {
    use std::ffi::CStr;
    use std::os::fd::AsFd;
    const BATCH: usize = 8192;
    const CHUNK: usize = 256;
    let fd = walk::open_directory(dir)?;
    let mut buffer = [std::mem::MaybeUninit::uninit(); 16384];
    let mut reader = rustix::fs::RawDir::new(&fd, &mut buffer);
    let mut names = Vec::new();
    let mut offsets = Vec::new();
    let mut count = 0;
    let mut result = Ok(());
    loop {
        let mut done = true;
        while let Some(record) = reader.next() {
            let record = match record {
                Ok(record) => record,
                Err(err) => {
                    result = Err(err.into());
                    break;
                }
            };
            let name = record.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            if !pool.parallel() || count < INLINE {
                count += 1;
                account(
                    &walk::Entry::for_metadata(dir, fd.as_fd(), name),
                    delta,
                    pending,
                );
                continue;
            }
            let start = names.len();
            names.extend_from_slice(name.to_bytes_with_nul());
            offsets.push(start..names.len());
            if offsets.len() == BATCH {
                done = false;
                break;
            }
        }
        if !offsets.is_empty() && offsets.len() < MIN_BATCH {
            for range in offsets.drain(..) {
                let name = CStr::from_bytes_with_nul(&names[range]).unwrap();
                account(
                    &walk::Entry::for_metadata(dir, fd.as_fd(), name),
                    delta,
                    pending,
                );
            }
            names.clear();
        }
        if !offsets.is_empty() {
            let groups: Vec<_> = pool.run(|parallel| {
                if !parallel {
                    for range in &offsets {
                        let name = CStr::from_bytes_with_nul(&names[range.clone()]).unwrap();
                        account(
                            &walk::Entry::for_metadata(dir, fd.as_fd(), name),
                            delta,
                            pending,
                        );
                    }
                    return Vec::new();
                }
                offsets
                    .par_chunks(CHUNK)
                    .map(|chunk| {
                        let mut children = Vec::new();
                        let mut partial = A::default();
                        for range in chunk {
                            let name = CStr::from_bytes_with_nul(&names[range.clone()]).unwrap();
                            account(
                                &walk::Entry::for_metadata(dir, fd.as_fd(), name),
                                &mut partial,
                                &mut children,
                            );
                        }
                        publish(partial);
                        children
                    })
                    .collect()
            });
            pending.extend(groups.into_iter().flatten());
            offsets.clear();
            names.clear();
        }
        if done {
            break;
        }
    }
    result
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn read_directory<A: Default + Send, D: Send>(
    dir: &Path,
    _pool: &WidePool,
    pending: &mut Vec<D>,
    delta: &mut A,
    account: impl Fn(&walk::Entry<'_>, &mut A, &mut Vec<D>) + Sync,
    _publish: impl Fn(A) + Sync,
) -> std::io::Result<()> {
    walk::read_for_metadata(dir, |entry| {
        account(entry, delta, pending);
        Ok(walk::Action::Visit)
    })?;
    Ok(())
}

const BATCH: usize = 4096;
pub(super) const INLINE: usize = 4096;
pub(super) const MIN_BATCH: usize = 1024;

pub(super) struct WidePool {
    threads: usize,
    pool: OnceLock<Option<rayon::ThreadPool>>,
}

impl WidePool {
    pub(super) fn new(threads: usize) -> Self {
        Self {
            threads: threads.clamp(1, 8),
            pool: OnceLock::new(),
        }
    }

    pub(super) fn parallel(&self) -> bool {
        self.threads > 1
    }

    pub(super) fn run<R: Send>(&self, work: impl FnOnce(bool) -> R + Send) -> R {
        if !self.parallel() {
            return work(false);
        }
        if rayon::current_thread_index().is_some() {
            return work(true);
        }
        match self.pool.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.threads)
                .build()
                .ok()
        }) {
            Some(pool) => pool.install(|| work(true)),
            None => work(false),
        }
    }

    pub(super) fn visible(
        &self,
        dir: &Path,
        request: &ScanRequest,
        errors: &AtomicU64,
    ) -> TopLevelMetadata {
        let mut result = Vec::new();
        let mut pending = Vec::new();
        let resolve = |name: std::ffi::OsString| match dir.join(&name).symlink_metadata() {
            Ok(meta) => Some((name, meta)),
            Err(_) => {
                record_scan_error(errors);
                None
            }
        };
        let flush = |pending: &mut Vec<_>, result: &mut TopLevelMetadata| {
            if pending.len() < MIN_BATCH {
                result.extend(pending.drain(..).filter_map(resolve));
                return;
            }
            self.run(|parallel| {
                if parallel {
                    result.extend(
                        pending
                            .par_drain(..)
                            .with_min_len(64)
                            .filter_map(resolve)
                            .collect::<Vec<_>>(),
                    );
                } else {
                    result.extend(pending.drain(..).filter_map(resolve));
                }
            });
        };
        let read = walk::read_for_metadata(dir, |entry| {
            if request.show_hidden || !entry.name.as_encoded_bytes().starts_with(b".") {
                if !self.parallel() || result.len() < INLINE {
                    if let Some(pair) = resolve(entry.name.to_owned()) {
                        result.push(pair);
                    }
                } else {
                    pending.push(entry.name.to_owned());
                    if pending.len() == BATCH {
                        flush(&mut pending, &mut result);
                    }
                }
            }
            Ok(walk::Action::Visit)
        });
        if !matches!(read, Ok(true)) {
            record_scan_error(errors);
        }
        flush(&mut pending, &mut result);
        result
    }
}
