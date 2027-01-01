//! Cargo workspace and crate metadata discovery.
//!
//! Prefers `cargo metadata --no-deps --offline` (via the `cargo_metadata` crate
//! with a bounded timeout), then falls back to Cargo.toml parsing with the
//! `toml` crate, and finally to a minimal directory scan. It never builds or
//! executes target code.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand};
use serde_json::Value;
use toml::Value as TomlValue;

const CARGO_METADATA_TIMEOUT_SECS: u64 = 30;

#[derive(Clone, Debug)]
pub struct TargetMeta {
    pub kinds: Vec<String>,
    pub name: String,
    pub src_path: PathBuf,
    pub edition: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DepMeta {
    pub name: String,
    pub crate_name: String,
    pub path: Option<PathBuf>,
    pub kind: Option<String>,
    pub rename: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CrateMeta {
    pub package_name: String,
    pub crate_name: String,
    pub version: String,
    pub edition: String,
    pub manifest_path: Option<PathBuf>,
    pub src_dir: Option<PathBuf>,
    pub targets: Vec<TargetMeta>,
    pub deps: Vec<DepMeta>,
}

#[derive(Clone, Debug)]
pub struct WorkspaceMeta {
    pub root: PathBuf,
    pub members: Vec<String>,
    pub default_members: Vec<String>,
    pub metadata_source: String,
    pub crates: Vec<CrateMeta>,
    pub fallback_reason: Option<String>,
}

pub fn normalize_crate_name(name: &str) -> String {
    name.replace('-', "_")
}

fn path_or_default(value: Option<&str>, fallback: &Path) -> PathBuf {
    match value {
        Some(s) if !s.is_empty() => {
            let p = PathBuf::from(s);
            if p.is_absolute() {
                p
            } else {
                fallback.join(p)
            }
        }
        _ => fallback.to_path_buf(),
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn package_name_from_id(id: &str) -> Option<String> {
    let (_, rest) = id.split_once('#')?;
    let name = rest.split_once('@').map(|(n, _)| n).unwrap_or(rest);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn dep_kind_str(kind: &DependencyKind) -> String {
    match kind {
        DependencyKind::Normal => "normal".to_string(),
        DependencyKind::Development => "dev".to_string(),
        DependencyKind::Build => "build".to_string(),
        _ => "normal".to_string(),
    }
}

fn parse_metadata_json(
    data: &Value,
    root_dir: &Path,
    source: String,
) -> Result<WorkspaceMeta, String> {
    let ws_root = data
        .get("workspace_root")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| root_dir.to_path_buf());
    let ws_root = canonical_or_self(&ws_root);

    let packages = data
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata has no packages array".to_string())?;

    let mut id_to_name: Vec<(String, String)> = Vec::new();
    for pkg in packages {
        let name = pkg
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("__unknown_crate__")
            .to_string();
        if let Some(id) = pkg.get("id").and_then(Value::as_str) {
            id_to_name.push((id.to_string(), name));
        }
    }

    let members = metadata_member_names(data.get("workspace_members"), &id_to_name, packages);
    let default_members =
        metadata_member_names(data.get("workspace_default_members"), &id_to_name, packages);

    let mut crates = Vec::new();
    for pkg in packages {
        let package_name = pkg
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("__unknown_crate__")
            .to_string();
        let version = pkg
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("0.0.0")
            .to_string();
        let edition = pkg
            .get("edition")
            .and_then(Value::as_str)
            .unwrap_or("2021")
            .to_string();
        let manifest_path = pkg
            .get("manifest_path")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        let manifest_dir = manifest_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ws_root.clone());
        let src_dir = manifest_dir.join("src");
        let src_dir = if src_dir.is_dir() {
            Some(canonical_or_self(&src_dir))
        } else {
            None
        };

        let mut targets = Vec::new();
        if let Some(arr) = pkg.get("targets").and_then(Value::as_array) {
            for target in arr {
                let kinds: Vec<String> = target
                    .get("kind")
                    .and_then(Value::as_array)
                    .map(|ks| {
                        ks.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let name = target
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&package_name)
                    .to_string();
                let Some(src_str) = target.get("src_path").and_then(Value::as_str) else {
                    continue;
                };
                let src_path = path_or_default(Some(src_str), &manifest_dir);
                let target_edition = target
                    .get("edition")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                targets.push(TargetMeta {
                    kinds,
                    name,
                    src_path: canonical_or_self(&src_path),
                    edition: target_edition,
                });
            }
        }
        let mut deps = Vec::new();
        if let Some(arr) = pkg.get("dependencies").and_then(Value::as_array) {
            for dep in arr {
                let Some(name) = dep.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let path = dep
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|p| canonical_or_self(&path_or_default(Some(p), &ws_root)));
                deps.push(DepMeta {
                    name: name.to_string(),
                    crate_name: normalize_crate_name(name),
                    path,
                    kind: dep.get("kind").and_then(Value::as_str).map(str::to_string),
                    rename: dep
                        .get("rename")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
        }
        crates.push(CrateMeta {
            crate_name: normalize_crate_name(&package_name),
            package_name,
            version,
            edition,
            manifest_path,
            src_dir,
            targets,
            deps,
        });
    }
    crates.sort_by(|a, b| a.package_name.cmp(&b.package_name));

    Ok(WorkspaceMeta {
        root: ws_root,
        members,
        default_members,
        metadata_source: source,
        crates,
        fallback_reason: None,
    })
}

fn metadata_member_names(
    value: Option<&Value>,
    id_to_name: &[(String, String)],
    packages: &[Value],
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = value.and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.as_str() {
                if let Some((_, name)) = id_to_name.iter().find(|(key, _)| key == id) {
                    out.push(name.clone());
                } else if let Some(name) = package_name_from_id(id) {
                    out.push(name);
                }
            }
        }
    }
    if out.is_empty() {
        out = packages
            .iter()
            .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
            .collect();
    }
    out.sort();
    out.dedup();
    out
}

fn workspace_from_cargo_metadata(
    metadata: &Metadata,
    root_dir: &Path,
    source: String,
) -> Result<WorkspaceMeta, String> {
    let ws_root = canonical_or_self(metadata.workspace_root.as_std_path());
    if metadata.packages.is_empty() {
        return Err("cargo metadata has no packages".to_string());
    }

    let mut member_names: Vec<String> = Vec::new();
    for pkg in &metadata.packages {
        if metadata.workspace_members.contains(&pkg.id) {
            member_names.push(pkg.name.to_string());
        }
    }
    if member_names.is_empty() {
        member_names = metadata
            .packages
            .iter()
            .map(|p| p.name.to_string())
            .collect();
    }
    member_names.sort();
    member_names.dedup();

    let mut default_names: Vec<String> = Vec::new();
    if metadata.workspace_default_members.is_available() {
        for id in metadata.workspace_default_members.iter() {
            if let Some(pkg) = metadata.packages.iter().find(|p| &p.id == id) {
                default_names.push(pkg.name.to_string());
            }
        }
    }
    if default_names.is_empty() {
        default_names = member_names.clone();
    }
    default_names.sort();
    default_names.dedup();

    let mut crates = Vec::new();
    for pkg in &metadata.packages {
        let package_name = pkg.name.to_string();
        let manifest_path = Some(canonical_or_self(pkg.manifest_path.as_std_path()));
        let manifest_dir = manifest_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ws_root.clone());
        let src_dir = manifest_dir.join("src");
        let src_dir = if src_dir.is_dir() {
            Some(canonical_or_self(&src_dir))
        } else {
            None
        };
        let targets = pkg
            .targets
            .iter()
            .map(|target| TargetMeta {
                kinds: target.kind.iter().map(|k| k.to_string()).collect(),
                name: target.name.clone(),
                src_path: canonical_or_self(target.src_path.as_std_path()),
                edition: Some(target.edition.to_string()),
            })
            .collect();
        let deps = pkg
            .dependencies
            .iter()
            .map(|dep| DepMeta {
                name: dep.name.clone(),
                crate_name: normalize_crate_name(&dep.name),
                path: dep.path.as_ref().map(|p| {
                    canonical_or_self(path_or_default(Some(p.as_str()), &ws_root).as_path())
                }),
                kind: Some(dep_kind_str(&dep.kind)),
                rename: dep.rename.clone(),
            })
            .collect();
        crates.push(CrateMeta {
            crate_name: normalize_crate_name(&package_name),
            package_name,
            version: pkg.version.to_string(),
            edition: pkg.edition.to_string(),
            manifest_path,
            src_dir,
            targets,
            deps,
        });
    }
    crates.sort_by(|a, b| a.package_name.cmp(&b.package_name));

    let _ = root_dir;
    Ok(WorkspaceMeta {
        root: ws_root,
        members: member_names,
        default_members: default_names,
        metadata_source: source,
        crates,
        fallback_reason: None,
    })
}

fn toml_str<'a>(value: &'a TomlValue, key: &str) -> Option<&'a str> {
    value.get(key).and_then(TomlValue::as_str)
}

fn toml_bool(value: &TomlValue, key: &str) -> Option<bool> {
    value.get(key).and_then(TomlValue::as_bool)
}

fn inherited_manifest_string(
    table: &TomlValue,
    key: &str,
    workspace_package: Option<&TomlValue>,
) -> Option<String> {
    match table.get(key) {
        Some(TomlValue::String(s)) => Some(s.clone()),
        Some(TomlValue::Table(t))
            if toml_bool(&TomlValue::Table(t.clone()), "workspace") == Some(true) =>
        {
            workspace_package
                .and_then(|wp| wp.get(key))
                .and_then(TomlValue::as_str)
                .map(str::to_string)
        }
        _ => None,
    }
}

fn expand_member_pattern(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let clean = pattern.trim().trim_end_matches('/');
    if clean.is_empty() || clean.starts_with('/') || clean.contains("..") {
        return Vec::new();
    }
    let mut current = vec![root.to_path_buf()];
    for segment in clean.split('/') {
        let mut next = Vec::new();
        for base in current {
            if segment == "*" {
                if let Ok(entries) = fs::read_dir(&base) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let name = entry.file_name().to_string_lossy().to_string();
                        if path.is_dir() && !name.starts_with('.') && name != "target" {
                            next.push(path);
                        }
                    }
                }
            } else if let Some((prefix, suffix)) = segment.split_once('*') {
                if let Ok(entries) = fs::read_dir(&base) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let name = entry.file_name().to_string_lossy().to_string();
                        if path.is_dir()
                            && name.starts_with(prefix)
                            && name.ends_with(suffix)
                            && !name.starts_with('.')
                        {
                            next.push(path);
                        }
                    }
                }
            } else {
                let path = base.join(segment);
                if path.is_dir() {
                    next.push(path);
                }
            }
        }
        current = next;
        if current.is_empty() {
            break;
        }
    }
    current.sort();
    current
}

fn manifest_dep_entries(
    manifest_dir: &Path,
    deps_table: Option<&TomlValue>,
    kind: &str,
    root_workspace_deps: Option<&TomlValue>,
    root_dir: &Path,
    member_paths: &BTreeMap<String, PathBuf>,
) -> Vec<DepMeta> {
    let mut out = Vec::new();
    let Some(TomlValue::Table(table)) = deps_table else {
        return out;
    };
    for (key, value) in table {
        let mut actual_name = key.clone();
        let mut rename = None;
        let mut path_value: Option<String> = None;
        let mut dep_path_base = manifest_dir.to_path_buf();
        let mut effective = value.clone();

        if let TomlValue::Table(t) = value {
            if toml_bool(value, "workspace") == Some(true) {
                if let Some(TomlValue::Table(root_deps)) = root_workspace_deps {
                    if let Some(workspace_value) = root_deps.get(key) {
                        effective = workspace_value.clone();
                        dep_path_base = root_dir.to_path_buf();
                    }
                }
                let _ = t;
            }
        }
        if let TomlValue::Table(t) = &effective {
            if let Some(pkg_name) = toml_str(&TomlValue::Table(t.clone()), "package") {
                actual_name = pkg_name.to_string();
                if key != pkg_name {
                    rename = Some(key.clone());
                }
            }
            if let Some(path) = toml_str(&TomlValue::Table(t.clone()), "path") {
                path_value = Some(path.to_string());
            }
        }
        let resolved_path = path_value
            .as_deref()
            .map(|p| canonical_or_self(&path_or_default(Some(p), &dep_path_base)))
            .or_else(|| member_paths.get(&actual_name).cloned());
        out.push(DepMeta {
            name: actual_name.clone(),
            crate_name: normalize_crate_name(&actual_name),
            path: resolved_path,
            kind: Some(kind.to_string()),
            rename,
        });
    }
    out
}

fn auto_targets(
    manifest_dir: &Path,
    subdir: &str,
    kinds: &[&str],
    edition: Option<String>,
) -> Vec<TargetMeta> {
    let dir = manifest_dir.join(subdir);
    let mut targets = Vec::new();
    let Ok(entries) = fs::read_dir(&dir) else {
        return targets;
    };
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if stem != "mod" {
                    names.push((stem.to_string(), path));
                }
            }
        } else if path.is_dir() {
            let main_rs = path.join("main.rs");
            if main_rs.is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    names.push((name.to_string(), main_rs));
                }
            }
        }
    }
    for (name, src_path) in names {
        targets.push(TargetMeta {
            kinds: kinds.iter().map(|s| s.to_string()).collect(),
            name,
            src_path: canonical_or_self(&src_path),
            edition: edition.clone(),
        });
    }
    targets
}

fn explicit_targets(
    manifest: &TomlValue,
    manifest_dir: &Path,
    key: &str,
    default_kind: &str,
    default_dir: &str,
    edition: Option<String>,
    crate_name: &str,
) -> Vec<TargetMeta> {
    let mut targets = Vec::new();
    if let Some(arr) = manifest.get(key).and_then(TomlValue::as_array) {
        for item in arr {
            let name = toml_str(item, "name").unwrap_or(crate_name).to_string();
            let default_path = format!("{}/{}.rs", default_dir, name);
            let path = toml_str(item, "path").unwrap_or(&default_path);
            let src_path = path_or_default(Some(path), manifest_dir);
            if src_path.is_file() {
                targets.push(TargetMeta {
                    kinds: vec![default_kind.to_string()],
                    name,
                    src_path: canonical_or_self(&src_path),
                    edition: edition.clone(),
                });
            }
        }
    }
    targets
}

fn parse_manifest_package(
    manifest_path: &Path,
    workspace_package: Option<&TomlValue>,
    root_workspace_deps: Option<&TomlValue>,
    root_dir: &Path,
    member_paths: &BTreeMap<String, PathBuf>,
) -> Result<CrateMeta, String> {
    let text = fs::read_to_string(manifest_path)
        .map_err(|e| format!("failed to read {}: {}", manifest_path.display(), e))?;
    let manifest: TomlValue = toml::from_str(&text)
        .map_err(|e| format!("failed to parse {}: {}", manifest_path.display(), e))?;
    let package = manifest
        .get("package")
        .ok_or_else(|| format!("{} has no [package]", manifest_path.display()))?;
    let package_name = toml_str(package, "name")
        .ok_or_else(|| format!("{} package.name missing", manifest_path.display()))?
        .to_string();
    let version = inherited_manifest_string(package, "version", workspace_package)
        .unwrap_or_else(|| "0.0.0".to_string());
    let edition = inherited_manifest_string(package, "edition", workspace_package)
        .unwrap_or_else(|| "2021".to_string());
    let manifest_dir = manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root_dir.to_path_buf());
    let manifest_dir = canonical_or_self(&manifest_dir);
    let crate_name = normalize_crate_name(&package_name);
    let target_edition = Some(edition.clone());

    let mut targets = Vec::new();
    let lib_path = manifest
        .get("lib")
        .and_then(|lib| toml_str(lib, "path"))
        .unwrap_or("src/lib.rs");
    let lib_src = path_or_default(Some(lib_path), &manifest_dir);
    if lib_src.is_file() {
        let lib_name = manifest
            .get("lib")
            .and_then(|lib| toml_str(lib, "name"))
            .unwrap_or(&crate_name)
            .to_string();
        let is_proc_macro = manifest
            .get("lib")
            .map(|lib| toml_bool(lib, "proc-macro") == Some(true))
            .unwrap_or(false);
        targets.push(TargetMeta {
            kinds: vec![if is_proc_macro { "proc-macro" } else { "lib" }.to_string()],
            name: lib_name,
            src_path: canonical_or_self(&lib_src),
            edition: target_edition.clone(),
        });
    }

    let explicit_bins = explicit_targets(
        &manifest,
        &manifest_dir,
        "bin",
        "bin",
        "src/bin",
        target_edition.clone(),
        &package_name,
    );
    if !explicit_bins.is_empty() {
        targets.extend(explicit_bins);
    } else {
        let main_rs = manifest_dir.join("src/main.rs");
        if main_rs.is_file() {
            targets.push(TargetMeta {
                kinds: vec!["bin".to_string()],
                name: package_name.clone(),
                src_path: canonical_or_self(&main_rs),
                edition: target_edition.clone(),
            });
        }
        targets.extend(auto_targets(
            &manifest_dir,
            "src/bin",
            &["bin"],
            target_edition.clone(),
        ));
    }
    for (key, kind, dir) in [
        ("example", "example", "examples"),
        ("test", "test", "tests"),
        ("bench", "bench", "benches"),
    ] {
        let explicit = explicit_targets(
            &manifest,
            &manifest_dir,
            key,
            kind,
            dir,
            target_edition.clone(),
            &crate_name,
        );
        if !explicit.is_empty() {
            targets.extend(explicit);
        } else {
            targets.extend(auto_targets(
                &manifest_dir,
                dir,
                &[kind],
                target_edition.clone(),
            ));
        }
    }

    let mut deps = Vec::new();
    for (section, kind) in [
        ("dependencies", "normal"),
        ("dev-dependencies", "dev"),
        ("build-dependencies", "build"),
    ] {
        deps.extend(manifest_dep_entries(
            &manifest_dir,
            manifest.get(section),
            kind,
            root_workspace_deps,
            root_dir,
            member_paths,
        ));
    }
    deps.sort_by(|a, b| a.name.cmp(&b.name));

    let src_dir = manifest_dir.join("src");
    let src_dir = if src_dir.is_dir() {
        Some(canonical_or_self(&src_dir))
    } else {
        None
    };

    Ok(CrateMeta {
        crate_name,
        package_name,
        version,
        edition,
        manifest_path: Some(canonical_or_self(manifest_path)),
        src_dir,
        targets,
        deps,
    })
}

fn workspace_from_manifests(root_dir: &Path) -> Result<WorkspaceMeta, String> {
    let root = canonical_or_self(root_dir);
    let root_manifest = root.join("Cargo.toml");
    if !root_manifest.is_file() {
        return Err(format!("Cargo.toml not found under {}", root.display()));
    }
    let root_text = fs::read_to_string(&root_manifest)
        .map_err(|e| format!("failed to read {}: {}", root_manifest.display(), e))?;
    let root_toml: TomlValue = toml::from_str(&root_text)
        .map_err(|e| format!("failed to parse {}: {}", root_manifest.display(), e))?;

    let workspace_table = root_toml.get("workspace");
    let workspace_package = workspace_table.and_then(|ws| ws.get("package"));
    let root_workspace_deps = workspace_table.and_then(|ws| ws.get("dependencies"));
    let root_package = root_toml.get("package");

    let mut manifest_paths: Vec<PathBuf> = Vec::new();
    let mut default_patterns: Option<Vec<String>> = None;
    let mut root_package_member = false;
    if let Some(ws) = workspace_table {
        if let Some(members) = ws.get("members").and_then(TomlValue::as_array) {
            for member in members {
                if let Some(pattern) = member.as_str() {
                    let expanded = expand_member_pattern(&root, pattern);
                    if expanded.is_empty() {
                        let candidate = root.join(pattern);
                        if candidate.join("Cargo.toml").is_file() {
                            manifest_paths.push(candidate.join("Cargo.toml"));
                        }
                    } else {
                        for path in expanded {
                            if path.join("Cargo.toml").is_file() {
                                manifest_paths.push(path.join("Cargo.toml"));
                            }
                        }
                    }
                }
            }
        }
        if root_package.is_some() {
            root_package_member = true;
        }
        if let Some(defaults) = ws.get("default-members").and_then(TomlValue::as_array) {
            default_patterns = Some(
                defaults
                    .iter()
                    .filter_map(TomlValue::as_str)
                    .map(str::to_string)
                    .collect(),
            );
        }
    } else if root_package.is_some() {
        root_package_member = true;
    } else {
        return Err(format!(
            "{} has neither [workspace] nor [package]",
            root_manifest.display()
        ));
    }
    if root_package_member {
        manifest_paths.push(root_manifest.clone());
    }
    let mut unique_manifests: BTreeSet<PathBuf> = BTreeSet::new();
    for path in manifest_paths {
        unique_manifests.insert(canonical_or_self(&path));
    }
    if unique_manifests.is_empty() {
        return Err("workspace has no member manifests".to_string());
    }

    let mut preliminary_paths: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut preliminary_packages: Vec<(PathBuf, String)> = Vec::new();
    for manifest_path in &unique_manifests {
        let text = match fs::read_to_string(manifest_path) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let toml_value: TomlValue = match toml::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if let Some(package) = toml_value.get("package") {
            if let Some(name) = toml_str(package, "name") {
                preliminary_packages.push((manifest_path.clone(), name.to_string()));
                if let Some(dir) = manifest_path.parent() {
                    preliminary_paths.insert(name.to_string(), canonical_or_self(dir));
                }
            }
        }
    }

    let mut crates = Vec::new();
    for manifest_path in &unique_manifests {
        match parse_manifest_package(
            manifest_path,
            workspace_package,
            root_workspace_deps,
            &root,
            &preliminary_paths,
        ) {
            Ok(krate) => crates.push(krate),
            Err(_) => continue,
        }
    }
    if crates.is_empty() {
        return Err("no parsable member Cargo.toml".to_string());
    }
    crates.sort_by(|a, b| a.package_name.cmp(&b.package_name));

    let mut members: Vec<String> = crates.iter().map(|c| c.package_name.clone()).collect();
    members.sort();
    members.dedup();

    let mut default_members = if let Some(patterns) = default_patterns {
        let mut names = Vec::new();
        for pattern in patterns {
            let expanded = expand_member_pattern(&root, &pattern);
            let mut paths = expanded;
            if paths.is_empty() {
                let candidate = root.join(&pattern);
                if candidate.join("Cargo.toml").is_file() {
                    paths.push(candidate);
                }
            }
            for path in paths {
                if let Some((_, name)) = preliminary_packages
                    .iter()
                    .find(|(manifest, _)| manifest.parent() == Some(path.as_path()))
                {
                    names.push(name.clone());
                }
            }
        }
        if names.is_empty() {
            members.clone()
        } else {
            names.sort();
            names.dedup();
            names
        }
    } else {
        members.clone()
    };
    default_members.sort();
    default_members.dedup();

    Ok(WorkspaceMeta {
        root,
        members,
        default_members,
        metadata_source: "manifest-fallback".to_string(),
        crates,
        fallback_reason: None,
    })
}

fn dir_scan_workspace(root_dir: &Path, reason: Option<String>) -> WorkspaceMeta {
    let root = canonical_or_self(root_dir);
    let dir_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("__unknown_crate__")
        .to_string();
    let crate_name = normalize_crate_name(&dir_name);
    let manifest_path = root.join("Cargo.toml");
    let manifest_path = if manifest_path.is_file() {
        Some(canonical_or_self(&manifest_path))
    } else {
        None
    };

    let mut targets = Vec::new();
    let main_rs = root.join("src/main.rs");
    if main_rs.is_file() {
        targets.push(TargetMeta {
            kinds: vec!["bin".to_string()],
            name: crate_name.clone(),
            src_path: canonical_or_self(&main_rs),
            edition: Some("2021".to_string()),
        });
    }
    let lib_rs = root.join("src/lib.rs");
    if lib_rs.is_file() {
        targets.push(TargetMeta {
            kinds: vec!["lib".to_string()],
            name: crate_name.clone(),
            src_path: canonical_or_self(&lib_rs),
            edition: Some("2021".to_string()),
        });
    }
    let src_dir = root.join("src");
    let src_dir = if src_dir.is_dir() {
        Some(canonical_or_self(&src_dir))
    } else {
        None
    };

    WorkspaceMeta {
        root,
        members: vec![dir_name.clone()],
        default_members: vec![dir_name.clone()],
        metadata_source: "dir-scan".to_string(),
        crates: vec![CrateMeta {
            package_name: dir_name,
            crate_name,
            version: "0.0.0".to_string(),
            edition: "2021".to_string(),
            manifest_path,
            src_dir,
            targets,
            deps: Vec::new(),
        }],
        fallback_reason: reason,
    }
}

fn run_cargo_metadata(root_dir: &Path) -> Result<Metadata, String> {
    let mut metadata_cmd = MetadataCommand::new();
    metadata_cmd
        .no_deps()
        .current_dir(root_dir)
        .other_options(vec!["--offline".to_string()]);
    let mut command = metadata_cmd.cargo_command();
    command.current_dir(root_dir);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to invoke cargo metadata: {}", e))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture cargo metadata stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture cargo metadata stderr".to_string())?;
    let out_handle = thread::spawn(move || {
        let mut reader = stdout;
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut reader = stderr;
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(CARGO_METADATA_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "cargo metadata timed out after {}s",
                        CARGO_METADATA_TIMEOUT_SECS
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed to wait for cargo metadata: {}", e));
            }
        }
    };
    let out = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&err);
        return Err(format!("cargo metadata failed: {}", stderr.trim()));
    }
    let text = String::from_utf8_lossy(&out);
    MetadataCommand::parse(text.as_ref())
        .map_err(|e| format!("failed to parse cargo metadata JSON: {}", e))
}

/// Load workspace metadata from `--metadata` file, cargo metadata (unless
/// disabled), Cargo.toml fallback, or minimal directory scan. Never builds
/// target code.
pub fn load_workspace(
    root_dir: &Path,
    metadata_file: Option<&Path>,
    no_cargo_metadata: bool,
) -> WorkspaceMeta {
    if let Some(path) = metadata_file {
        match fs::read_to_string(path)
            .map_err(|e| format!("failed to read metadata {}: {}", path.display(), e))
            .and_then(|text| {
                serde_json::from_str::<Value>(&text)
                    .map_err(|e| format!("failed to parse metadata {}: {}", path.display(), e))
            }) {
            Ok(data) => {
                let source = format!("metadata-file:{}", path.display());
                match parse_metadata_json(&data, root_dir, source) {
                    Ok(ws) => return ws,
                    Err(e) => {
                        return dir_scan_workspace(root_dir, Some(e));
                    }
                }
            }
            Err(e) => return dir_scan_workspace(root_dir, Some(e)),
        }
    }

    if !no_cargo_metadata {
        match run_cargo_metadata(root_dir) {
            Ok(metadata) => match workspace_from_cargo_metadata(
                &metadata,
                root_dir,
                "cargo-metadata".to_string(),
            ) {
                Ok(ws) => return ws,
                Err(e) => match workspace_from_manifests(root_dir) {
                    Ok(mut ws) => {
                        ws.fallback_reason = Some(e);
                        return ws;
                    }
                    Err(manifest_err) => {
                        return dir_scan_workspace(
                            root_dir,
                            Some(format!("{}; {}", e, manifest_err)),
                        );
                    }
                },
            },
            Err(e) => match workspace_from_manifests(root_dir) {
                Ok(mut ws) => {
                    ws.fallback_reason = Some(e);
                    return ws;
                }
                Err(manifest_err) => {
                    return dir_scan_workspace(root_dir, Some(format!("{}; {}", e, manifest_err)));
                }
            },
        }
    }

    match workspace_from_manifests(root_dir) {
        Ok(ws) => ws,
        Err(e) => dir_scan_workspace(root_dir, Some(e)),
    }
}

/// Single-file edition fallback: default edition 2021 (inferred).
pub fn default_single_edition() -> (&'static str, bool) {
    ("2021", true)
}
