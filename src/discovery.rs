//! Project ownership for the released m1-workspace API. Replace this adapter
//! with discover_project_files when the shared scoped walker is released.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct ProjectFiles {
    pub scripts: Vec<PathBuf>,
    pub dbcs: Vec<PathBuf>,
    pub config: Option<PathBuf>,
}

fn entries(dir: &Path) -> Result<Vec<(PathBuf, fs::FileType)>, String> {
    let read = || -> std::io::Result<_> {
        fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.path(), entry.file_type()?))
            })
            .collect::<std::io::Result<Vec<_>>>()
    };
    read().map_err(|e| format!("{}: {e}", dir.display()))
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name()
        .is_some_and(|file| file.eq_ignore_ascii_case(name))
}

fn marker(files: &[(PathBuf, fs::FileType)]) -> bool {
    files
        .iter()
        .any(|(path, kind)| kind.is_file() && named(path, "Project.m1prj"))
}

fn calibration(files: &[(PathBuf, fs::FileType)]) -> Option<PathBuf> {
    files
        .iter()
        .filter(|(p, kind)| {
            kind.is_file()
                && p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("m1cfg"))
        })
        .map(|(p, _)| p)
        .min_by_key(|path| {
            (
                path.file_name().is_none_or(|s| s != "parameters.m1cfg"),
                !named(path, "parameters.m1cfg"),
                *path,
            )
        })
        .cloned()
}

pub(super) fn discover(root: &Path) -> Result<ProjectFiles, String> {
    let mut files = ProjectFiles::default();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let candidates = entries(&dir)?;
        if dir == root {
            files.config = calibration(&candidates);
        } else if marker(&candidates) {
            continue;
        }
        for (path, kind) in candidates {
            if named(&path, ".git") {
                continue;
            }
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && let Some(ext) = path.extension()
            {
                if ext.eq_ignore_ascii_case("m1scr") {
                    files.scripts.push(path);
                } else if ext.eq_ignore_ascii_case("m1dbc") {
                    files.dbcs.push(path);
                }
            }
        }
    }
    // A checkout may keep one calibration above its project. Never cross an
    // enclosing project, even if this descriptor has a custom file name.
    if files.config.is_none() {
        for parent in root.ancestors().skip(1) {
            let candidates = entries(parent)?;
            if marker(&candidates) {
                break;
            }
            files.config = calibration(&candidates);
            if files.config.is_some() {
                break;
            }
        }
    }
    files.scripts.sort();
    files.dbcs.sort();
    Ok(files)
}
