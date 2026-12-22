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
            "~$*",
            "~WRL*.tmp",
            ".~lock.*",
            "*.tmp",
            "*.part",
            "*.crdownload",
            "*.swp",
            "desktop.ini",
            "Thumbs.db",
        ] {
            let _ = builder.add_line(None, builtin);
        }
        let gitignore = builder.build().unwrap_or_else(|_| Gitignore::empty());
        Self { gitignore }
    }

    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if has_internal_ignore_name(path) {
            return true;
        }
        self.gitignore
            .matched_path_or_any_parents(path, is_dir)
            .is_ignore()
    }

    /// Checks whether `path` is ignored, testing internal filename rules before calling `path.is_dir()`.
    pub fn is_ignored_path(&self, path: &Path) -> bool {
        if has_internal_ignore_name(path) {
            return true;
        }
        self.gitignore
            .matched_path_or_any_parents(path, path.is_dir())
            .is_ignore()
    }
}

fn has_internal_ignore_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".zerocast.tmp")
        || lower.ends_with(".zerocast.part")
        || lower.ends_with(".zerocast.state.json")
        || lower.starts_with(".zerocast-index.db")
        || lower == ".zerocastignore"
        || lower.contains(".sync-conflict-")
        || lower.starts_with("~$")
        || (lower.starts_with("~wrl") && lower.ends_with(".tmp"))
        || lower.starts_with(".~lock.")
        || lower.ends_with(".tmp")
        || lower.ends_with(".part")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".swp")
        || lower == "desktop.ini"
        || lower == "thumbs.db"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ignore_rules_filter_office_and_editor_temp_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let matcher = FolderIgnoreMatcher::load(dir.path());

        for ignored in [
            "~$Presentation.PPTX",
            "~$report.docx",
            "~WRL0042.tmp",
            ".~lock.report.docx#",
            "save.TMP",
            "download.part",
            "archive.crdownload",
            ".notes.txt.swp",
            "Desktop.ini",
            "Thumbs.db",
            "doc.zerocast.tmp",
            "doc.sync-conflict-20261219-120000-PC1.pptx",
            ".zerocastignore",
        ] {
            assert!(
                matcher.is_ignored(&dir.path().join(ignored), false),
                "expected '{ignored}' to be ignored"
            );
        }

        for tracked in ["Presentation.pptx", "report.docx", "notes.txt", "data.xlsx"] {
            assert!(
                !matcher.is_ignored(&dir.path().join(tracked), false),
                "expected '{tracked}' NOT to be ignored"
            );
        }
    }
}
