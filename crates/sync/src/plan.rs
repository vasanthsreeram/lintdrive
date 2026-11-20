//! Decides what to send for a set of changed local paths, given what was last
//! saved and what the drive holds now. Pure, so every rule is tested here.
//!
//! The rules:
//! - A new or changed local file replaces the drive copy at the same path.
//! - If the drive copy changed since this computer last saved it (another
//!   device or the browser replaced it), it is left alone and this computer's
//!   version is saved beside it as `name (from DEVICE).ext`. Later edits keep
//!   going to that copy until the person resolves it.
//! - A file already on the drive with the same size as the local file is
//!   taken as the same file and not sent again. This covers a folder added
//!   again and an upload that finished just before the app quit.
//! - A deleted local file is kept on the drive unless the folder's
//!   "delete from the drive too" setting is on, and even then only if the drive
//!   copy is still the one this computer saved.

use std::collections::HashMap;

use crate::state::{Folder, Record};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalFile {
    pub size: u64,
    pub modified_ns: i128,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Send the file at `relative` to `target`, replacing what is there.
    Upload {
        relative: String,
        target: String,
        file: LocalFile,
        conflict: bool,
    },
    /// The drive already has this file; remember it without sending.
    Adopt {
        relative: String,
        record: Record,
    },
    Delete {
        relative: String,
        target: String,
    },
    /// Keep the drive copy and remember that the local file is gone.
    MarkGone {
        relative: String,
    },
    /// Stop tracking a file whose drive copy is already gone or not ours.
    Forget {
        relative: String,
    },
}

/// Whether a local observation differs from what was last saved.
pub fn changed(record: Option<&Record>, local: Option<LocalFile>) -> bool {
    match (record, local) {
        (None, None) => false,
        (None, Some(_)) => true,
        (Some(record), None) => !record.local_gone,
        (Some(record), Some(file)) => {
            record.local_gone || record.size != file.size || record.modified_ns != file.modified_ns
        }
    }
}

pub fn drive_path(folder: &Folder, relative: &str) -> String {
    format!("{}/{relative}", folder.remote)
}

/// `a/b/report.pdf` becomes `a/b/report (from Mac mini).pdf`.
pub fn conflict_path(path: &str, device: &str) -> String {
    let (dir, name) = match path.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, path),
    };
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (name, None),
    };
    let device: String = device
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let renamed = match extension {
        Some(extension) => format!("{stem} (from {device}).{extension}"),
        None => format!("{stem} (from {device})"),
    };
    match dir {
        Some(dir) => format!("{dir}/{renamed}"),
        None => renamed,
    }
}

fn adopted(file: LocalFile, remote_size: u64) -> Record {
    Record {
        size: file.size,
        modified_ns: file.modified_ns,
        remote_size,
        local_gone: false,
        conflict: false,
    }
}

pub fn plan(
    folder: &Folder,
    changes: &[(String, Option<LocalFile>)],
    drive: &HashMap<String, u64>,
    device: &str,
) -> Vec<Step> {
    let mut steps = Vec::new();
    for (relative, local) in changes {
        let record = folder.files.get(relative);
        if !changed(record, *local) {
            continue;
        }
        let original = drive_path(folder, relative);
        let copy = conflict_path(&original, device);
        let relative = relative.clone();
        match (record, *local) {
            (_, Some(file)) => {
                let (target, conflict) = match record {
                    Some(record) if record.conflict => (copy, true),
                    Some(record) => match drive.get(&original) {
                        // Sent before the app could note it (it quit or crashed).
                        Some(&size) if size == file.size && size != record.remote_size => {
                            steps.push(Step::Adopt {
                                relative,
                                record: adopted(file, size),
                            });
                            continue;
                        }
                        Some(&size) if size != record.remote_size => (copy, true),
                        _ => (original, false),
                    },
                    None => match drive.get(&original) {
                        None => (original, false),
                        Some(&size) if size == file.size => {
                            steps.push(Step::Adopt {
                                relative,
                                record: adopted(file, size),
                            });
                            continue;
                        }
                        Some(_) => (copy, true),
                    },
                };
                steps.push(Step::Upload {
                    relative,
                    target,
                    file,
                    conflict,
                });
            }
            (Some(record), None) => {
                let target = if record.conflict { copy } else { original };
                if !folder.mirror_deletes {
                    steps.push(Step::MarkGone { relative });
                } else if drive.get(&target) == Some(&record.remote_size) {
                    steps.push(Step::Delete { relative, target });
                } else {
                    steps.push(Step::Forget { relative });
                }
            }
            (None, None) => {}
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn folder(mirror_deletes: bool, files: &[(&str, Record)]) -> Folder {
        Folder {
            local: "/x/Notes".into(),
            remote: "Notes".into(),
            mirror_deletes,
            files: files
                .iter()
                .map(|(k, v)| ((*k).to_owned(), *v))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn record(size: u64, modified_ns: i128) -> Record {
        Record {
            size,
            modified_ns,
            remote_size: size,
            local_gone: false,
            conflict: false,
        }
    }

    fn local(size: u64, modified_ns: i128) -> Option<LocalFile> {
        Some(LocalFile { size, modified_ns })
    }

    #[test]
    fn new_and_edited_files_replace_the_drive_copy() {
        let folder = folder(false, &[("a.md", record(3, 1)), ("same.md", record(5, 1))]);
        let drive = HashMap::from([
            ("Notes/a.md".to_owned(), 3),
            ("Notes/same.md".to_owned(), 5),
        ]);
        let steps = plan(
            &folder,
            &[
                ("a.md".into(), local(4, 2)),
                ("b/c.md".into(), local(1, 1)),
                ("same.md".into(), local(5, 1)),
            ],
            &drive,
            "Mac",
        );
        assert_eq!(
            steps,
            [
                Step::Upload {
                    relative: "a.md".into(),
                    target: "Notes/a.md".into(),
                    file: LocalFile {
                        size: 4,
                        modified_ns: 2
                    },
                    conflict: false
                },
                Step::Upload {
                    relative: "b/c.md".into(),
                    target: "Notes/b/c.md".into(),
                    file: LocalFile {
                        size: 1,
                        modified_ns: 1
                    },
                    conflict: false
                },
            ]
        );
    }

    #[test]
    fn an_edit_made_elsewhere_is_never_overwritten() {
        let folder = folder(false, &[("a.md", record(3, 1))]);
        let drive = HashMap::from([("Notes/a.md".to_owned(), 99)]);
        let steps = plan(&folder, &[("a.md".into(), local(4, 2))], &drive, "Mac mini");
        assert_eq!(
            steps,
            [Step::Upload {
                relative: "a.md".into(),
                target: "Notes/a (from Mac mini).md".into(),
                file: LocalFile {
                    size: 4,
                    modified_ns: 2
                },
                conflict: true
            }]
        );
        // A different file already at that name when the folder is first added.
        let fresh = super::tests::folder(false, &[]);
        let steps = plan(&fresh, &[("a.md".into(), local(4, 2))], &drive, "Mac mini");
        assert!(matches!(&steps[0], Step::Upload { conflict: true, .. }));
        // The same size: taken as the same file.
        let steps = plan(&fresh, &[("a.md".into(), local(99, 2))], &drive, "Mac mini");
        assert!(matches!(&steps[0], Step::Adopt { .. }));
    }

    #[test]
    fn an_upload_the_app_had_no_time_to_note_is_not_a_conflict() {
        let folder = folder(false, &[("a.md", record(3, 1))]);
        let drive = HashMap::from([("Notes/a.md".to_owned(), 11)]);
        let steps = plan(&folder, &[("a.md".into(), local(11, 2))], &drive, "Mac");
        assert!(matches!(&steps[0], Step::Adopt { record, .. } if record.remote_size == 11));
    }

    #[test]
    fn deletions_stay_on_the_drive_unless_turned_on() {
        let files = [("a.md", record(3, 1))];
        let drive = HashMap::from([("Notes/a.md".to_owned(), 3)]);
        let gone = [("a.md".to_owned(), None)];
        assert_eq!(
            plan(&folder(false, &files), &gone, &drive, "Mac"),
            [Step::MarkGone {
                relative: "a.md".into()
            }]
        );
        assert_eq!(
            plan(&folder(true, &files), &gone, &drive, "Mac"),
            [Step::Delete {
                relative: "a.md".into(),
                target: "Notes/a.md".into()
            }]
        );
        // Changed elsewhere since: kept even with deletion on.
        let edited = HashMap::from([("Notes/a.md".to_owned(), 7)]);
        assert_eq!(
            plan(&folder(true, &files), &gone, &edited, "Mac"),
            [Step::Forget {
                relative: "a.md".into()
            }]
        );
        // Already marked gone: nothing more to do.
        let mut kept = record(3, 1);
        kept.local_gone = true;
        assert!(plan(&folder(false, &[("a.md", kept)]), &gone, &drive, "Mac").is_empty());
    }

    #[test]
    fn conflict_names_keep_the_extension() {
        assert_eq!(
            conflict_path("Notes/a/report.pdf", "Mac"),
            "Notes/a/report (from Mac).pdf"
        );
        assert_eq!(
            conflict_path("Notes/Makefile", "Mac"),
            "Notes/Makefile (from Mac)"
        );
        assert_eq!(conflict_path("Notes/.env", "Mac"), "Notes/.env (from Mac)");
        assert_eq!(conflict_path("Notes/x", "a/b"), "Notes/x (from a-b)");
    }
}
