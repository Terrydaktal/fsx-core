use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

// Ignore-aware tools need nested per-directory rules, parent and global
// excludes, and visitor cancellation. Keep the underlying ignore iterator
// for those searches so callers can stream results without collecting paths.
pub use ignore::{DirEntry, Error, ParallelVisitor, ParallelVisitorBuilder, WalkState};

pub fn parallel_search(
    first: impl AsRef<Path>,
    additional: impl IntoIterator<Item = impl AsRef<Path>>,
    threads: usize,
    show_hidden: bool,
    respect_ignores: bool,
) -> ignore::WalkParallel {
    let mut builder = ignore::WalkBuilder::new(first);
    for root in additional {
        builder.add(root);
    }
    builder
        .threads(threads)
        .hidden(!show_hidden)
        .ignore(respect_ignores)
        .git_ignore(respect_ignores)
        .git_global(respect_ignores)
        .git_exclude(respect_ignores)
        .parents(respect_ignores)
        .build_parallel()
}

struct MatcherChain {
    directory: PathBuf,
    matcher: Gitignore,
    parent: Option<Arc<MatcherChain>>,
}

type ChainCell = Arc<OnceLock<Option<Arc<MatcherChain>>>>;

/// Gitignore matcher that loads rules as directories are encountered.
///
/// The previous implementation recursively discovered every `.gitignore` before
/// scanning began. This keeps matching lazy and avoids a second full traversal.
#[derive(Clone)]
pub struct IgnoreMatcher {
    root: PathBuf,
    cache: Arc<RwLock<HashMap<PathBuf, ChainCell>>>,
}

impl IgnoreMatcher {
    pub fn from_root(root: &Path) -> Option<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Some(Self {
            root,
            cache: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Construct a matcher rooted at the repository when a search starts in a
    /// subdirectory. This keeps parent `.gitignore` rules visible to every
    /// consumer without requiring each CLI to rediscover repository roots.
    pub fn from_search_root(root: &Path) -> Option<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let matcher_root = root
            .ancestors()
            .find(|ancestor| ancestor.join(".git").exists())
            .map(Path::to_path_buf)
            .unwrap_or(root);
        Self::from_root(&matcher_root)
    }

    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let path = if path.is_absolute() {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(self.root.join(path))
        };
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        let directory = path
            .parent()
            .filter(|directory| directory.starts_with(&self.root))
            .unwrap_or(&self.root);
        let chain = self.chain_for(directory);
        let mut current = chain.as_deref();
        while let Some(rules) = current {
            let relative_to_rules = path.strip_prefix(&rules.directory).unwrap_or(relative);
            // The deepest matching rule wins, exactly as when the former
            // root-to-child loop repeatedly overwrote its accumulated result.
            match rules
                .matcher
                .matched_path_or_any_parents(relative_to_rules, is_dir)
            {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
            current = rules.parent.as_deref();
        }
        false
    }

    fn chain_for(&self, directory: &Path) -> Option<Arc<MatcherChain>> {
        let existing = {
            let cache = self.cache.read().unwrap_or_else(|error| error.into_inner());
            cache.get(directory).cloned()
        };
        let cell = existing.unwrap_or_else(|| {
            self.cache
                .write()
                .unwrap_or_else(|error| error.into_inner())
                .entry(directory.to_path_buf())
                .or_insert_with(|| Arc::new(OnceLock::new()))
                .clone()
        });
        cell.get_or_init(|| self.build_chain(directory)).clone()
    }

    fn build_chain(&self, directory: &Path) -> Option<Arc<MatcherChain>> {
        let parent = if directory == self.root {
            None
        } else {
            directory
                .parent()
                .filter(|parent| parent.starts_with(&self.root))
                .and_then(|parent| self.chain_for(parent))
        };

        let mut builder = GitignoreBuilder::new(directory);
        for name in [".gitignore", ".ignore", ".fdignore"] {
            let ignore_file = directory.join(name);
            if ignore_file.is_file() {
                let _ = builder.add(ignore_file);
            }
        }
        if directory == self.root {
            let exclude_file = directory.join(".git").join("info").join("exclude");
            if exclude_file.is_file() {
                let _ = builder.add(exclude_file);
            }
            for global in global_ignore_files() {
                if global.is_file() {
                    let _ = builder.add(global);
                }
            }
        }
        let matcher = builder.build().unwrap_or_else(|_| Gitignore::empty());
        if matcher.is_empty() {
            return parent;
        }
        Some(Arc::new(MatcherChain {
            directory: directory.to_path_buf(),
            matcher,
            parent,
        }))
    }
}

fn global_ignore_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        files.push(PathBuf::from(path).join("git/ignore"));
    } else if let Some(home) = std::env::var_os("HOME") {
        files.push(PathBuf::from(home).join(".config/git/ignore"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        files.push(PathBuf::from(home).join(".gitignore_global"));
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn inherited_whitelists_and_deeper_ignore_rules_keep_their_precedence() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(fixture.path()).unwrap();
        fs::create_dir_all(root.join("nested/deep/empty/child")).unwrap();
        fs::create_dir_all(root.join("sibling")).unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\nsecret/\n").unwrap();
        fs::write(root.join("nested/.ignore"), "!keep.tmp\n").unwrap();
        fs::write(
            root.join("nested/deep/.fdignore"),
            "keep.tmp\n!special.tmp\n",
        )
        .unwrap();
        let matcher = IgnoreMatcher::from_root(&root).unwrap();

        for (path, expected) in [
            ("plain.tmp", true),
            ("plain.txt", false),
            ("sibling/keep.tmp", true),
            ("nested/keep.tmp", false),
            ("nested/other.tmp", true),
            ("nested/deep/keep.tmp", true),
            ("nested/deep/special.tmp", false),
            ("nested/deep/empty/child/keep.tmp", true),
            ("nested/deep/empty/child/special.tmp", false),
            ("secret/file.txt", true),
        ] {
            assert_eq!(
                matcher.is_ignored(&root.join(path), false),
                expected,
                "{path}"
            );
            assert_eq!(
                matcher.is_ignored(Path::new(path), false),
                expected,
                "relative {path}"
            );
        }
        assert!(matcher.is_ignored(&root.join("secret"), true));
        assert!(!matcher.is_ignored(&root.parent().unwrap().join("outside/file.tmp"), false));

        let parent = matcher.chain_for(&root.join("nested/deep")).unwrap();
        let inherited = matcher
            .chain_for(&root.join("nested/deep/empty/child"))
            .unwrap();
        assert!(
            Arc::ptr_eq(&parent, &inherited),
            "empty directories reuse the same inherited chain"
        );
    }

    #[test]
    fn simultaneous_first_use_shares_one_completed_chain() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(fixture.path()).unwrap();
        fs::create_dir_all(root.join("nested/deep")).unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        fs::write(root.join("nested/.gitignore"), "!keep.tmp\n").unwrap();
        let matcher = IgnoreMatcher::from_root(&root).unwrap();
        let barrier = std::sync::Barrier::new(16);
        let chains = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        for _ in 0..64 {
                            assert!(!matcher.is_ignored(&root.join("nested/deep/keep.tmp"), false));
                            assert!(matcher.is_ignored(&root.join("nested/deep/other.tmp"), false));
                        }
                        matcher.chain_for(&root.join("nested/deep")).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(chains.iter().all(|chain| Arc::ptr_eq(&chains[0], chain)));
        let cache = matcher.cache.read().unwrap();
        assert_eq!(cache.len(), 3);
        assert!(cache.values().all(|cell| cell.get().is_some()));
    }

    #[test]
    fn rule_loading_remains_lazy_and_fresh_for_a_new_invocation() {
        let fixture = tempfile::tempdir().unwrap();
        fs::create_dir_all(fixture.path().join("nested")).unwrap();
        let first = IgnoreMatcher::from_root(fixture.path()).unwrap();
        fs::write(fixture.path().join("nested/.gitignore"), "*.tmp\n").unwrap();
        assert!(first.is_ignored(&fixture.path().join("nested/file.tmp"), false));
        fs::write(fixture.path().join("nested/.gitignore"), "!*.tmp\n").unwrap();
        let next = IgnoreMatcher::from_root(fixture.path()).unwrap();
        assert!(!next.is_ignored(&fixture.path().join("nested/file.tmp"), false));
    }
}
