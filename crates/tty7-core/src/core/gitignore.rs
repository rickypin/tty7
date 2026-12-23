use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::core::config::strip_bom;
use crate::core::regular_file;

/// The largest `.gitignore` that is read. One past it counts for nothing, as
/// one that cannot be read does.
const MAX_GITIGNORE_BYTES: u64 = 8 << 20;

#[derive(Default, Clone)]
pub struct GitignoreChain {
    matchers: HashMap<PathBuf, Option<Arc<Gitignore>>>,
}

impl GitignoreChain {
    pub fn is_ignored(&mut self, path: &Path, is_dir: bool, root: &Path) -> bool {
        self.verdict(path, is_dir, root) == Some(true)
    }

    /// Whether the rules between `root` and `path` ignore it, or `None` when
    /// none of them is about it: `Some(false)` is a path a rule took back in.
    pub fn verdict(&mut self, path: &Path, is_dir: bool, root: &Path) -> Option<bool> {
        let parent = path.parent()?;
        let mut state = None;
        let mut chain: Vec<&Path> = parent
            .ancestors()
            .take_while(|a| a.starts_with(root))
            .collect();
        chain.reverse();
        for dir in chain {
            if !self.matchers.contains_key(dir) {
                let gi = load(dir).map(Arc::new);
                self.matchers.insert(dir.to_path_buf(), gi);
            }
            let Some(Some(gi)) = self.matchers.get(dir) else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(dir) else {
                continue;
            };
            match gi.matched(rel, is_dir) {
                ignore::Match::Ignore(_) => state = Some(true),
                ignore::Match::Whitelist(_) => state = Some(false),
                ignore::Match::None => {}
            }
        }
        state
    }

    pub fn absorb(&mut self, other: Self) {
        self.matchers.extend(other.matchers);
    }

    pub fn clear(&mut self) {
        self.matchers.clear();
    }

    pub fn len(&self) -> usize {
        self.matchers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }
}

/// The rules in `dir`'s own `.gitignore`. The file is read here rather than by
/// the `ignore` crate, which opens whatever has the name and reads it to its
/// end.
fn load(dir: &Path) -> Option<Gitignore> {
    let bytes = regular_file::read(&dir.join(".gitignore"), MAX_GITIGNORE_BYTES).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut builder = GitignoreBuilder::new(dir);
    for line in strip_bom(&text).lines() {
        // A pattern that does not parse is left out, and the rest still count.
        let _ = builder.add_line(None, line);
    }
    builder.build().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_ignore(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(".gitignore"), body).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tty7-gitignore-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_deepest_match_wins() {
        let root = scratch("deepest");
        write_ignore(&root, "*.log\n");
        write_ignore(&root.join("keep"), "!important.log\n");

        let mut chain = GitignoreChain::default();
        assert!(chain.is_ignored(&root.join("a.log"), false, &root));
        assert!(chain.is_ignored(&root.join("keep/other.log"), false, &root));
        assert!(!chain.is_ignored(&root.join("keep/important.log"), false, &root));
        assert!(!chain.is_ignored(&root.join("a.txt"), false, &root));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// As in git, for which a pattern is bytes.
    #[test]
    fn a_line_that_is_not_utf8_does_not_end_the_rules() {
        let root = scratch("bytes");
        std::fs::write(root.join(".gitignore"), b"caf\xe9\n*.log\n").unwrap();

        let mut chain = GitignoreChain::default();
        assert!(chain.is_ignored(&root.join("a.log"), false, &root));
        assert!(!chain.is_ignored(&root.join("cafe"), false, &root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_only_patterns_need_is_dir() {
        let root = scratch("dironly");
        write_ignore(&root, "build/\n");

        let mut chain = GitignoreChain::default();
        assert!(chain.is_ignored(&root.join("build"), true, &root));
        assert!(!chain.is_ignored(&root.join("build"), false, &root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_lets_an_edited_gitignore_take_effect() {
        let root = scratch("clear");
        write_ignore(&root, "*.log\n");

        let mut chain = GitignoreChain::default();
        assert!(chain.is_ignored(&root.join("a.log"), false, &root));

        write_ignore(&root, "*.tmp\n");
        assert!(
            chain.is_ignored(&root.join("a.log"), false, &root),
            "cached"
        );
        chain.clear();
        assert!(!chain.is_ignored(&root.join("a.log"), false, &root));
        assert!(chain.is_ignored(&root.join("a.tmp"), false, &root));

        let _ = std::fs::remove_dir_all(&root);
    }
}
