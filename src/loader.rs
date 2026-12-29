//! Loading an M1 project the way the CLI does — not a bare `Project::load`.
//!
//! `Project::load` alone reads only `Project.m1prj`, leaving every parameter
//! Unknown-typed/unit-less and every CAN signal absent, so T030/T041/T042 go
//! dark on exactly the real projects this server exists to serve. The CLI
//! additionally layers in the discovered `parameters.m1cfg` and every `.m1dbc`;
//! this module does the same so an agent gets the same model as the CLI.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use m1_typecheck::parsed::{self, ParsedScript};
use m1_typecheck::project::Project;
use m1_typecheck::symbols::SymbolKind;

use crate::can::BusResolution;

pub struct ScriptLoadFailure {
    pub path: String,
    pub error: String,
}

pub struct GatheredProjectScripts {
    pub scripts: Vec<ParsedScript>,
    pub skipped: Vec<ScriptLoadFailure>,
}

/// Maximum scripts inspected in one project request.
const MAX_PROJECT_SCRIPTS: usize = 2000;

/// Discover one set of owned inputs for the budget and the inspection.
pub fn inspect_project(project_path: &Path) -> Result<(Project, GatheredProjectScripts), String> {
    let path = project_path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", project_path.display()))?;
    let dir = path.parent().ok_or("project has no parent directory")?;
    let files = crate::discovery::discover(dir)?;
    let count = files.scripts.len();
    if count > MAX_PROJECT_SCRIPTS {
        return Err(format!(
            "project has {count} .m1scr files, which exceeds the {} script per-request limit; \
             narrow the project or run the CLI directly",
            MAX_PROJECT_SCRIPTS,
        ));
    }
    let mut p = Project::load(&path).map_err(|e| format!("failed to load project: {e}"))?;
    if let Some(cfg) = files.config {
        p = p
            .with_config(&cfg)
            .map_err(|e| format!("config {}: {e}", cfg.display()))?;
    }

    for dbc in files.dbcs {
        let rel = dbc
            .strip_prefix(dir)
            .unwrap_or(&dbc)
            .to_string_lossy()
            .into_owned();
        // A malformed/unreadable DBC must not blank the model — skip just it.
        let _ = p.augment_dbc(&dbc, &rel);
    }
    Ok((p, gather_all_scripts(files.scripts)))
}

/// Load the exact DBC layouts once for bus load calculations. A malformed
/// database must never quietly remove traffic from a budget.
pub fn load_runtime_model(project_path: &Path) -> Result<crate::CanRuntimeModel, String> {
    let path = project_path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", project_path.display()))?;
    let project = Project::load(&path).map_err(|e| format!("failed to load project: {e}"))?;
    let dir = path.parent().ok_or("project has no parent directory")?;
    let owned = crate::discovery::discover(dir)?;
    let calibration = load_calibration(&project, owned.config.as_deref())?;
    let mut files = Vec::new();
    for dbc in owned.dbcs {
        let relative = dbc.strip_prefix(dir).unwrap_or(&dbc);
        let name = relative
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 CAN source path: {}", relative.display()))?;
        let bytes = std::fs::read(&dbc).map_err(|e| format!("{}: {e}", dbc.display()))?;
        files.push((name.to_owned(), bytes));
    }
    let sources: Vec<_> = files
        .iter()
        .map(|(path, bytes)| crate::CanDbcSource { path, bytes })
        .collect();
    let gathered = gather_load_scripts(&project, dir, owned.scripts)?;
    let mut model = crate::runtime::build_runtime_model(
        &project,
        &gathered.scripts,
        &sources,
        BusResolution::Load(&calibration),
    )?;
    model
        .skipped_scripts
        .extend(
            gathered
                .skipped
                .into_iter()
                .map(|failure| crate::CanSkippedScriptDto {
                    script: failure.path,
                    reason: failure.error,
                }),
        );
    model
        .skipped_scripts
        .sort_by(|a, b| a.script.cmp(&b.script));
    Ok(model)
}

/// The typechecker's config overlay keeps the first cell. For a load
/// estimate we need a single, unambiguous value from the same XML snapshot.
fn load_calibration(
    project: &Project,
    path: Option<&Path>,
) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    let Some(path) = path else {
        return Ok(values);
    };
    let error = |reason: String| format!("config {}: {reason}", path.display());
    let xml = m1_workspace::read_motec_xml(path).map_err(|e| error(e.to_string()))?;
    let doc = roxmltree::Document::parse(&xml).map_err(|e| error(e.to_string()))?;
    let table = project.symbols();
    for param in doc.descendants().filter(|n| n.has_tag_name("Parameter")) {
        let Some(name) = param.attribute("Name") else {
            continue;
        };
        // Match m1-typecheck's literal, then implicit Root. lookup.
        let Some(symbol) = table
            .get(name)
            .or_else(|| table.get(&m1_workspace::qualify_root(name)))
        else {
            continue;
        };
        let mut cells = param.children().filter(|n| n.has_tag_name("Cell"));
        let value = cells.next().and_then(|n| n.text()).unwrap_or("").trim();
        if cells.next().is_some() {
            return Err(error(format!(
                "parameter `{}` has multiple scalar cells",
                symbol.path
            )));
        }
        if values
            .insert(symbol.path.clone(), value.to_owned())
            .is_some()
        {
            return Err(error(format!("duplicate parameter `{}`", symbol.path)));
        }
    }
    Ok(values)
}

// Keep the declared spelling for symbol lookup. Compare paths lexically so
// redundant dots match without following parent directories or symlinks.
fn script_key(name: &str) -> PathBuf {
    Path::new(&name.replace('\\', "/"))
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect()
}

/// Reserve exact matches before using a case-insensitive fallback. Keep all
/// declarations in each pass so a second matching file remains an error.
fn select_scripts<'a>(
    owners: &'a BTreeMap<PathBuf, String>,
    root: &Path,
    mut paths: Vec<PathBuf>,
) -> Result<BTreeMap<&'a str, PathBuf>, String> {
    let mut selected = BTreeMap::new();
    for fold in [false, true] {
        let key = |path: &Path| {
            if fold {
                PathBuf::from(path.as_os_str().to_ascii_lowercase())
            } else {
                path.to_owned()
            }
        };
        let mut available = BTreeMap::<_, Vec<_>>::new();
        for (path, name) in owners {
            if !selected.contains_key(name.as_str()) {
                available.entry(key(path)).or_default().push(name.as_str());
            }
        }
        if available.is_empty() {
            break;
        }
        let mut unmatched = Vec::new();
        for path in paths {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            let matches = available
                .get(&key(relative))
                .or_else(|| available.get(&key(Path::new(path.file_name()?))));
            let Some(matches) = matches else {
                unmatched.push(path);
                continue;
            };
            let [name] = matches.as_slice() else {
                return Err(format!(
                    "multiple project functions match script `{}`",
                    relative.display()
                ));
            };
            if selected.insert(*name, path).is_some() {
                return Err(format!("multiple files match project script `{name}`"));
            }
        }
        paths = unmatched;
    }
    Ok(selected)
}

/// A project script can have an explicit relative Filename or use the
/// conventional Root.Group.Function -> Group.Function.m1scr mapping. Match
/// only paths found by the workspace walker, never open paths from the XML.
fn gather_load_scripts(
    project: &Project,
    root: &Path,
    scripts: Vec<PathBuf>,
) -> Result<GatheredProjectScripts, String> {
    let mut owners = BTreeMap::new();
    for symbol in project.symbols().iter() {
        if !matches!(symbol.kind, SymbolKind::Function | SymbolKind::Method) {
            continue;
        }
        // Kernel events and generated functions need no user script.
        if symbol.filename.is_none()
            && symbol.classname.as_deref().is_some_and(|class| {
                class == "BuiltIn.EventKernel" || class.starts_with("BuiltIn.FuncGenerated")
            })
        {
            continue;
        }
        let name = symbol
            .filename
            .clone()
            .unwrap_or_else(|| format!("{}.m1scr", m1_workspace::strip_root(&symbol.path)));
        if owners.insert(script_key(&name), name.clone()).is_some() {
            return Err(format!("multiple project functions own script `{name}`"));
        }
    }
    if owners.is_empty() {
        // A partial project snapshot may have no function declarations.
        return Ok(gather_all_scripts(scripts));
    }
    let mut selected = select_scripts(&owners, root, scripts)?;
    let mut skipped = Vec::new();
    let mut files = Vec::new();
    for name in owners.values() {
        if let Some(path) = selected.remove(name.as_str()) {
            files.push((name.clone(), path));
        } else {
            skipped.push(ScriptLoadFailure {
                path: name.clone(),
                error: "project script not found".to_string(),
            });
        }
    }
    Ok(read_scripts(files, skipped))
}

fn gather_all_scripts(scripts: Vec<PathBuf>) -> GatheredProjectScripts {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for path in scripts {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            skipped.push(ScriptLoadFailure {
                path: path.to_string_lossy().into_owned(),
                error: "script file name is not valid UTF-8".to_string(),
            });
            continue;
        };
        files.push((name.to_string(), path));
    }
    read_scripts(files, skipped)
}

fn read_scripts(
    files: Vec<(String, PathBuf)>,
    mut skipped: Vec<ScriptLoadFailure>,
) -> GatheredProjectScripts {
    let mut pairs = Vec::new();
    for (name, path) in files {
        match m1_workspace::read_text(&path) {
            Ok(source) => pairs.push((name, source)),
            Err(error) => skipped.push(ScriptLoadFailure {
                path: path.to_string_lossy().into_owned(),
                error: error.to_string(),
            }),
        }
    }
    GatheredProjectScripts {
        scripts: parsed::parse_all(&pairs),
        skipped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise case-sensitive paths even on filesystems that alias their names.
    #[test]
    fn distinct_case_variants_keep_their_own_script_and_scope() {
        let root = Path::new("project");
        let names = [
            "Update.m1scr",
            "update.m1scr",
            r".\ECU\Start.m1scr",
            "ECU/start.m1scr",
        ];
        let owners = names
            .map(|name| (script_key(name), name.to_string()))
            .into_iter()
            .collect();
        let mut paths = [
            "update.m1scr",
            "ECU/start.m1scr",
            "ECU/Start.m1scr",
            "Update.m1scr",
        ]
        .map(|path| root.join(path));
        for _ in 0..2 {
            let selected = select_scripts(&owners, root, paths.to_vec()).unwrap();
            assert_eq!(selected.len(), names.len());
            for name in names {
                assert_eq!(selected[name], root.join(script_key(name)));
            }
            paths.reverse();
        }
    }

    #[test]
    fn qualified_paths_only_fall_back_to_one_unmatched_owner() {
        let root = Path::new("project");
        let owners = ["ECU/Init.m1scr", "ECU/init.m1scr"]
            .map(|name| (script_key(name), name.to_string()))
            .into_iter()
            .collect();
        let folded = root.join("ecu/INIT.M1SCR");
        let exact = root.join("ECU/Init.m1scr");
        assert!(select_scripts(&owners, root, vec![folded.clone()]).is_err());
        let selected = select_scripts(&owners, root, vec![folded.clone(), exact.clone()]).unwrap();
        assert_eq!(selected["ECU/Init.m1scr"], exact);
        assert_eq!(selected["ECU/init.m1scr"], folded);
    }
}
