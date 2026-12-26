//! Loading an M1 project the way the CLI does — not a bare `Project::load`.
//!
//! `Project::load` alone reads only `Project.m1prj`, leaving every parameter
//! Unknown-typed/unit-less and every CAN signal absent, so T030/T041/T042 go
//! dark on exactly the real projects this server exists to serve. The CLI
//! additionally layers in the discovered `parameters.m1cfg` and every `.m1dbc`;
//! this module does the same so an agent gets the same model as the CLI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

/// Bound the whole-project work a single request can trigger: error if the
/// project rooted at `project_path` contains more than
/// [`MAX_PROJECT_SCRIPTS`] `.m1scr` files. Project inspection calls this first, so an
/// over-limit project fails fast rather than walking and parsing an unbounded
/// number of scripts on the single server task. The check is a directory walk
/// only — no file contents are read — and runs before the project model is
/// loaded.
pub fn check_project_script_budget(project_path: &Path) -> Result<(), String> {
    let Some(root) = project_path.parent() else {
        return Ok(());
    };
    let count = m1_workspace::find_scripts(root).len();
    if count > MAX_PROJECT_SCRIPTS {
        return Err(format!(
            "project has {count} .m1scr files, which exceeds the {} script per-request limit; \
             narrow the project or run the CLI directly",
            MAX_PROJECT_SCRIPTS,
        ));
    }
    Ok(())
}

/// Load `project_path` (`Project.m1prj`) and layer in the discovered
/// `parameters.m1cfg` (parameter types/units) and every `.m1dbc` under the
/// project directory (CAN signal types/ranges). A malformed `.m1dbc` is skipped
/// (kept non-fatal, like the CLI) rather than blanking the whole model.
pub fn load_project_full(project_path: &Path) -> Result<Project, String> {
    let mut p = Project::load(project_path).map_err(|e| format!("failed to load project: {e}"))?;

    let Some(dir) = project_path.parent() else {
        return Ok(p);
    };

    if let Some(cfg) = m1_workspace::find_config_file(dir) {
        p = p
            .with_config(&cfg)
            .map_err(|e| format!("config {}: {e}", cfg.display()))?;
    }

    for dbc in m1_workspace::find_dbc_files(dir) {
        let rel = dbc
            .strip_prefix(dir)
            .unwrap_or(&dbc)
            .to_string_lossy()
            .into_owned();
        // A malformed/unreadable DBC must not blank the model — skip just it.
        let _ = p.augment_dbc(&dbc, &rel);
    }
    Ok(p)
}

/// Load the exact DBC layouts once for bus load calculations. A malformed
/// database must never quietly remove traffic from a budget.
pub fn load_runtime_model(project_path: &Path) -> Result<crate::CanRuntimeModel, String> {
    let path = std::path::absolute(project_path).map_err(|e| e.to_string())?;
    let project = Project::load(&path).map_err(|e| format!("failed to load project: {e}"))?;
    let dir = path.parent().ok_or("project has no parent directory")?;
    let calibration = load_calibration(&project, dir)?;
    let mut files = Vec::new();
    for dbc in m1_workspace::find_dbc_files(dir) {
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
    let gathered = gather_load_scripts(&project, dir)?;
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
fn load_calibration(project: &Project, dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    let Some(path) = m1_workspace::find_config_file(dir) else {
        return Ok(values);
    };
    let error = |reason: String| format!("config {}: {reason}", path.display());
    let xml = m1_workspace::read_motec_xml(&path).map_err(|e| error(e.to_string()))?;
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

/// A project script can have an explicit relative Filename or use the
/// conventional Root.Group.Function -> Group.Function.m1scr mapping. Match
/// only paths found by the workspace walker, never open paths from the XML.
fn gather_load_scripts(project: &Project, root: &Path) -> Result<GatheredProjectScripts, String> {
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
        if owners
            .insert(name.replace('\\', "/"), name.clone())
            .is_some()
        {
            return Err(format!("multiple project functions own script `{name}`"));
        }
    }
    if owners.is_empty() {
        // A partial project snapshot may have no function declarations.
        return Ok(gather_all_scripts(root));
    }
    let mut selected = BTreeMap::new();
    for path in m1_workspace::find_scripts(root) {
        let relative = path.strip_prefix(root).unwrap_or(&path);
        let name = relative
            .to_str()
            .and_then(|s| owners.get(&s.replace('\\', "/")))
            .or_else(|| path.file_name()?.to_str().and_then(|s| owners.get(s)));
        if let Some(name) = name
            && selected.insert(name, path).is_some()
        {
            return Err(format!("multiple files match project script `{name}`"));
        }
    }
    let mut skipped = Vec::new();
    let mut files = Vec::new();
    for name in owners.values() {
        if let Some(path) = selected.remove(name) {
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

/// Parse every `.m1scr` under the project directory, named by file name (the
/// key the project uses to map a script to its group/function), matching the
/// CLI's whole-project pass set.
pub fn gather_project_scripts(project_path: &Path) -> GatheredProjectScripts {
    let Some(root) = project_path.parent() else {
        return GatheredProjectScripts {
            scripts: Vec::new(),
            skipped: Vec::new(),
        };
    };
    gather_all_scripts(root)
}

fn gather_all_scripts(root: &Path) -> GatheredProjectScripts {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for path in m1_workspace::find_scripts(root) {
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
