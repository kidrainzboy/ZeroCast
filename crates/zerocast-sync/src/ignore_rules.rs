use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// Filters `.zerocastignore` patterns and internal temporary/database files.
pub struct FolderIgnoreMatcher {
    gitignore: Gitignore,
}

impl FolderIgnoreMatcher {
    pub fn load(root_dir: &Path) -> Self {
        let mut builder = GitignoreBuilder::new(root_dir);
        let ignore_file = root_dir.join(".zerocastignore");
        if ignore_file.exists() {
            let _ = builder.add(&ignore_file);
        }
        for builtin in [
            "*.zerocast.tmp",
            "*.zerocast.part",
            "*.zerocast.state.json",
            ".zerocast-index.db*",
            ".zerocastignore",
        ] {
            let _ = builder.add_line(None, builtin);
        }
        let gitignore = builder.build().unwrap_or_else(|_| Gitignore::empty());
        Self { gitignore }
    }

    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && (name.ends_with(".zerocast.tmp")
                || name.ends_with(".zerocast.part")
                || name.ends_with(".zerocast.state.json")
                || name.starts_with(".zerocast-index.db")
                || name.contains(".sync-conflict-"))
        {
            return true;
        }
        self.gitignore
            .matched_path_or_any_parents(path, is_dir)
            .is_ignore()
    }
}
