//! Files a synced folder never sends: system clutter, dependency and version
//! control folders, and the temporary files editors write while saving.

/// Exact names skipped wherever they appear, as a file or as a folder.
const NAMES: &[&str] = &[
    ".DS_Store",
    ".AppleDouble",
    ".LSOverride",
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    ".TemporaryItems",
    ".DocumentRevisions-V100",
    "Icon\r",
    "Thumbs.db",
    "ehthumbs.db",
    "desktop.ini",
    "$RECYCLE.BIN",
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "__pycache__",
    ".venv",
    ".lintdrive-sync",
];

/// Suffixes of files that are still being written or are editor scratch.
const SUFFIXES: &[&str] = &[
    "~",
    ".swp",
    ".swo",
    ".swx",
    ".tmp",
    ".temp",
    ".crdownload",
    ".part",
    ".partial",
    ".download",
    ".pyc",
];

/// Prefixes of lock and autosave files (Office `~$`, Emacs `.#`, LibreOffice `.~lock.`).
const PREFIXES: &[&str] = &["~$", ".#", ".~lock.", "._"];

/// Whether one name (a single path segment) is junk.
pub fn is_excluded_name(name: &str) -> bool {
    NAMES.contains(&name)
        || SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        || (name.starts_with('#') && name.ends_with('#') && name.len() > 1)
        // Atomic saves by TextEdit, Pages and friends: "name.sb-1a2b3c4d-Xyz".
        || name.contains(".sb-")
}

/// Whether any segment of a `/`-separated relative path is junk.
pub fn is_excluded(relative: &str) -> bool {
    relative.split('/').any(is_excluded_name)
}

#[cfg(test)]
mod tests {
    use super::is_excluded;

    #[test]
    fn skips_clutter_and_scratch_files() {
        for path in [
            ".DS_Store",
            "photos/.DS_Store",
            "app/node_modules/left-pad/index.js",
            "repo/.git/HEAD",
            "notes.md.swp",
            "draft.docx~",
            "~$report.docx",
            ".#notes.org",
            "#notes.org#",
            "film.mov.crdownload",
            "letter.rtf.sb-2c1e7f9a-QxT1",
            "._photo.jpg",
        ] {
            assert!(is_excluded(path), "{path}");
        }
        for path in [
            "notes.md",
            "photos/beach.jpg",
            "git-notes.txt",
            "node_modules.md",
            "#tag.txt",
        ] {
            assert!(!is_excluded(path), "{path}");
        }
    }
}
