// SPDX-License-Identifier: GPL-3.0-or-later
//! Project + calibration loader.
//!
//! Mirrors the discovery/loading pattern in `m1-doc/src/loader.rs`: recursively
//! collect the selected project's `*.m1scr` files as `(logical name, source)`
//! pairs, build the `m1-typecheck` [`Project`], infer user-function return types
//! from the script bodies, then read the calibration *values* from the optional
//! `.m1cfg`.
//!
//! The discovered scripts are parsed once via `m1_typecheck::parsed::parse_all`
//! into [`ParsedScript`]s (each owns its `Cst`); the evaluator walks these CSTs
//! every tick without reparsing. The loader is an internal seam, so it does
//! surface `Project` and the parsed CSTs to the rest of the crate — the public
//! `Engine` facade (a later task) re-wraps it so no toolchain types leak past the
//! library boundary.

use crate::builtins::object::ObjectRules;
use crate::calib::Calibration;
use crate::error::EvalError;
use crate::triggers::{TriggerMap, TriggerStatus};
use crate::value::M1ScalarKind;
use m1_can::{CanDbcSource, CanRuntimeModel, runtime_model_loaded};
use m1_typecheck::Project;
use m1_typecheck::parsed::{ParsedScript, parse_all};
use m1_typecheck::symbols::SymbolKind;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Exact numeric storage families declared by project function signatures.
///
/// `m1-typecheck` intentionally exposes the language-level `ValueType` lattice,
/// which currently collapses `FixedPoint7dps` into `Unknown` in signatures and
/// does not retain whether a return type was declared or inferred. The evaluator
/// keeps this narrow companion index so call and return boundaries can obey the
/// raw project declaration without changing the upstream public model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignatureM1Types {
    return_kinds: HashMap<String, M1ScalarKind>,
    param_kinds: HashMap<(String, String), M1ScalarKind>,
}

impl SignatureM1Types {
    /// Exact declared numeric return family for `function`, if the signature
    /// declares one. Absence means the return is inferred or non-numeric.
    pub fn return_kind(&self, function: &str) -> Option<M1ScalarKind> {
        self.return_kinds.get(function).copied()
    }

    /// Exact declared numeric family for one named input parameter.
    pub fn param_kind(&self, function: &str, param: &str) -> Option<M1ScalarKind> {
        self.param_kinds
            .get(&(function.to_string(), param.to_string()))
            .copied()
    }
}

/// The result of loading a project: the typed symbol model, parsed scripts,
/// exact CAN model, and numeric calibration read from the `.m1cfg` (empty when
/// none given).
///
/// Adding [`Loaded::can`] is a source migration for callers that construct this
/// public struct directly. Prefer [`load`], which reads each `.m1dbc` once and
/// builds the field from the same project and script snapshot. A manual loader
/// can build the field with the re-exported
/// [`crate::runtime_model_loaded`] and [`crate::CanDbcSource`] API before using
/// its existing `Loaded` struct literal.
pub struct Loaded {
    /// The `m1-typecheck` project (symbols + resolution model).
    pub project: Project,
    /// Each selected `*.m1scr`, parsed once (name + owned CST).
    pub scripts: Vec<ParsedScript>,
    /// Exact DBC layout and bus bindings built from the same project, parsed
    /// scripts, and caller-owned `.m1dbc` byte snapshot as this load.
    pub can: CanRuntimeModel,
    /// Numeric calibration values (parameters + table cells).
    pub calib: Calibration,
    /// Exact numeric families from raw function signatures. This complements
    /// the typechecker's coarser `ValueType` model at evaluator boundaries.
    pub signature_m1_types: SignatureM1Types,
    /// Validation ranges declared on project value objects. Core object methods
    /// use this index for `Validate`, `Constrain`, and `Set`.
    pub object_rules: ObjectRules,
    /// Function symbols whose `.m1prj` `SelectedTrigger` resolves to the
    /// `On Startup` event kernel, including any resolved attribute reference.
    /// The whole-project runner executes these exactly once before the periodic
    /// loop.
    pub startup_fn_symbols: Vec<String>,
    /// Effective trigger state for every script-backed function. Runtime and
    /// coverage both use this map instead of the lossy `call_rate_hz` field.
    pub triggers: TriggerMap,
}

/// Load a project, its scripts, and (optionally) its calibration values.
///
/// `project_path` points at the `.m1prj`; scripts are discovered by walking that
/// file's parent directory, skipping nested projects and Git metadata.
/// `cfg_path`, when given, is loaded twice:
/// once into the `Project` (via `with_config`, for table/parameter *shape* and
/// types) and once into our [`Calibration`] value reader (for the actual
/// numbers).
///
/// Fails loud: any `m1-typecheck` `LoadError` or `.m1cfg` read/parse error is
/// mapped onto an [`EvalError`] rather than swallowed.
pub fn load(project_path: &Path, cfg_path: Option<&Path>) -> Result<Loaded, EvalError> {
    load_inner(project_path, cfg_path, false)
}

pub(crate) fn load_inner(
    project_path: &Path,
    cfg_path: Option<&Path>,
    reject_links: bool,
) -> Result<Loaded, EvalError> {
    if reject_links {
        inspect(project_path, true)?;
        if let Some(cfg) = cfg_path {
            inspect(cfg, true)?;
        }
    }
    let mut project = Project::load(project_path).map_err(load_err)?;

    // Augment the project with the cfg's table/parameter shape if provided. This
    // is the `m1-typecheck` view; the numeric values come from our own reader
    // below.
    if let Some(cfg) = cfg_path {
        project = project.with_config(cfg).map_err(load_err)?;
    }

    // Discover scripts relative to the project file's directory (mirrors m1-doc).
    // A bare filename has an empty parent, which cannot be canonicalised.
    let project_dir = project_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let paths = discover_sources(project_dir, reject_links)?;
    let pairs = collect_scripts(project_dir, &paths.scripts, &project)?;

    // Parse each selected script exactly once. The CSTs are shared with the
    // return-type inference pass and reused by the evaluator each tick.
    let scripts = parse_all(&pairs);
    for script in &scripts {
        if let Some(diagnostic) = script.cst.syntax_diagnostics().first() {
            return Err(EvalError::UnsupportedConstruct {
                kind: format!(
                    "script {:?} has invalid syntax: {}",
                    script.name, diagnostic.message
                ),
                at: diagnostic.byte_range.start,
            });
        }
    }

    // Infer user-function return types from the script bodies before the
    // evaluator runs, so call sites and `Out =` reads see concrete types.
    project.infer_return_types(&scripts);

    // Read every DBC source exactly once, retain its project-relative identity,
    // and build the runtime model from this same Project + ParsedScript
    // snapshot. m1-can performs no filesystem I/O on this path.
    let can_source_bytes = collect_can_sources(project_dir, paths.dbcs)?;
    let can_sources = can_source_bytes
        .iter()
        .map(|source| CanDbcSource {
            path: &source.path,
            bytes: &source.bytes,
        })
        .collect::<Vec<_>>();
    let can = runtime_model_loaded(&project, &scripts, &can_sources).map_err(|error| {
        EvalError::UnsupportedConstruct {
            kind: format!("CAN runtime model load failed: {error}"),
            at: 0,
        }
    })?;

    // Read the calibration *values*. We read the file ourselves (rather than
    // re-using `m1-typecheck`'s loader) because `with_config` keeps only the
    // shape; `Calibration::from_m1cfg_str` keeps the numbers.
    let mut calib = match cfg_path {
        Some(cfg) => {
            let xml = read_xml(cfg)?;
            Calibration::from_m1cfg_str(&xml)?
        }
        None => Calibration::default(),
    };

    let project_xml = read_xml(project_path)?;
    calib.apply_project_table_properties(&project_xml, &project)?;
    let signature_m1_types = signature_m1_types(&project_xml)?;
    let object_rules = ObjectRules::from_project_xml(&project_xml)?;
    let triggers = TriggerMap::from_project_xml(&project_xml, &project, &scripts)?;
    let startup_fn_symbols = triggers
        .iter()
        .filter_map(|(function, status)| {
            matches!(status, TriggerStatus::Startup).then_some(function.to_string())
        })
        .collect();

    Ok(Loaded {
        project,
        scripts,
        can,
        calib,
        signature_m1_types,
        object_rules,
        startup_fn_symbols,
        triggers,
    })
}

struct LoadedCanSource {
    path: String,
    bytes: Vec<u8>,
}

fn collect_can_sources(
    project_dir: &Path,
    paths: Vec<PathBuf>,
) -> Result<Vec<LoadedCanSource>, EvalError> {
    paths
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(project_dir).map_err(|error| {
                EvalError::UnsupportedConstruct {
                    kind: format!(
                        "CAN source {} is outside project directory {}: {error}",
                        path.display(),
                        project_dir.display()
                    ),
                    at: 0,
                }
            })?;
            let source_path = relative
                .to_str()
                .ok_or_else(|| EvalError::UnsupportedConstruct {
                    kind: format!(
                        "CAN source path {} is not valid UTF-8 and cannot be preserved exactly",
                        relative.display()
                    ),
                    at: 0,
                })?;
            let bytes = std::fs::read(&path).map_err(|error| EvalError::UnsupportedConstruct {
                kind: format!("cannot read CAN source {}: {error}", path.display()),
                at: 0,
            })?;
            Ok(LoadedCanSource {
                path: source_path.to_string(),
                bytes,
            })
        })
        .collect()
}

/// A nested project owns its entire subtree. Check before reading any
/// sources so discovery order cannot leak scripts or DBCs across packages.
/// A directory named Project.m1prj is not a project marker.
pub(crate) fn has_project_marker(entries: &[std::fs::DirEntry]) -> std::io::Result<bool> {
    for entry in entries {
        if entry.file_name().eq_ignore_ascii_case("Project.m1prj") && entry.file_type()?.is_file() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default, Debug)]
struct SourcePaths {
    scripts: Vec<PathBuf>,
    dbcs: Vec<PathBuf>,
}

fn inspect(path: &Path, reject_links: bool) -> Result<std::fs::Metadata, EvalError> {
    let metadata = if reject_links {
        std::fs::symlink_metadata(path)
    } else {
        std::fs::metadata(path)
    }
    .map_err(|error| EvalError::UnsupportedConstruct {
        kind: format!("cannot inspect project path {}: {error}", path.display()),
        at: 0,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!("strict project loading rejects symlink {}", path.display()),
            at: 0,
        });
    }
    Ok(metadata)
}

fn discover_sources(dir: &Path, reject_links: bool) -> Result<SourcePaths, EvalError> {
    if reject_links {
        inspect(dir, true)?;
    }
    let mut paths = SourcePaths::default();
    collect_source_paths(dir, reject_links, &mut paths, &mut HashSet::new())?;
    paths.scripts.sort();
    paths.dbcs.sort();
    Ok(paths)
}

fn collect_source_paths(
    dir: &Path,
    reject_links: bool,
    out: &mut SourcePaths,
    ancestors: &mut HashSet<PathBuf>,
) -> Result<(), EvalError> {
    let canonical =
        std::fs::canonicalize(dir).map_err(|error| EvalError::UnsupportedConstruct {
            kind: format!(
                "cannot resolve project directory {}: {error}",
                dir.display()
            ),
            at: 0,
        })?;
    if !ancestors.insert(canonical.clone()) {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!(
                "directory cycle while discovering project files at {}",
                dir.display()
            ),
            at: 0,
        });
    }
    let entries = std::fs::read_dir(dir)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .map_err(|error| EvalError::UnsupportedConstruct {
            kind: format!("cannot read project directory {}: {error}", dir.display()),
            at: 0,
        })?;
    if ancestors.len() > 1
        && has_project_marker(&entries).map_err(|error| EvalError::UnsupportedConstruct {
            kind: format!(
                "cannot inspect project marker in {}: {error}",
                dir.display()
            ),
            at: 0,
        })?
    {
        ancestors.remove(&canonical);
        return Ok(());
    }
    for entry in entries {
        if entry.file_name().eq_ignore_ascii_case(".git") {
            continue;
        }
        let path = entry.path();
        // Compatibility loads follow links, with cycle detection above.
        // Strict runs reject them before traversing or reading the target.
        let metadata = inspect(&path, reject_links)?;
        if metadata.is_dir() {
            collect_source_paths(&path, reject_links, out, ancestors)?;
        } else if metadata.is_file()
            && let Some(ext) = path.extension()
        {
            if ext.eq_ignore_ascii_case("m1scr") {
                out.scripts.push(path);
            } else if ext.eq_ignore_ascii_case("m1dbc") {
                out.dbcs.push(path);
            }
        }
    }
    ancestors.remove(&canonical);
    Ok(())
}

fn signature_m1_types(xml: &str) -> Result<SignatureM1Types, EvalError> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| EvalError::UnsupportedConstruct {
        kind: format!("project XML re-parse for signature types failed: {e}"),
        at: 0,
    })?;
    let mut types = SignatureM1Types::default();
    for component in doc
        .descendants()
        .filter(|node| node.has_tag_name("Component"))
    {
        let Some(function) = component.attribute("Name") else {
            continue;
        };
        let Some(signature) = component
            .children()
            .find(|node| node.has_tag_name("Signature"))
        else {
            continue;
        };
        if let Some(kind) = signature
            .attribute("ReturnType")
            .and_then(signature_scalar_kind)
        {
            types.return_kinds.insert(function.to_string(), kind);
        }
        if let Some(params) = signature
            .children()
            .find(|node| node.has_tag_name("Params"))
        {
            for param in params.children().filter(|node| node.has_tag_name("Param")) {
                let (Some(name), Some(kind)) = (
                    param.attribute("Name"),
                    param.attribute("Type").and_then(signature_scalar_kind),
                ) else {
                    continue;
                };
                types
                    .param_kinds
                    .insert((function.to_string(), name.to_string()), kind);
            }
        }
    }
    Ok(types)
}

fn signature_scalar_kind(raw: &str) -> Option<M1ScalarKind> {
    match raw.to_ascii_lowercase().replace([' ', '_'], "").as_str() {
        "f32" | "f64" | "float" | "floatingpoint" => Some(M1ScalarKind::FloatingPoint),
        "s8" | "s16" | "s32" | "s64" | "integer" => Some(M1ScalarKind::Integer),
        "u8" | "u16" | "u32" | "u64" | "unsignedinteger" => Some(M1ScalarKind::UnsignedInteger),
        "fixedpoint7dps" | "fixed7dps" => Some(M1ScalarKind::FixedPoint7dps),
        _ => None,
    }
}

/// Use the project model's decoder so calibration and trigger names match.
fn read_xml(path: &Path) -> Result<String, EvalError> {
    let bytes = std::fs::read(path).map_err(|e| EvalError::MissingCalibration {
        path: format!("{}: {e}", path.display()),
    })?;
    Ok(m1_workspace::decode(bytes))
}

/// Map a `m1-typecheck` `LoadError` onto our fail-loud [`EvalError`]. A project
/// that will not load is a hard error, not a recoverable condition.
fn load_err(e: m1_typecheck::project::LoadError) -> EvalError {
    EvalError::UnsupportedConstruct {
        kind: format!("project load failed: {e}"),
        at: 0,
    }
}

/// Public call sites, traces and coverage use unique basenames even when the
/// typechecker's exact scope key includes a project-relative directory.
pub(crate) fn script_basename(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

/// Resolve one trace key against discovered files only. A qualified declaration
/// can select a script even if a backup elsewhere has the same basename.
fn select_script<'a>(
    project_dir: &Path,
    declaration: Option<&str>,
    mut candidates: Vec<(&'a str, &'a Path)>,
) -> Result<(String, &'a Path), EvalError> {
    let (basename, first) = candidates[0];
    let qualified = declaration.is_some_and(|name| script_basename(name) != name);
    if let Some(filename) = declaration {
        let expected: PathBuf = filename.split(['/', '\\']).collect();
        let lookup = |path: &'a Path| {
            if qualified {
                path.strip_prefix(project_dir).ok()
            } else {
                path.file_name().map(Path::new)
            }
        };
        let exact = |&(_, path): &(&str, &'a Path)| lookup(path) == Some(expected.as_path());
        if candidates.iter().any(exact) {
            candidates.retain(exact);
        } else if qualified {
            candidates.retain(|&(_, path)| {
                lookup(path).is_some_and(|relative| {
                    relative
                        .as_os_str()
                        .eq_ignore_ascii_case(expected.as_os_str())
                })
            });
        }
    }
    let name = declaration.unwrap_or(basename);
    match candidates.as_slice() {
        [(_, path)] => Ok((name.to_owned(), path)),
        [] => Err(EvalError::UnsupportedConstruct {
            kind: format!("project script {name:?} does not match {}", first.display()),
            at: 0,
        }),
        [(_, a), (_, b), ..] => {
            let reason = if qualified {
                "ambiguous project-relative script"
            } else {
                "duplicate script basename"
            };
            Err(EvalError::UnsupportedConstruct {
                kind: format!("{reason} {name:?}: {} and {}", a.display(), b.display()),
                at: 0,
            })
        }
    }
}

fn collect_scripts(
    project_dir: &Path,
    paths: &[PathBuf],
    project: &Project,
) -> Result<Vec<(String, String)>, EvalError> {
    resolve_script_paths(project_dir, paths.iter().map(PathBuf::as_path), project)?
        .into_iter()
        .map(|(name, path)| {
            let bytes = std::fs::read(path).map_err(|error| EvalError::UnsupportedConstruct {
                kind: format!("cannot read script {}: {error}", path.display()),
                at: 0,
            })?;
            // Trace offsets must index the same decoded text as the editor.
            Ok((name, m1_workspace::decode(bytes)))
        })
        .collect()
}

/// Resolve declarations before opening any script. Conformance uses the same
/// rules to distinguish ambiguous bundles from explicit path selections.
pub(crate) fn resolve_script_paths<'a>(
    project_dir: &Path,
    paths: impl IntoIterator<Item = &'a Path>,
    project: &Project,
) -> Result<Vec<(String, &'a Path)>, EvalError> {
    let mut declared = HashMap::new();
    let mut conventional = HashMap::<String, Vec<String>>::new();
    for symbol in project.symbols().iter() {
        let Some(filename) = symbol.filename.as_deref() else {
            // M1 Build can omit Filename. Only use a conventional name when
            // a source actually exists. Many built-in methods have no script.
            if matches!(symbol.kind, SymbolKind::Function | SymbolKind::Method)
                && let Some(stem) = symbol.path.strip_prefix("Root.")
                && !stem.contains(['/', '\\', ':'])
            {
                let name = format!("{stem}.m1scr");
                conventional
                    .entry(name.to_ascii_lowercase())
                    .or_default()
                    .push(name);
            }
            continue;
        };
        if !filename.to_ascii_lowercase().ends_with(".m1scr") {
            continue;
        }
        if filename.contains(':')
            || filename
                .split(['/', '\\'])
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(EvalError::UnsupportedConstruct {
                kind: format!("invalid project-relative script filename {filename:?}"),
                at: 0,
            });
        }
        let basename = script_basename(filename);
        if let Some(previous) = declared.insert(basename.to_ascii_lowercase(), filename)
            && (previous != filename || basename != filename)
        {
            return Err(EvalError::UnsupportedConstruct {
                kind: format!(
                    "ambiguous project script declarations {previous:?} and {filename:?}"
                ),
                at: 0,
            });
        }
    }
    let mut groups = BTreeMap::<String, Vec<(&str, &Path)>>::new();
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| EvalError::UnsupportedConstruct {
                kind: format!("script path {} is not valid UTF-8", path.display()),
                at: 0,
            })?;
        if name.contains('\\') {
            return Err(EvalError::UnsupportedConstruct {
                kind: format!("script basename {name:?} contains a path separator"),
                at: 0,
            });
        }
        groups
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push((name, path));
    }
    let mut out = Vec::new();
    for (key, candidates) in groups {
        // An explicit claim and an implicit claim can resolve to different
        // owners in the function and group indexes. Never pick by XML order.
        let declaration = match (
            declared.remove(&key),
            conventional.get(&key).map(Vec::as_slice),
        ) {
            (filename, None) => filename,
            (None, Some([filename])) => Some(filename.as_str()),
            (_, Some(_)) => {
                return Err(EvalError::UnsupportedConstruct {
                    kind: format!("ambiguous conventional script basename {key:?}"),
                    at: 0,
                });
            }
        };
        out.push(select_script(project_dir, declaration, candidates)?);
    }
    if let Some(name) = declared
        .values()
        .copied()
        .filter(|name| script_basename(name) != *name)
        .min()
    {
        return Err(EvalError::UnsupportedConstruct {
            kind: format!("missing project-relative script {name:?}"),
            at: 0,
        });
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Absolute path to the hand-authored synthetic `tests/fixtures/mini`
    /// project. Synthetic: no proprietary MoTeC content.
    fn mini_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
    }

    fn virtual_can_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/virtual_can")
    }

    #[test]
    fn exact_script_spelling_wins_and_folded_ties_fail() {
        // Exercise a case-sensitive file set on every host.
        let dir = Path::new("project");
        let first = dir.join("SCRIPTS").join("UPDATE.M1SCR");
        let second = dir.join("Scripts").join("Update.m1scr");
        let choose = |name| {
            select_script(
                dir,
                Some(name),
                vec![("UPDATE.M1SCR", &first), ("Update.m1scr", &second)],
            )
        };
        assert_eq!(choose(r"Scripts\Update.m1scr").unwrap().1, second);
        assert_eq!(choose("Update.m1scr").unwrap().1, second);
        assert!(choose("scripts/update.m1scr").is_err());
        assert!(choose("update.m1scr").is_err());
    }

    #[test]
    fn windows_1252_calibration_keys_match_the_loaded_project() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("Project.m1prj");
        let cfg = temp.path().join("parameters.m1cfg");
        let xml = std::fs::read_to_string(mini_dir().join("Project.m1prj"))
            .unwrap()
            .replace("Demo.Gain", "Demo.Café Gain");
        std::fs::write(
            &project,
            m1_workspace::encode(&xml, m1_workspace::Encoding::Windows1252),
        )
        .unwrap();
        std::fs::write(&cfg, b"<Configuration><Parameter Name=\"Demo.Caf\xe9 Gain\"><Cell Type=\"f32\">2.5</Cell></Parameter></Configuration>").unwrap();
        let loaded = load(&project, Some(&cfg)).unwrap();
        assert!(
            loaded
                .project
                .symbols()
                .get("Root.Demo.Café Gain")
                .is_some()
        );
        assert_eq!(loaded.calib.params["Demo.Café Gain"].as_f64(), 2.5);
    }

    #[cfg(unix)]
    #[test]
    fn loads_scripts_through_file_and_directory_symlinks() {
        use std::os::unix::fs::symlink;

        for link_directory in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let project_dir = temp.path().join("project");
            let external = temp.path().join("external");
            std::fs::create_dir_all(&project_dir).unwrap();
            std::fs::create_dir_all(&external).unwrap();
            let project = project_dir.join("Project.m1prj");
            std::fs::copy(mini_dir().join("Project.m1prj"), &project).unwrap();
            let script = external.join("Demo.Update.m1scr");
            std::fs::copy(mini_dir().join("Scripts/Demo.Update.m1scr"), &script).unwrap();
            if link_directory {
                symlink(&external, project_dir.join("Scripts")).unwrap();
            } else {
                symlink(&script, project_dir.join("Demo.Update.m1scr")).unwrap();
            }

            let loaded = load(&project, None).expect("linked project script should load");
            assert_eq!(loaded.scripts.len(), 1);
            assert_eq!(loaded.scripts[0].name, "Demo.Update.m1scr");
            assert_eq!(
                loaded.scripts[0].cst.source(),
                std::fs::read_to_string(&script).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_directory_symlink_cycles_with_the_link_path() {
        let temp = tempfile::tempdir().unwrap();
        let scripts = temp.path().join("Scripts");
        std::fs::create_dir(&scripts).unwrap();
        let link = scripts.join("loop");
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();

        let error = discover_sources(temp.path(), false).expect_err("directory cycle must fail");
        let message = error.to_string();
        assert!(message.contains("directory cycle"), "{message}");
        assert!(message.contains(link.to_str().unwrap()), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_dangling_script_symlinks_with_the_link_path() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("Demo.Update.m1scr");
        std::os::unix::fs::symlink(temp.path().join("missing.m1scr"), &link).unwrap();

        let error =
            discover_sources(temp.path(), false).expect_err("unreadable script link must fail");
        let message = error.to_string();
        assert!(message.contains("cannot inspect project path"), "{message}");
        assert!(message.contains(link.to_str().unwrap()), "{message}");
    }

    #[test]
    fn loads_project_scripts_and_calibration() {
        let dir = mini_dir();
        let prj = dir.join("Project.m1prj");
        let cfg = dir.join("parameters.m1cfg");

        let loaded = load(&prj, Some(&cfg)).expect("mini fixture should load");

        // At least the project's declared symbols are present.
        assert!(
            loaded.project.symbols().iter().count() >= 1,
            "expected >=1 symbol"
        );
        // The FuncUser symbol backing the script resolves.
        assert!(
            loaded.project.symbols().get("Root.Demo.Update").is_some(),
            "Root.Demo.Update function symbol present"
        );

        // The one script was discovered and parsed.
        assert_eq!(loaded.scripts.len(), 1, "one .m1scr discovered");
        assert_eq!(loaded.scripts[0].name, "Demo.Update.m1scr");
        // The CST owns its non-empty source.
        assert!(!loaded.scripts[0].cst.source().is_empty());

        // The calibration value reader read the gain parameter. The `.m1cfg`
        // writes the unprefixed name `Demo.Gain` (real exports omit `Root.`).
        assert_eq!(
            loaded.calib.param("Demo.Gain"),
            Some(crate::value::M1Scalar::FloatingPoint(2.5))
        );
        // And the 2-D table cells.
        let map = loaded.calib.table("Demo.Map").expect("Demo.Map table");
        assert_eq!(map.axes.len(), 2);
        assert_eq!(
            map.body,
            vec![10.0, 30.0, 20.0, 40.0]
                .into_iter()
                .map(crate::value::M1Scalar::FloatingPoint)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn loads_without_config() {
        let dir = mini_dir();
        let prj = dir.join("Project.m1prj");

        let loaded = load(&prj, None).expect("load without cfg");
        assert_eq!(loaded.scripts.len(), 1);
        // No cfg means an empty calibration, not a guessed value.
        assert_eq!(loaded.calib.param("Demo.Gain"), None);
        assert!(loaded.calib.tables.is_empty());
    }

    #[test]
    fn loads_nested_dbc_from_the_same_owned_source_and_script_snapshot() {
        let source = virtual_can_dir();
        let temp = tempfile::tempdir().expect("temporary virtual-CAN fixture");
        let scripts = temp.path().join("Scripts");
        let dbc_dir = temp.path().join("dbc/vendor files");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir_all(&dbc_dir).unwrap();
        std::fs::copy(
            source.join("Project.m1prj"),
            temp.path().join("Project.m1prj"),
        )
        .unwrap();
        for script in ["CAN Receive.m1scr", "CAN Transmit.m1scr"] {
            std::fs::copy(source.join("Scripts").join(script), scripts.join(script)).unwrap();
        }
        let dbc = dbc_dir.join("Vehicle Network.m1dbc");
        std::fs::copy(source.join("dbc/vendor files/Vehicle Network.m1dbc"), &dbc).unwrap();

        let loaded = load(&temp.path().join("Project.m1prj"), None)
            .expect("copied virtual-CAN fixture loads");
        let module = &loaded.can.modules[0];
        assert_eq!(module.path, "Vehicle Network");
        assert_eq!(module.source_path, "dbc/vendor files/Vehicle Network.m1dbc");
        assert_eq!(module.bus_value, Some(0));
        assert_eq!(module.messages[0].frame_id, 0x123);

        // Changing both source files after load cannot alter the caller-owned
        // bytes, parsed scripts, or runtime model retained by `Loaded`.
        std::fs::write(&dbc, "<DBC><broken-after-load/></DBC>").unwrap();
        std::fs::write(scripts.join("CAN Receive.m1scr"), "broken after load").unwrap();
        assert_eq!(loaded.can.modules[0].bus_value, Some(0));
        assert_eq!(loaded.can.modules[0].messages[0].frame_id, 0x123);
        assert!(loaded.scripts.iter().any(|script| {
            script.name == "CAN Receive.m1scr"
                && script.cst.source().contains("Status Frame.Receive")
        }));
    }

    #[test]
    fn missing_project_fails_loud() {
        let missing = mini_dir().join("DoesNotExist.m1prj");
        match load(&missing, None) {
            Ok(_) => panic!("missing project should fail loud"),
            Err(e) => assert!(
                matches!(e, EvalError::UnsupportedConstruct { .. }),
                "missing project should fail loud, got {e:?}"
            ),
        }
    }
}
