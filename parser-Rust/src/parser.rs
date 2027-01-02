//! syn AST -> YASA UAST conversion and Rust project/module discovery.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use syn::Path as SynPath;

use proc_macro2::{Span, TokenStream, TokenTree};
use quote::ToTokens;
use serde_json::{json, Map, Value};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, BinOp, Block, Expr, ExprClosure, ExprForLoop, ExprIf, ExprLet, ExprMatch,
    ExprMethodCall, Fields, FnArg, GenericArgument, ImplItem, ImplItemFn, Item, ItemEnum, ItemFn,
    ItemImpl, ItemMod, ItemStruct, ItemTrait, ItemType, LocalInit, Member, Meta, Pat, PatIdent,
    PathArguments, ReturnType, Signature, Stmt, Token, TraitItem, TraitItemFn, Type,
    TypeParamBound, UnOp, UseTree, Visibility,
};

use crate::cargo_meta::{CrateMeta, TargetMeta, WorkspaceMeta};
use crate::uast::*;

const UAST_VERSION: &str = "0.1.64";
const COLUMN_UNIT: &str = "unicode_codepoint";
const MAX_RAW_TOKENS: usize = 2048;

#[derive(Default, Clone)]
struct AttrInfo {
    json: Vec<Value>,
    derives: Vec<String>,
    is_test: bool,
    async_main: bool,
    path_attr: Option<String>,
    has_no_mangle: bool,
    has_export_name: bool,
}

fn truncate_text(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("...");
    out
}

fn tokens_has_ident(text: &str, ident: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|part| part == ident)
}

fn path_to_string(path: &SynPath) -> String {
    let mut segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    if let Some(first) = segments.first_mut() {
        if path.leading_colon.is_some() {
            *first = format!("::{}", first);
        }
    }
    segments.join("::")
}

fn vis_to_string(vis: &Visibility) -> String {
    match vis {
        Visibility::Public(_) => "pub".to_string(),
        Visibility::Restricted(r) => r.to_token_stream().to_string(),
        Visibility::Inherited => String::new(),
    }
}

fn extract_attrs(attrs: &[Attribute]) -> AttrInfo {
    let mut info = AttrInfo::default();
    for attr in attrs {
        let path = path_to_string(attr.path());
        let tokens = match &attr.meta {
            Meta::List(list) => list.tokens.to_string(),
            Meta::NameValue(nv) => nv.value.to_token_stream().to_string(),
            Meta::Path(_) => String::new(),
        };
        let raw = attr.to_token_stream().to_string();
        let is_inner = matches!(attr.style, syn::AttrStyle::Inner(_));
        info.json.push(json!({
            "path": path,
            "tokens": if tokens.is_empty() { Value::Null } else { Value::String(truncate_text(&tokens, MAX_RAW_TOKENS)) },
            "raw": truncate_text(&raw, MAX_RAW_TOKENS),
            "isInner": is_inner
        }));

        if path == "test" {
            info.is_test = true;
        }
        if path == "cfg" && tokens_has_ident(&tokens, "test") {
            info.is_test = true;
        }
        if path == "derive" {
            if let Meta::List(list) = &attr.meta {
                if let Ok(paths) =
                    list.parse_args_with(Punctuated::<SynPath, Token![,]>::parse_terminated)
                {
                    for p in paths {
                        info.derives.push(path_to_string(&p));
                    }
                }
            }
            if info.derives.is_empty() && !tokens.is_empty() {
                for part in tokens.split(',') {
                    let name = part.trim();
                    if !name.is_empty() {
                        info.derives.push(name.to_string());
                    }
                }
            }
        }
        if matches!(
            path.as_str(),
            "tokio::main" | "async_std::main" | "actix_web::main" | "rocket::main"
        ) {
            info.async_main = true;
        }
        if path == "path" {
            if let Meta::NameValue(nv) = &attr.meta {
                if let syn::Expr::Lit(lit) = &nv.value {
                    if let syn::Lit::Str(s) = &lit.lit {
                        info.path_attr = Some(s.value());
                    }
                }
            }
        }
        if path == "no_mangle" {
            info.has_no_mangle = true;
        }
        if path == "export_name" {
            info.has_export_name = true;
        }
    }
    info
}

fn attrs_meta(info: &AttrInfo) -> Map<String, Value> {
    let mut m = Map::new();
    if !info.json.is_empty() {
        m.insert("attributes".to_string(), Value::Array(info.json.clone()));
    }
    if !info.derives.is_empty() {
        m.insert(
            "derives".to_string(),
            Value::Array(info.derives.iter().cloned().map(Value::String).collect()),
        );
    }
    if info.is_test {
        m.insert("isTest".to_string(), Value::Bool(true));
    }
    if info.async_main {
        m.insert("isAsyncMain".to_string(), Value::Bool(true));
        m.insert("entrypointCandidate".to_string(), Value::Bool(true));
    }
    if let Some(p) = &info.path_attr {
        m.insert("pathAttr".to_string(), Value::String(p.clone()));
    }
    if info.has_no_mangle {
        m.insert("noMangle".to_string(), Value::Bool(true));
    }
    if info.has_export_name {
        m.insert("exportName".to_string(), Value::Bool(true));
    }
    m
}

fn merge_meta(base: Value, extra: Map<String, Value>) -> Value {
    let mut m = match base {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for (k, v) in extra {
        m.insert(k, v);
    }
    Value::Object(m)
}

fn json_i64_from_lit(lit: &syn::Lit) -> Option<Value> {
    match lit {
        syn::Lit::Int(i) => i.base10_parse::<i64>().ok().map(|v| json!(v)).or_else(|| {
            i.base10_parse::<u64>()
                .ok()
                .map(|_| json!(i.base10_digits()))
        }),
        syn::Lit::Float(f) => f.base10_parse::<f64>().ok().map(|v| json!(v)),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct LoopResultCtx {
    result_name: String,
    label: Option<String>,
}

struct Ctx<'a> {
    file: String,
    module_path: String,
    context_dir: PathBuf,
    counter: usize,
    loop_results: Vec<LoopResultCtx>,
    diagnostics: &'a mut Vec<Value>,
}

impl<'a> Ctx<'a> {
    fn new(
        file: &str,
        module_path: &str,
        context_dir: &Path,
        diagnostics: &'a mut Vec<Value>,
    ) -> Self {
        Self {
            file: file.to_string(),
            module_path: module_path.to_string(),
            context_dir: context_dir.to_path_buf(),
            counter: 0,
            loop_results: Vec::new(),
            diagnostics,
        }
    }

    fn find_loop_result(&self, label: Option<&str>) -> Option<String> {
        match label {
            Some(l) => self
                .loop_results
                .iter()
                .rev()
                .find(|ctx| ctx.label.as_deref() == Some(l))
                .map(|ctx| ctx.result_name.clone()),
            None => self.loop_results.last().map(|ctx| ctx.result_name.clone()),
        }
    }

    fn file(&self) -> &str {
        &self.file
    }

    fn tmp(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{}_{}", prefix, self.counter)
    }

    fn warn(&mut self, span: Span, message: &str) {
        self.diagnostics.push(json!({
            "level": "warning",
            "file": self.file,
            "line": span.start().line,
            "column": span.start().column + 1,
            "message": message
        }));
    }
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct FileMeta {
    crate_name: String,
    crate_display_name: String,
    module_path: String,
    is_crate_root: bool,
    is_mod_rs: bool,
    is_orphan: bool,
    edition: String,
    target_kinds: Vec<String>,
    package_name: String,
    is_single: bool,
    edition_inferred: bool,
}

struct FileEntry {
    package_name: String,
    node: Value,
}

struct ProjectBuilder<'a> {
    root: PathBuf,
    workspace: &'a WorkspaceMeta,
    files: BTreeMap<String, FileEntry>,
    visited: HashSet<PathBuf>,
    diagnostics: Vec<Value>,
}

pub fn parse_project(root_dir: &Path, workspace: &WorkspaceMeta) -> Value {
    let root = fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
    let mut builder = ProjectBuilder {
        root: root.clone(),
        workspace,
        files: BTreeMap::new(),
        visited: HashSet::new(),
        diagnostics: Vec::new(),
    };
    if let Some(reason) = &workspace.fallback_reason {
        builder.diagnostics.push(json!({
            "level": "warning",
            "file": root.to_string_lossy(),
            "message": format!("metadata fallback to directory scan: {}", reason)
        }));
    }

    // 1) Crate targets from cargo metadata / manifest fallback.
    let mut crates_sorted: Vec<&CrateMeta> = workspace.crates.iter().collect();
    crates_sorted.sort_by(|a, b| a.package_name.cmp(&b.package_name));
    for krate in crates_sorted {
        let mut targets_sorted: Vec<&TargetMeta> = krate.targets.iter().collect();
        targets_sorted.sort_by(|a, b| a.src_path.cmp(&b.src_path));
        for target in targets_sorted {
            if !target.src_path.is_file() {
                continue;
            }
            let kinds = target.kinds.clone();
            let edition = target
                .edition
                .clone()
                .unwrap_or_else(|| krate.edition.clone());
            let module_path = krate.crate_name.clone();
            let target_src = target.src_path.clone();
            let target_parent = target_src
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.clone());
            let meta = FileMeta {
                crate_name: krate.crate_name.clone(),
                crate_display_name: krate.package_name.clone(),
                module_path: module_path.clone(),
                is_crate_root: true,
                is_mod_rs: false,
                is_orphan: false,
                edition,
                target_kinds: kinds,
                package_name: module_path.clone(),
                is_single: false,
                edition_inferred: false,
            };
            builder.build_file(&target.src_path, meta, &target_parent);
        }
    }

    // 2) Orphan .rs files not reachable from any crate target (or loose dirs).
    let all_rs = collect_rs_files(&root);
    for path in all_rs {
        let canon = fs::canonicalize(&path).unwrap_or(path);
        if builder.visited.contains(&canon) {
            continue;
        }
        let meta = builder.orphan_meta(&canon);
        let context_dir = module_context_dir(&canon, meta.is_crate_root);
        builder.build_file(&canon, meta, &context_dir);
    }

    builder.finish()
}

impl<'a> ProjectBuilder<'a> {
    fn orphan_meta(&self, path: &Path) -> FileMeta {
        // Find a crate whose manifest directory contains the file.
        let mut best: Option<&CrateMeta> = None;
        for krate in &self.workspace.crates {
            let crate_dir = crate_manifest_dir(krate, &self.root);
            if path.starts_with(&crate_dir) {
                let better = best
                    .map(|b| {
                        let bdir = crate_manifest_dir(b, &self.root);
                        crate_dir.as_os_str().len() > bdir.as_os_str().len()
                    })
                    .unwrap_or(true);
                if better {
                    best = Some(krate);
                }
            }
        }
        if let Some(krate) = best {
            let crate_dir = crate_manifest_dir(krate, &self.root);
            let module_path = derive_module_path(path, &crate_dir, &krate.crate_name);
            let is_root = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n == "lib.rs" || n == "main.rs")
                .unwrap_or(false)
                && path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("src");
            let ctx_dir = module_context_dir(path, is_root);
            let _ = ctx_dir;
            return FileMeta {
                crate_name: krate.crate_name.clone(),
                crate_display_name: krate.package_name.clone(),
                module_path: module_path.clone(),
                is_crate_root: is_root,
                is_mod_rs: path.file_name().and_then(|n| n.to_str()) == Some("mod.rs"),
                is_orphan: true,
                edition: krate.edition.clone(),
                target_kinds: Vec::new(),
                package_name: module_path,
                is_single: false,
                edition_inferred: false,
            };
        }
        let rel = path
            .strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let stem = rel.trim_end_matches(".rs");
        let module_path = if stem == "lib" || stem == "main" {
            "__unknown_crate__".to_string()
        } else {
            format!(
                "__unknown_crate__::{}",
                stem.trim_start_matches("src/").replace('/', "::")
            )
        };
        FileMeta {
            crate_name: "__unknown_crate__".to_string(),
            crate_display_name: "__unknown_crate__".to_string(),
            module_path: module_path.clone(),
            is_crate_root: stem == "lib" || stem == "main",
            is_mod_rs: path.file_name().and_then(|n| n.to_str()) == Some("mod.rs"),
            is_orphan: true,
            edition: "2021".to_string(),
            target_kinds: Vec::new(),
            package_name: module_path,
            is_single: false,
            edition_inferred: true,
        }
    }

    fn build_file(&mut self, path: &Path, meta: FileMeta, context_dir: &Path) {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.visited.contains(&canon) {
            return;
        }
        self.visited.insert(canon.clone());
        let path_str = canon.to_string_lossy().to_string();
        let source = match fs::read_to_string(&canon) {
            Ok(s) => s.strip_prefix('\u{feff}').unwrap_or(&s).to_string(),
            Err(e) => {
                self.diagnostics.push(json!({
                    "level": "error",
                    "file": path_str,
                    "message": format!("failed to read file: {}", e)
                }));
                return;
            }
        };
        let parsed = match syn::parse_file(&source) {
            Ok(file) => file,
            Err(err) => {
                self.diagnostics.push(json!({
                    "level": "error",
                    "file": path_str,
                    "message": err.to_string()
                }));
                let span = Span::call_site();
                let meta_value = json!({
                    "crateName": meta.crate_name,
                    "crateDisplayName": meta.crate_display_name,
                    "modulePath": meta.module_path,
                    "moduleName": meta.module_path.rsplit("::").next().unwrap_or("").to_string(),
                    "isCrateRoot": meta.is_crate_root,
                    "isModRs": meta.is_mod_rs,
                    "isOrphan": meta.is_orphan,
                    "edition": meta.edition,
                    "targetKinds": meta.target_kinds,
                    "packageName": meta.package_name,
                    "isSingle": meta.is_single,
                    "editionInferred": meta.edition_inferred,
                    "columnUnit": COLUMN_UNIT,
                    "rustSchemaVersion": "1",
                    "parseError": true
                });
                let pkg = package_declaration(
                    identifier(&meta.module_path, span, &path_str, empty_meta()),
                    span,
                    &path_str,
                    json!({}),
                );
                let unit = make_node(
                    "CompileUnit",
                    span,
                    &path_str,
                    json!({
                        "body": [pkg],
                        "language": "rust",
                        "languageVersion": meta.edition,
                        "uri": meta.module_path,
                        "version": UAST_VERSION
                    }),
                    meta_value,
                );
                self.files.insert(
                    path_str.clone(),
                    FileEntry {
                        package_name: meta.package_name,
                        node: unit,
                    },
                );
                return;
            }
        };

        // Discover child modules declared with `mod foo;` (including nested inline mods).
        self.discover_external_mods(&parsed.items, &meta, context_dir, &meta.module_path);

        // Build this file's CompileUnit.
        let mut map_ctx = Ctx::new(
            &path_str,
            &meta.module_path,
            context_dir,
            &mut self.diagnostics,
        );
        let file_attrs = extract_attrs(&parsed.attrs);
        let mut body = Vec::new();
        let file_span = Span::call_site();
        let mut pkg_meta = Map::new();
        pkg_meta.insert(
            "kind".to_string(),
            Value::String(
                if meta.is_crate_root {
                    "crate"
                } else {
                    "module"
                }
                .to_string(),
            ),
        );
        pkg_meta.insert(
            "crateName".to_string(),
            Value::String(meta.crate_name.clone()),
        );
        pkg_meta.insert(
            "modulePath".to_string(),
            Value::String(meta.module_path.clone()),
        );
        pkg_meta.insert("isCrateRoot".to_string(), Value::Bool(meta.is_crate_root));
        body.push(package_declaration(
            identifier(&meta.module_path, file_span, &path_str, empty_meta()),
            file_span,
            &path_str,
            Value::Object(pkg_meta),
        ));
        let mapped = map_items(&mut map_ctx, &parsed.items);
        body.extend(mapped);

        let mut unit_meta = Map::new();
        unit_meta.insert(
            "crateName".to_string(),
            Value::String(meta.crate_name.clone()),
        );
        unit_meta.insert(
            "crateDisplayName".to_string(),
            Value::String(meta.crate_display_name.clone()),
        );
        unit_meta.insert(
            "modulePath".to_string(),
            Value::String(meta.module_path.clone()),
        );
        unit_meta.insert(
            "moduleName".to_string(),
            Value::String(
                meta.module_path
                    .rsplit("::")
                    .next()
                    .unwrap_or("")
                    .to_string(),
            ),
        );
        unit_meta.insert("isCrateRoot".to_string(), Value::Bool(meta.is_crate_root));
        unit_meta.insert("isModRs".to_string(), Value::Bool(meta.is_mod_rs));
        unit_meta.insert("isOrphan".to_string(), Value::Bool(meta.is_orphan));
        unit_meta.insert("edition".to_string(), Value::String(meta.edition.clone()));
        unit_meta.insert(
            "targetKinds".to_string(),
            Value::Array(
                meta.target_kinds
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        unit_meta.insert(
            "packageName".to_string(),
            Value::String(meta.package_name.clone()),
        );
        unit_meta.insert("isSingle".to_string(), Value::Bool(meta.is_single));
        unit_meta.insert(
            "editionInferred".to_string(),
            Value::Bool(meta.edition_inferred),
        );
        unit_meta.insert(
            "columnUnit".to_string(),
            Value::String(COLUMN_UNIT.to_string()),
        );
        unit_meta.insert(
            "rustSchemaVersion".to_string(),
            Value::String("1".to_string()),
        );
        if !file_attrs.json.is_empty() {
            unit_meta.insert(
                "attributes".to_string(),
                Value::Array(file_attrs.json.clone()),
            );
        }

        let unit = make_node(
            "CompileUnit",
            file_span,
            &path_str,
            json!({
                "body": Value::Array(body),
                "language": "rust",
                "languageVersion": meta.edition,
                "uri": meta.module_path,
                "version": UAST_VERSION
            }),
            Value::Object(unit_meta),
        );
        self.files.insert(
            path_str.clone(),
            FileEntry {
                package_name: meta.package_name,
                node: unit,
            },
        );
    }

    fn discover_external_mods(
        &mut self,
        items: &[Item],
        parent_meta: &FileMeta,
        context_dir: &Path,
        module_path: &str,
    ) {
        for item in items {
            if let Item::Mod(item_mod) = item {
                let mod_ident = item_mod.ident.to_string();
                let child_module_path = format!("{}::{}", module_path, mod_ident);
                if let Some((_, inner_items)) = &item_mod.content {
                    let child_ctx_dir = context_dir.join(&mod_ident);
                    self.discover_external_mods(
                        inner_items,
                        parent_meta,
                        &child_ctx_dir,
                        &child_module_path,
                    );
                } else {
                    let attrs = extract_attrs(&item_mod.attrs);
                    let resolved =
                        resolve_mod_file(context_dir, &mod_ident, attrs.path_attr.as_deref());
                    match resolved {
                        ModResolution::Found(path) => {
                            let is_mod_rs =
                                path.file_name().and_then(|n| n.to_str()) == Some("mod.rs");
                            let child_ctx_dir = if is_mod_rs {
                                path.parent()
                                    .map(Path::to_path_buf)
                                    .unwrap_or_else(|| context_dir.to_path_buf())
                            } else {
                                path.parent()
                                    .map(|p| {
                                        p.join(
                                            path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
                                        )
                                    })
                                    .unwrap_or_else(|| context_dir.to_path_buf())
                            };
                            let child_meta = FileMeta {
                                crate_name: parent_meta.crate_name.clone(),
                                crate_display_name: parent_meta.crate_display_name.clone(),
                                module_path: child_module_path.clone(),
                                is_crate_root: false,
                                is_mod_rs,
                                is_orphan: false,
                                edition: parent_meta.edition.clone(),
                                target_kinds: parent_meta.target_kinds.clone(),
                                package_name: child_module_path.clone(),
                                is_single: false,
                                edition_inferred: parent_meta.edition_inferred,
                            };
                            self.build_file(&path, child_meta, &child_ctx_dir);
                        }
                        ModResolution::NotFound => {
                            if !attrs.is_test {
                                self.diagnostics.push(json!({
                                    "level": "warning",
                                    "file": parent_meta.module_path,
                                    "message": format!("module `{}` file not found under {}", mod_ident, context_dir.display())
                                }));
                            }
                        }
                        ModResolution::Ambiguous(_a, _b) => {
                            // Keep the first candidate (foo.rs) and record a diagnostic.
                            self.diagnostics.push(json!({
                                "level": "warning",
                                "file": parent_meta.module_path,
                                "message": format!("ambiguous module `{}`: both foo.rs and foo/mod.rs exist", mod_ident)
                            }));
                        }
                    }
                }
            }
        }
    }

    fn finish(self) -> Value {
        let mut files = Map::new();
        for (path, entry) in self.files {
            files.insert(
                path,
                json!({
                    "node": entry.node,
                    "packageName": entry.package_name
                }),
            );
        }
        let package_info = json!({
            "pathName": "",
            "files": Value::Object(files),
            "subs": Value::Object(Map::new())
        });

        let mut crates_json = Map::new();
        let mut crate_names: Vec<&str> = self
            .workspace
            .crates
            .iter()
            .map(|c| c.package_name.as_str())
            .collect();
        crate_names.sort();
        for name in crate_names {
            if let Some(krate) = self
                .workspace
                .crates
                .iter()
                .find(|c| c.package_name == name)
            {
                let targets: Vec<Value> = krate
                    .targets
                    .iter()
                    .map(|t| {
                        json!({
                            "kind": t.kinds,
                            "name": t.name,
                            "srcPath": t.src_path.to_string_lossy(),
                            "isCrateRoot": true
                        })
                    })
                    .collect();
                let manifest_dir = crate_manifest_dir(krate, &self.root);
                let src_dir = krate
                    .src_dir
                    .clone()
                    .unwrap_or_else(|| manifest_dir.join("src"));
                let deps: Vec<Value> = krate
                    .deps
                    .iter()
                    .map(|dep| {
                        json!({
                            "name": dep.name,
                            "crateName": dep.crate_name,
                            "path": dep.path.as_ref().map(|p| p.to_string_lossy().to_string()),
                            "kind": dep.kind,
                            "rename": dep.rename
                        })
                    })
                    .collect();
                crates_json.insert(
                    name.to_string(),
                    json!({
                        "name": krate.package_name,
                        "crateName": krate.crate_name,
                        "version": krate.version,
                        "edition": krate.edition,
                        "manifestPath": krate.manifest_path.as_ref().map(|p| p.to_string_lossy().to_string()),
                        "srcDir": src_dir.to_string_lossy(),
                        "targets": targets,
                        "deps": deps
                    }),
                );
            }
        }

        let module_name = if self.workspace.crates.len() == 1 {
            self.workspace.crates[0].package_name.clone()
        } else {
            self.root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("__unknown_module__")
                .to_string()
        };

        json!({
            "language": "rust",
            "uastVersion": UAST_VERSION,
            "moduleName": module_name,
            "workspace": {
                "root": self.workspace.root.to_string_lossy(),
                "members": self.workspace.members,
                "defaultMembers": self.workspace.default_members,
                "metadataSource": self.workspace.metadata_source
            },
            "crates": Value::Object(crates_json),
            "packageInfo": package_info,
            "diagnostics": self.diagnostics
        })
    }
}

fn crate_manifest_dir(krate: &CrateMeta, root: &Path) -> PathBuf {
    krate
        .manifest_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf())
}
enum ModResolution {
    Found(PathBuf),
    NotFound,
    Ambiguous(PathBuf, PathBuf),
}

fn resolve_mod_file(context_dir: &Path, mod_name: &str, path_attr: Option<&str>) -> ModResolution {
    if let Some(attr) = path_attr {
        let p = context_dir.join(attr);
        return if p.is_file() {
            ModResolution::Found(p)
        } else {
            ModResolution::NotFound
        };
    }
    let a = context_dir.join(format!("{}.rs", mod_name));
    let b = context_dir.join(mod_name).join("mod.rs");
    match (a.is_file(), b.is_file()) {
        (true, true) => ModResolution::Ambiguous(a, b),
        (true, false) => ModResolution::Found(a),
        (false, true) => ModResolution::Found(b),
        (false, false) => ModResolution::NotFound,
    }
}

fn module_context_dir(file: &Path, is_root: bool) -> PathBuf {
    let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_root || name == "mod.rs" {
        parent
    } else {
        parent.join(file.file_stem().and_then(|s| s.to_str()).unwrap_or(""))
    }
}

fn collect_rs_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                if name == "target"
                    || name == ".git"
                    || name == "node_modules"
                    || (name.starts_with('.') && name != ".")
                {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

fn derive_module_path(path: &Path, crate_dir: &Path, crate_name: &str) -> String {
    let src_dir = {
        let src = crate_dir.join("src");
        if path.starts_with(&src) {
            src
        } else {
            crate_dir.to_path_buf()
        }
    };
    let rel = path.strip_prefix(&src_dir).unwrap_or(path);
    let mut parts: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(String::from))
        .collect();
    if let Some(last) = parts.last_mut() {
        *last = last.trim_end_matches(".rs").to_string();
    }
    if parts.last().map(|s| s.as_str()) == Some("mod") {
        parts.pop();
    }
    if parts.len() == 1 && (parts[0] == "lib" || parts[0] == "main") {
        return crate_name.to_string();
    }
    if parts.is_empty() {
        crate_name.to_string()
    } else {
        format!("{}::{}", crate_name, parts.join("::"))
    }
}

// ---------------------------------------------------------------------------
// Single-file parsing
// ---------------------------------------------------------------------------

pub fn parse_single_file(
    path: &Path,
    edition: &str,
    edition_inferred: bool,
) -> Result<Value, String> {
    let canon = fs::canonicalize(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let path_str = canon.to_string_lossy().to_string();
    let source = fs::read_to_string(&canon).map_err(|e| format!("{}: {}", path_str, e))?;
    let source = source
        .strip_prefix('\u{feff}')
        .unwrap_or(&source)
        .to_string();
    let parsed = syn::parse_file(&source).map_err(|e| format!("{}: {}", path_str, e))?;
    let context_dir = canon.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut diagnostics: Vec<Value> = Vec::new();
    let mut ctx = Ctx::new(&path_str, "crate", &context_dir, &mut diagnostics);
    let file_attrs = extract_attrs(&parsed.attrs);
    let span = Span::call_site();
    let mut body = Vec::new();
    body.push(package_declaration(
        identifier("crate", span, &path_str, empty_meta()),
        span,
        &path_str,
        json!({ "kind": "crate", "modulePath": "crate", "isCrateRoot": true }),
    ));
    body.extend(map_items(&mut ctx, &parsed.items));

    let mut meta = Map::new();
    meta.insert(
        "crateName".to_string(),
        Value::String("__single__".to_string()),
    );
    meta.insert(
        "crateDisplayName".to_string(),
        Value::String("__single__".to_string()),
    );
    meta.insert("modulePath".to_string(), Value::String("crate".to_string()));
    meta.insert("moduleName".to_string(), Value::String("crate".to_string()));
    meta.insert("isCrateRoot".to_string(), Value::Bool(true));
    meta.insert("isModRs".to_string(), Value::Bool(false));
    meta.insert("isOrphan".to_string(), Value::Bool(false));
    meta.insert("edition".to_string(), Value::String(edition.to_string()));
    meta.insert("targetKinds".to_string(), json!([]));
    meta.insert(
        "packageName".to_string(),
        Value::String("crate".to_string()),
    );
    meta.insert("isSingle".to_string(), Value::Bool(true));
    meta.insert("editionInferred".to_string(), Value::Bool(edition_inferred));
    meta.insert(
        "columnUnit".to_string(),
        Value::String(COLUMN_UNIT.to_string()),
    );
    meta.insert(
        "rustSchemaVersion".to_string(),
        Value::String("1".to_string()),
    );
    if !file_attrs.json.is_empty() {
        meta.insert("attributes".to_string(), Value::Array(file_attrs.json));
    }
    let unit = make_node(
        "CompileUnit",
        span,
        &path_str,
        json!({
            "body": Value::Array(body),
            "language": "rust",
            "languageVersion": edition,
            "uri": "crate",
            "version": UAST_VERSION
        }),
        Value::Object(meta),
    );
    Ok(unit)
}

// ---------------------------------------------------------------------------
// Items
// ---------------------------------------------------------------------------

fn map_items(ctx: &mut Ctx, items: &[Item]) -> Vec<Value> {
    let mut out = Vec::new();
    for item in items {
        out.extend(map_item(ctx, item));
    }
    out
}

fn map_item(ctx: &mut Ctx, item: &Item) -> Vec<Value> {
    match item {
        Item::Fn(item_fn) => vec![map_item_fn(ctx, item_fn)],
        Item::Struct(item_struct) => vec![map_struct(ctx, item_struct)],
        Item::Enum(item_enum) => vec![map_enum(ctx, item_enum)],
        Item::Trait(item_trait) => vec![map_trait(ctx, item_trait)],
        Item::Impl(item_impl) => vec![map_impl(ctx, item_impl)],
        Item::Union(item_union) => vec![map_union(ctx, item_union)],
        Item::Type(item_type) => vec![map_type_alias(ctx, item_type)],
        Item::Const(item_const) => {
            let attrs = extract_attrs(&item_const.attrs);
            let mut meta = attrs_meta(&attrs);
            meta.insert("isConst".to_string(), Value::Bool(true));
            meta.insert(
                "visibility".to_string(),
                Value::String(vis_to_string(&item_const.vis)),
            );
            vec![var_decl(
                identifier(
                    &item_const.ident.to_string(),
                    item_const.ident.span(),
                    ctx.file(),
                    empty_meta(),
                ),
                map_expr(ctx, &item_const.expr),
                map_type(ctx, &item_const.ty),
                false,
                item_const.span(),
                ctx.file(),
                Value::Object(meta),
            )]
        }
        Item::Static(item_static) => {
            let attrs = extract_attrs(&item_static.attrs);
            let mut meta = attrs_meta(&attrs);
            meta.insert("isStatic".to_string(), Value::Bool(true));
            meta.insert(
                "mutability".to_string(),
                Value::String(item_static.mutability.to_token_stream().to_string()),
            );
            meta.insert(
                "visibility".to_string(),
                Value::String(vis_to_string(&item_static.vis)),
            );
            vec![var_decl(
                identifier(
                    &item_static.ident.to_string(),
                    item_static.ident.span(),
                    ctx.file(),
                    empty_meta(),
                ),
                map_expr(ctx, &item_static.expr),
                map_type(ctx, &item_static.ty),
                false,
                item_static.span(),
                ctx.file(),
                Value::Object(meta),
            )]
        }
        Item::Use(item_use) => map_use(ctx, item_use),
        Item::ExternCrate(item_extern) => {
            let attrs = extract_attrs(&item_extern.attrs);
            let mut meta = attrs_meta(&attrs);
            meta.insert("isExternCrate".to_string(), Value::Bool(true));
            meta.insert(
                "visibility".to_string(),
                Value::String(vis_to_string(&item_extern.vis)),
            );
            let crate_name = item_extern.ident.to_string();
            let local = item_extern
                .rename
                .as_ref()
                .map(|(_, id)| id.to_string())
                .unwrap_or_else(|| crate_name.clone());
            let from = string_literal(&crate_name, item_extern.span(), ctx.file(), empty_meta());
            let imported = identifier("*", item_extern.span(), ctx.file(), empty_meta());
            let local_id = identifier(&local, item_extern.span(), ctx.file(), empty_meta());
            let init = import_expr(
                from,
                local_id.clone(),
                imported,
                item_extern.span(),
                ctx.file(),
                json!({ "isUse": true, "usePath": crate_name }),
            );
            vec![var_decl(
                local_id,
                init,
                dynamic_type(item_extern.span(), ctx.file(), empty_meta()),
                false,
                item_extern.span(),
                ctx.file(),
                Value::Object(meta),
            )]
        }
        Item::Mod(item_mod) => vec![map_mod_item(ctx, item_mod)],
        Item::Macro(item_macro) => {
            let attrs = extract_attrs(&item_macro.attrs);
            let span = item_macro.span();
            if let Some(ident) = &item_macro.ident {
                let mut meta = attrs_meta(&attrs);
                meta.insert("isMacroDef".to_string(), Value::Bool(true));
                meta.insert("macroName".to_string(), Value::String(ident.to_string()));
                meta.insert(
                    "rawTokens".to_string(),
                    Value::String(truncate_text(
                        &item_macro.mac.tokens.to_string(),
                        MAX_RAW_TOKENS,
                    )),
                );
                vec![noop(span, ctx.file(), Value::Object(meta))]
            } else {
                let mut expr = map_macro(ctx, &item_macro.mac, span);
                expr = merge_meta(expr, attrs_meta(&attrs));
                if is_statement_like(&expr) {
                    vec![expr]
                } else {
                    vec![expression_stmt(expr, span, ctx.file(), empty_meta())]
                }
            }
        }
        Item::ForeignMod(item_foreign) => map_foreign_mod(ctx, item_foreign),
        Item::TraitAlias(item_alias) => {
            let attrs = extract_attrs(&item_alias.attrs);
            let mut meta = attrs_meta(&attrs);
            meta.insert("isTraitAlias".to_string(), Value::Bool(true));
            meta.insert(
                "visibility".to_string(),
                Value::String(vis_to_string(&item_alias.vis)),
            );
            meta.insert(
                "bounds".to_string(),
                Value::String(truncate_text(
                    &item_alias.bounds.to_token_stream().to_string(),
                    MAX_RAW_TOKENS,
                )),
            );
            vec![var_decl(
                identifier(
                    &item_alias.ident.to_string(),
                    item_alias.ident.span(),
                    ctx.file(),
                    empty_meta(),
                ),
                Value::Null,
                dynamic_type(item_alias.span(), ctx.file(), empty_meta()),
                false,
                item_alias.span(),
                ctx.file(),
                Value::Object(meta),
            )]
        }
        Item::Verbatim(tokens) => vec![noop(
            Span::call_site(),
            ctx.file(),
            json!({ "unsupported": true, "verbatim": truncate_text(&tokens.to_string(), MAX_RAW_TOKENS) }),
        )],
        _ => vec![noop(
            item.span(),
            ctx.file(),
            json!({ "unsupported": true, "rustKind": format!("{:?}", std::mem::discriminant(item)) }),
        )],
    }
}

fn map_use(ctx: &mut Ctx, item_use: &syn::ItemUse) -> Vec<Value> {
    let attrs = extract_attrs(&item_use.attrs);
    let vis = vis_to_string(&item_use.vis);
    let mut leaves: Vec<(Vec<String>, String, String, bool)> = Vec::new();
    flatten_use_tree(&item_use.tree, &mut Vec::new(), &mut leaves);
    let mut out = Vec::new();
    for (segments, local, imported, glob) in leaves {
        let full = if glob {
            format!("{}::*", segments.join("::"))
        } else {
            segments.join("::")
        };
        let (from_path, imported_name) = if glob {
            (segments.join("::"), "*".to_string())
        } else if segments.len() > 1 {
            (
                segments[..segments.len() - 1].join("::"),
                segments.last().cloned().unwrap_or_default(),
            )
        } else if segments.len() == 1 {
            (String::new(), segments[0].clone())
        } else {
            (String::new(), imported.clone())
        };
        let span = item_use.span();
        let from = string_literal(&from_path, span, ctx.file(), empty_meta());
        let local_id = identifier(&local, span, ctx.file(), empty_meta());
        let imported_id = identifier(&imported_name, span, ctx.file(), empty_meta());
        let mut meta = attrs_meta(&attrs);
        meta.insert("isUse".to_string(), Value::Bool(true));
        meta.insert("usePath".to_string(), Value::String(full));
        meta.insert(
            "pathSegments".to_string(),
            Value::Array(segments.iter().cloned().map(Value::String).collect()),
        );
        meta.insert("visibility".to_string(), Value::String(vis.clone()));
        if glob {
            meta.insert("glob".to_string(), Value::Bool(true));
        }
        if local != imported && !glob {
            meta.insert("rename".to_string(), Value::Bool(true));
        }
        let init = import_expr(
            from,
            local_id.clone(),
            imported_id,
            span,
            ctx.file(),
            empty_meta(),
        );
        out.push(var_decl(
            local_id,
            init,
            dynamic_type(span, ctx.file(), empty_meta()),
            false,
            span,
            ctx.file(),
            Value::Object(meta),
        ));
    }
    out
}

fn flatten_use_tree(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, String, String, bool)>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            flatten_use_tree(&p.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Name(n) => {
            if n.ident == "self" && !prefix.is_empty() {
                let local = prefix.last().cloned().unwrap_or_else(|| "self".to_string());
                out.push((prefix.clone(), local.clone(), local, false));
                return;
            }
            let mut segs = prefix.clone();
            segs.push(n.ident.to_string());
            out.push((segs, n.ident.to_string(), n.ident.to_string(), false));
        }
        UseTree::Rename(r) => {
            if r.ident == "self" && !prefix.is_empty() {
                let imported = prefix.last().cloned().unwrap_or_else(|| "self".to_string());
                out.push((prefix.clone(), r.rename.to_string(), imported, false));
                return;
            }
            let mut segs = prefix.clone();
            segs.push(r.ident.to_string());
            out.push((segs, r.rename.to_string(), r.ident.to_string(), false));
        }
        UseTree::Glob(_) => {
            out.push((prefix.clone(), "*".to_string(), "*".to_string(), true));
        }
        UseTree::Group(g) => {
            for item in &g.items {
                flatten_use_tree(item, prefix, out);
            }
        }
    }
}

fn map_mod_item(ctx: &mut Ctx, item_mod: &ItemMod) -> Value {
    let attrs = extract_attrs(&item_mod.attrs);
    let span = item_mod.span();
    let ident = item_mod.ident.to_string();
    let child_module_path = format!("{}::{}", ctx.module_path, ident);
    let id = identifier(&ident, item_mod.ident.span(), ctx.file(), empty_meta());
    let mut meta = attrs_meta(&attrs);
    meta.insert("isModule".to_string(), Value::Bool(true));
    meta.insert(
        "external".to_string(),
        Value::Bool(item_mod.content.is_none()),
    );
    meta.insert(
        "modulePath".to_string(),
        Value::String(child_module_path.clone()),
    );
    meta.insert(
        "visibility".to_string(),
        Value::String(vis_to_string(&item_mod.vis)),
    );

    let body = if let Some((_, inner_items)) = &item_mod.content {
        let old_module = ctx.module_path.clone();
        let old_dir = ctx.context_dir.clone();
        ctx.module_path = child_module_path.clone();
        ctx.context_dir = ctx.context_dir.join(&ident);
        let mut mapped = map_items(ctx, inner_items);
        mapped.insert(
            0,
            package_declaration(
                identifier(&child_module_path, span, ctx.file(), empty_meta()),
                span,
                ctx.file(),
                json!({ "kind": "module", "modulePath": child_module_path }),
            ),
        );
        ctx.module_path = old_module;
        ctx.context_dir = old_dir;
        mapped
    } else {
        // Resolve target file for metadata only; the file itself is parsed as its own CompileUnit.
        let resolved = match resolve_mod_file(&ctx.context_dir, &ident, attrs.path_attr.as_deref())
        {
            ModResolution::Found(p) => Some(p),
            ModResolution::Ambiguous(a, _) => Some(a),
            ModResolution::NotFound => None,
        };
        if let Some(p) = resolved {
            let abs = fs::canonicalize(&p).unwrap_or(p);
            meta.insert(
                "resolvedFile".to_string(),
                Value::String(abs.to_string_lossy().to_string()),
            );
        } else {
            ctx.warn(span, &format!("module `{}` file not found", ident));
        }
        Vec::new()
    };

    scoped_stmt(body, id, span, ctx.file(), Value::Object(meta))
}

fn map_item_fn(ctx: &mut Ctx, item_fn: &ItemFn) -> Value {
    let attrs = extract_attrs(&item_fn.attrs);
    let mut meta = attrs_meta(&attrs);
    let is_async_main = attrs.async_main;
    let vis = vis_to_string(&item_fn.vis);
    let (params, prelude, receiver, mut modifiers, generics, where_clause, return_type) =
        signature_parts(ctx, &item_fn.sig, &vis, is_async_main);
    if is_async_main {
        meta.insert("isAsync".to_string(), Value::Bool(true));
        meta.insert(
            "entrypointHint".to_string(),
            Value::String("async-main".to_string()),
        );
    }
    if item_fn.sig.ident == "main" {
        meta.insert("entrypointCandidate".to_string(), Value::Bool(true));
    }
    if let Some(r) = receiver {
        meta.insert("receiver".to_string(), r);
    }
    merge_signature_meta(&mut meta, generics);
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    meta.insert("visibility".to_string(), Value::String(vis));
    let span = item_fn.span();
    let body = map_block(ctx, &item_fn.block, true, prelude, span);
    if is_async_main && !modifiers.iter().any(|m| m == "async") {
        modifiers.push("async".to_string());
    }
    function_def(
        identifier(
            &item_fn.sig.ident.to_string(),
            item_fn.sig.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        params,
        return_type,
        body,
        modifiers,
        span,
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_struct(ctx: &mut Ctx, item_struct: &ItemStruct) -> Value {
    let attrs = extract_attrs(&item_struct.attrs);
    let mut meta = attrs_meta(&attrs);
    meta.insert("kind".to_string(), Value::String("struct".to_string()));
    meta.insert(
        "isTupleStruct".to_string(),
        Value::Bool(matches!(item_struct.fields, Fields::Unnamed(_))),
    );
    meta.insert(
        "isUnitStruct".to_string(),
        Value::Bool(matches!(item_struct.fields, Fields::Unit)),
    );
    meta.insert(
        "visibility".to_string(),
        Value::String(vis_to_string(&item_struct.vis)),
    );
    let where_clause = where_clause_to_string(&item_struct.generics);
    meta.insert(
        "generics".to_string(),
        generics_meta_value(&item_struct.generics, where_clause.clone()),
    );
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    let body = map_fields(ctx, &item_struct.fields);
    class_def(
        identifier(
            &item_struct.ident.to_string(),
            item_struct.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        body,
        Vec::new(),
        item_struct.span(),
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_fields(ctx: &mut Ctx, fields: &Fields) -> Vec<Value> {
    let mut out = Vec::new();
    match fields {
        Fields::Named(named) => {
            for field in &named.named {
                let attrs = extract_attrs(&field.attrs);
                let mut meta = attrs_meta(&attrs);
                meta.insert("field".to_string(), Value::Bool(true));
                meta.insert(
                    "visibility".to_string(),
                    Value::String(vis_to_string(&field.vis)),
                );
                let Some(ident) = &field.ident else { continue };
                out.push(var_decl(
                    identifier(&ident.to_string(), ident.span(), ctx.file(), empty_meta()),
                    Value::Null,
                    map_type(ctx, &field.ty),
                    false,
                    field.span(),
                    ctx.file(),
                    Value::Object(meta),
                ));
            }
        }
        Fields::Unnamed(unnamed) => {
            for (idx, field) in unnamed.unnamed.iter().enumerate() {
                let attrs = extract_attrs(&field.attrs);
                let mut meta = attrs_meta(&attrs);
                meta.insert("field".to_string(), Value::Bool(true));
                meta.insert("tupleField".to_string(), Value::Bool(true));
                meta.insert(
                    "visibility".to_string(),
                    Value::String(vis_to_string(&field.vis)),
                );
                out.push(var_decl(
                    identifier(&idx.to_string(), field.span(), ctx.file(), empty_meta()),
                    Value::Null,
                    map_type(ctx, &field.ty),
                    false,
                    field.span(),
                    ctx.file(),
                    Value::Object(meta),
                ));
            }
        }
        Fields::Unit => {}
    }
    out
}

fn map_enum(ctx: &mut Ctx, item_enum: &ItemEnum) -> Value {
    let attrs = extract_attrs(&item_enum.attrs);
    let mut meta = attrs_meta(&attrs);
    meta.insert("kind".to_string(), Value::String("enum".to_string()));
    meta.insert(
        "visibility".to_string(),
        Value::String(vis_to_string(&item_enum.vis)),
    );
    let where_clause = where_clause_to_string(&item_enum.generics);
    meta.insert(
        "generics".to_string(),
        generics_meta_value(&item_enum.generics, where_clause.clone()),
    );
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    let mut variants_meta = Vec::new();
    let mut body = Vec::new();
    for variant in &item_enum.variants {
        let v_attrs = extract_attrs(&variant.attrs);
        let v_kind = match &variant.fields {
            Fields::Named(_) => "struct",
            Fields::Unnamed(_) => "tuple",
            Fields::Unit => "unit",
        };
        let mut v_meta = attrs_meta(&v_attrs);
        v_meta.insert("enumVariant".to_string(), Value::Bool(true));
        v_meta.insert("variantKind".to_string(), Value::String(v_kind.to_string()));
        let fields_json: Vec<Value> = map_fields(ctx, &variant.fields);
        v_meta.insert(
            "variantFields".to_string(),
            Value::Array(fields_json.clone()),
        );
        let init = match &variant.fields {
            Fields::Named(_) => {
                let props: Vec<Value> = fields_json
                    .iter()
                    .map(|field| {
                        object_property(
                            field["id"].clone(),
                            field.clone(),
                            variant.span(),
                            ctx.file(),
                            empty_meta(),
                        )
                    })
                    .collect();
                Some(object_expr(
                    Value::Null,
                    props,
                    variant.span(),
                    ctx.file(),
                    empty_meta(),
                ))
            }
            Fields::Unnamed(_) => Some(tuple_expr(
                fields_json.clone(),
                variant.span(),
                ctx.file(),
                empty_meta(),
            )),
            Fields::Unit => None,
        };
        if let Some((_, disc)) = &variant.discriminant {
            v_meta.insert("discriminant".to_string(), map_expr(ctx, disc));
        }
        body.push(var_decl(
            identifier(
                &variant.ident.to_string(),
                variant.ident.span(),
                ctx.file(),
                empty_meta(),
            ),
            init.unwrap_or(Value::Null),
            dynamic_type(variant.span(), ctx.file(), empty_meta()),
            false,
            variant.span(),
            ctx.file(),
            Value::Object(v_meta),
        ));
        variants_meta.push(json!({
            "name": variant.ident.to_string(),
            "kind": v_kind,
            "fields": fields_json
        }));
    }
    meta.insert("variants".to_string(), Value::Array(variants_meta));
    class_def(
        identifier(
            &item_enum.ident.to_string(),
            item_enum.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        body,
        Vec::new(),
        item_enum.span(),
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_union(ctx: &mut Ctx, item_union: &syn::ItemUnion) -> Value {
    let attrs = extract_attrs(&item_union.attrs);
    let mut meta = attrs_meta(&attrs);
    meta.insert("kind".to_string(), Value::String("union".to_string()));
    meta.insert(
        "visibility".to_string(),
        Value::String(vis_to_string(&item_union.vis)),
    );
    let body = map_fields(ctx, &Fields::Named(item_union.fields.clone()));
    class_def(
        identifier(
            &item_union.ident.to_string(),
            item_union.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        body,
        Vec::new(),
        item_union.span(),
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_type_alias(ctx: &mut Ctx, item_type: &ItemType) -> Value {
    let attrs = extract_attrs(&item_type.attrs);
    let mut meta = attrs_meta(&attrs);
    meta.insert("isTypeAlias".to_string(), Value::Bool(true));
    meta.insert(
        "visibility".to_string(),
        Value::String(vis_to_string(&item_type.vis)),
    );
    let where_clause = where_clause_to_string(&item_type.generics);
    meta.insert(
        "generics".to_string(),
        generics_meta_value(&item_type.generics, where_clause.clone()),
    );
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    var_decl(
        identifier(
            &item_type.ident.to_string(),
            item_type.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        Value::Null,
        map_type(ctx, &item_type.ty),
        false,
        item_type.span(),
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_trait(ctx: &mut Ctx, item_trait: &ItemTrait) -> Value {
    let attrs = extract_attrs(&item_trait.attrs);
    let mut meta = attrs_meta(&attrs);
    meta.insert("kind".to_string(), Value::String("trait".to_string()));
    meta.insert(
        "isUnsafe".to_string(),
        Value::Bool(item_trait.unsafety.is_some()),
    );
    meta.insert(
        "isAuto".to_string(),
        Value::Bool(item_trait.auto_token.is_some()),
    );
    meta.insert(
        "visibility".to_string(),
        Value::String(vis_to_string(&item_trait.vis)),
    );
    let where_clause = where_clause_to_string(&item_trait.generics);
    meta.insert(
        "generics".to_string(),
        generics_meta_value(&item_trait.generics, where_clause.clone()),
    );
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    let mut supers = Vec::new();
    for bound in &item_trait.supertraits {
        if let Some(expr) = bound_to_expr(ctx, bound) {
            supers.push(expr);
        }
    }
    let mut body = Vec::new();
    for item in &item_trait.items {
        match item {
            TraitItem::Fn(trait_fn) => body.push(map_trait_fn(ctx, trait_fn)),
            TraitItem::Const(trait_const) => {
                let c_attrs = extract_attrs(&trait_const.attrs);
                let mut c_meta = attrs_meta(&c_attrs);
                c_meta.insert("assocConst".to_string(), Value::Bool(true));
                body.push(var_decl(
                    identifier(
                        &trait_const.ident.to_string(),
                        trait_const.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    trait_const
                        .default
                        .as_ref()
                        .map(|(_, e)| map_expr(ctx, e))
                        .unwrap_or(Value::Null),
                    map_type(ctx, &trait_const.ty),
                    false,
                    trait_const.span(),
                    ctx.file(),
                    Value::Object(c_meta),
                ));
            }
            TraitItem::Type(trait_type) => {
                let t_attrs = extract_attrs(&trait_type.attrs);
                let mut t_meta = attrs_meta(&t_attrs);
                t_meta.insert("assocType".to_string(), Value::Bool(true));
                body.push(var_decl(
                    identifier(
                        &trait_type.ident.to_string(),
                        trait_type.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    Value::Null,
                    dynamic_type(trait_type.span(), ctx.file(), empty_meta()),
                    false,
                    trait_type.span(),
                    ctx.file(),
                    Value::Object(t_meta),
                ));
            }
            TraitItem::Macro(m) => {
                body.push(noop(
                    m.span(),
                    ctx.file(),
                    json!({ "isMacro": true, "traitItemMacro": true }),
                ));
            }
            _ => body.push(noop(
                item.span(),
                ctx.file(),
                json!({ "unsupported": true }),
            )),
        }
    }
    class_def(
        identifier(
            &item_trait.ident.to_string(),
            item_trait.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        body,
        supers,
        item_trait.span(),
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_trait_fn(ctx: &mut Ctx, trait_fn: &TraitItemFn) -> Value {
    let attrs = extract_attrs(&trait_fn.attrs);
    let mut meta = attrs_meta(&attrs);
    let mut modifiers = Vec::new();
    let (params, prelude, receiver, modifiers_sig, generics, where_clause, return_type) =
        signature_parts(ctx, &trait_fn.sig, "", false);
    modifiers.extend(modifiers_sig);
    if let Some(r) = receiver {
        meta.insert("receiver".to_string(), r);
    }
    meta.insert("isMethod".to_string(), Value::Bool(true));
    meta.insert(
        "isTraitDecl".to_string(),
        Value::Bool(trait_fn.default.is_none()),
    );
    meta.insert(
        "hasDefaultBody".to_string(),
        Value::Bool(trait_fn.default.is_some()),
    );
    merge_signature_meta(&mut meta, generics);
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    let span = trait_fn.span();
    let body = if let Some(block) = &trait_fn.default {
        map_block(ctx, block, true, prelude, span)
    } else {
        scoped_stmt(Vec::new(), Value::Null, span, ctx.file(), empty_meta())
    };
    function_def(
        identifier(
            &trait_fn.sig.ident.to_string(),
            trait_fn.sig.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        params,
        return_type,
        body,
        modifiers,
        span,
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_impl(ctx: &mut Ctx, item_impl: &ItemImpl) -> Value {
    let attrs = extract_attrs(&item_impl.attrs);
    let mut meta = attrs_meta(&attrs);
    meta.insert("kind".to_string(), Value::String("impl".to_string()));
    meta.insert(
        "isUnsafe".to_string(),
        Value::Bool(item_impl.unsafety.is_some()),
    );
    let target_type = type_path_string(&item_impl.self_ty);
    let target_name = target_type
        .rsplit("::")
        .next()
        .unwrap_or("__impl__")
        .to_string();
    meta.insert("targetType".to_string(), Value::String(target_type.clone()));
    let where_clause = where_clause_to_string(&item_impl.generics);
    meta.insert(
        "generics".to_string(),
        generics_meta_value(&item_impl.generics, where_clause.clone()),
    );
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    let trait_path = item_impl.trait_.as_ref().map(|(bang, path, _)| {
        let mut s = String::new();
        if bang.is_some() {
            s.push('!');
        }
        s.push_str(&path_to_string(path));
        s
    });
    if let Some(tp) = &trait_path {
        meta.insert("traitPath".to_string(), Value::String(tp.clone()));
    }
    meta.insert(
        "negative".to_string(),
        Value::Bool(
            item_impl
                .trait_
                .as_ref()
                .map(|(bang, _, _)| bang.is_some())
                .unwrap_or(false),
        ),
    );
    let mut body = Vec::new();
    for item in &item_impl.items {
        match item {
            ImplItem::Fn(impl_fn) => body.push(map_impl_fn(
                ctx,
                impl_fn,
                &target_type,
                trait_path.as_deref(),
            )),
            ImplItem::Const(impl_const) => {
                let c_attrs = extract_attrs(&impl_const.attrs);
                let mut c_meta = attrs_meta(&c_attrs);
                c_meta.insert("assocConst".to_string(), Value::Bool(true));
                body.push(var_decl(
                    identifier(
                        &impl_const.ident.to_string(),
                        impl_const.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    map_expr(ctx, &impl_const.expr),
                    map_type(ctx, &impl_const.ty),
                    false,
                    impl_const.span(),
                    ctx.file(),
                    Value::Object(c_meta),
                ));
            }
            ImplItem::Type(impl_type) => {
                let t_attrs = extract_attrs(&impl_type.attrs);
                let mut t_meta = attrs_meta(&t_attrs);
                t_meta.insert("assocType".to_string(), Value::Bool(true));
                body.push(var_decl(
                    identifier(
                        &impl_type.ident.to_string(),
                        impl_type.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    Value::Null,
                    map_type(ctx, &impl_type.ty),
                    false,
                    impl_type.span(),
                    ctx.file(),
                    Value::Object(t_meta),
                ));
            }
            ImplItem::Macro(m) => body.push(noop(
                m.span(),
                ctx.file(),
                json!({ "isMacro": true, "implItemMacro": true }),
            )),
            _ => body.push(noop(
                item.span(),
                ctx.file(),
                json!({ "unsupported": true }),
            )),
        }
    }
    let supers = item_impl
        .trait_
        .as_ref()
        .and_then(|(_, path, _)| path_to_expr(ctx, path, item_impl.span()))
        .into_iter()
        .collect();
    let _ = target_name;
    ctx.counter += 1;
    let impl_seq = ctx.counter;
    let impl_id = format!(
        "__impl_{}_{}_{}",
        sanitize_impl_part(&target_type),
        sanitize_impl_part(trait_path.as_deref().unwrap_or("inherent")),
        impl_seq
    );
    class_def(
        identifier(&impl_id, item_impl.span(), ctx.file(), empty_meta()),
        body,
        supers,
        item_impl.span(),
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_impl_fn(
    ctx: &mut Ctx,
    impl_fn: &ImplItemFn,
    impl_type: &str,
    trait_path: Option<&str>,
) -> Value {
    let attrs = extract_attrs(&impl_fn.attrs);
    let mut meta = attrs_meta(&attrs);
    let vis = vis_to_string(&impl_fn.vis);
    let (params, prelude, receiver, mut modifiers, generics, where_clause, return_type) =
        signature_parts(ctx, &impl_fn.sig, &vis, false);
    if impl_fn.defaultness.is_some() {
        modifiers.push("default".to_string());
    }
    let is_method = receiver.is_some() || impl_fn.sig.receiver().is_some();
    meta.insert("isMethod".to_string(), Value::Bool(is_method));
    meta.insert("implType".to_string(), Value::String(impl_type.to_string()));
    if let Some(tp) = trait_path {
        meta.insert("traitPath".to_string(), Value::String(tp.to_string()));
    }
    if let Some(r) = receiver {
        meta.insert("receiver".to_string(), r);
    }
    merge_signature_meta(&mut meta, generics);
    if let Some(w) = where_clause {
        meta.insert("whereClause".to_string(), Value::String(w));
    }
    if !vis.is_empty() {
        meta.insert("visibility".to_string(), Value::String(vis));
    }
    let span = impl_fn.span();
    let body = map_block(ctx, &impl_fn.block, true, prelude, span);
    function_def(
        identifier(
            &impl_fn.sig.ident.to_string(),
            impl_fn.sig.ident.span(),
            ctx.file(),
            empty_meta(),
        ),
        params,
        return_type,
        body,
        modifiers,
        span,
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_foreign_mod(ctx: &mut Ctx, item_foreign: &syn::ItemForeignMod) -> Vec<Value> {
    let abi = item_foreign
        .abi
        .name
        .as_ref()
        .map(|n| n.value())
        .unwrap_or_default();
    let mut out = Vec::new();
    for item in &item_foreign.items {
        match item {
            syn::ForeignItem::Fn(foreign_fn) => {
                let attrs = extract_attrs(&foreign_fn.attrs);
                let mut meta = attrs_meta(&attrs);
                let vis = vis_to_string(&foreign_fn.vis);
                let (params, prelude, receiver, modifiers, generics, where_clause, return_type) =
                    signature_parts(ctx, &foreign_fn.sig, &vis, false);
                merge_signature_meta(&mut meta, generics);
                meta.insert("isExtern".to_string(), Value::Bool(true));
                meta.insert("abi".to_string(), Value::String(abi.clone()));
                meta.insert("isUnsafe".to_string(), Value::Bool(true));
                if let Some(w) = where_clause {
                    meta.insert("whereClause".to_string(), Value::String(w));
                }
                if let Some(r) = receiver {
                    meta.insert("receiver".to_string(), r);
                }
                let span = foreign_fn.span();
                let body = scoped_stmt(prelude, Value::Null, span, ctx.file(), empty_meta());
                out.push(function_def(
                    identifier(
                        &foreign_fn.sig.ident.to_string(),
                        foreign_fn.sig.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    params,
                    return_type,
                    body,
                    modifiers,
                    span,
                    ctx.file(),
                    Value::Object(meta),
                ));
            }
            syn::ForeignItem::Static(s) => {
                let attrs = extract_attrs(&s.attrs);
                let mut meta = attrs_meta(&attrs);
                meta.insert("isExtern".to_string(), Value::Bool(true));
                meta.insert("abi".to_string(), Value::String(abi.clone()));
                out.push(var_decl(
                    identifier(
                        &s.ident.to_string(),
                        s.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    Value::Null,
                    map_type(ctx, &s.ty),
                    false,
                    s.span(),
                    ctx.file(),
                    Value::Object(meta),
                ));
            }
            _ => out.push(noop(
                item.span(),
                ctx.file(),
                json!({ "foreignItem": true }),
            )),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Signatures & generics
// ---------------------------------------------------------------------------

#[allow(clippy::type_complexity)]
fn signature_parts(
    ctx: &mut Ctx,
    sig: &Signature,
    vis: &str,
    force_async: bool,
) -> (
    Vec<Value>,
    Vec<Value>,
    Option<Value>,
    Vec<String>,
    Value,
    Option<String>,
    Value,
) {
    let mut params = Vec::new();
    let mut prelude = Vec::new();
    let mut receiver_json: Option<Value> = None;
    let mut arg_idx = 0usize;

    for input in &sig.inputs {
        match input {
            FnArg::Receiver(r) => {
                let by_ref = r.reference.is_some();
                let mutability = r.mutability.is_some();
                let lifetime = r
                    .reference
                    .as_ref()
                    .and_then(|(_, lt)| lt.as_ref())
                    .map(|lt| lt.ident.to_string());
                let span = r.span();
                let self_type = map_type(ctx, &r.ty);
                receiver_json = Some(json!({
                    "byRef": by_ref,
                    "byValue": !by_ref,
                    "mutability": if mutability { "mut" } else { "" },
                    "lifetime": lifetime
                }));
                prelude.push(var_decl(
                    identifier("self", span, ctx.file(), empty_meta()),
                    this_expr(span, ctx.file(), empty_meta()),
                    self_type,
                    false,
                    span,
                    ctx.file(),
                    json!({ "isSelfParam": true, "byRef": by_ref, "mutability": if mutability { "mut" } else { "" } }),
                ));
            }
            FnArg::Typed(pat_type) => {
                let span = pat_type.span();
                let var_type = map_type(ctx, &pat_type.ty);
                let pattern_raw = pat_type.pat.to_token_stream().to_string();
                match &*pat_type.pat {
                    Pat::Ident(ident_pat) => {
                        let name = ident_pat.ident.to_string();
                        let mut meta = Map::new();
                        meta.insert(
                            "parameterKind".to_string(),
                            Value::String("positional".to_string()),
                        );
                        meta.insert("pattern".to_string(), Value::String(pattern_raw));
                        if ident_pat.by_ref.is_some() {
                            meta.insert("byRef".to_string(), Value::Bool(true));
                        }
                        if ident_pat.mutability.is_some() {
                            meta.insert("mutability".to_string(), Value::String("mut".to_string()));
                        }
                        params.push(var_decl(
                            identifier(&name, ident_pat.ident.span(), ctx.file(), empty_meta()),
                            Value::Null,
                            var_type,
                            true,
                            span,
                            ctx.file(),
                            Value::Object(meta),
                        ));
                    }
                    Pat::Type(inner) => {
                        // Pattern type ascription inside fn arg (rare); bind inner.
                        let inner_id = if let Pat::Ident(ip) = &*inner.pat {
                            ip.ident.to_string()
                        } else {
                            let synthetic = ctx.tmp("__arg");
                            let bindings = collect_pattern_bindings(
                                ctx,
                                &inner.pat,
                                &identifier(&synthetic, span, ctx.file(), empty_meta()),
                                span,
                            );
                            prelude.extend(bindings);
                            synthetic
                        };
                        params.push(var_decl(
                            identifier(&inner_id, span, ctx.file(), empty_meta()),
                            Value::Null,
                            map_type(ctx, &inner.ty),
                            true,
                            span,
                            ctx.file(),
                            json!({ "parameterKind": "positional", "pattern": pattern_raw }),
                        ));
                    }
                    _ => {
                        let synthetic = ctx.tmp("__arg");
                        let synth_id = identifier(&synthetic, span, ctx.file(), empty_meta());
                        let bindings =
                            collect_pattern_bindings(ctx, &pat_type.pat, &synth_id, span);
                        prelude.extend(bindings);
                        params.push(var_decl(
                            synth_id,
                            Value::Null,
                            var_type,
                            true,
                            span,
                            ctx.file(),
                            json!({ "parameterKind": "positional", "pattern": pattern_raw }),
                        ));
                    }
                }
                arg_idx += 1;
                let _ = arg_idx;
            }
        }
    }
    if let Some(variadic) = &sig.variadic {
        let span = variadic.span();
        params.push(var_decl(
            identifier("__variadic", span, ctx.file(), empty_meta()),
            Value::Null,
            dynamic_type(span, ctx.file(), empty_meta()),
            true,
            span,
            ctx.file(),
            json!({ "variadic": true }),
        ));
    }

    let return_type = match &sig.output {
        ReturnType::Default => void_type(sig.span(), ctx.file(), empty_meta()),
        ReturnType::Type(_, ty) => map_type(ctx, ty),
    };

    let mut modifiers = Vec::new();
    if !vis.is_empty() {
        modifiers.push(vis.to_string());
    }
    if sig.asyncness.is_some() || force_async {
        modifiers.push("async".to_string());
    }
    if sig.unsafety.is_some() {
        modifiers.push("unsafe".to_string());
    }
    if sig.constness.is_some() {
        modifiers.push("const".to_string());
    }
    if let Some(abi) = &sig.abi {
        let abi_name = abi.name.as_ref().map(|s| s.value()).unwrap_or_default();
        if abi_name.is_empty() {
            modifiers.push("extern".to_string());
        } else {
            modifiers.push(format!("extern \"{}\"", abi_name));
        }
    }

    let where_clause = where_clause_to_string(&sig.generics);
    let generics_meta = generics_meta_value(&sig.generics, where_clause.clone());
    let mut signature_meta = Map::new();
    signature_meta.insert(
        "isAsync".to_string(),
        Value::Bool(sig.asyncness.is_some() || force_async),
    );
    signature_meta.insert("isUnsafe".to_string(), Value::Bool(sig.unsafety.is_some()));
    signature_meta.insert("isConst".to_string(), Value::Bool(sig.constness.is_some()));
    if let Some(abi) = &sig.abi {
        signature_meta.insert(
            "abi".to_string(),
            Value::String(abi.name.as_ref().map(|s| s.value()).unwrap_or_default()),
        );
    }
    signature_meta.insert("generics".to_string(), generics_meta.clone());
    if let Some(tp) = generics_meta.get("typeParams") {
        signature_meta.insert("typeParams".to_string(), tp.clone());
    }
    (
        params,
        prelude,
        receiver_json,
        modifiers,
        Value::Object(signature_meta),
        where_clause,
        return_type,
    )
}

fn merge_signature_meta(meta: &mut Map<String, Value>, signature_meta: Value) {
    if let Value::Object(fields) = signature_meta {
        for (key, value) in fields {
            meta.insert(key, value);
        }
    }
    if !meta.contains_key("visibility") {
        meta.insert("visibility".to_string(), Value::String(String::new()));
    }
    if !meta.contains_key("isAsync") {
        meta.insert("isAsync".to_string(), Value::Bool(false));
    }
    if !meta.contains_key("isUnsafe") {
        meta.insert("isUnsafe".to_string(), Value::Bool(false));
    }
    if !meta.contains_key("isConst") {
        meta.insert("isConst".to_string(), Value::Bool(false));
    }
}

fn generics_meta_value(generics: &syn::Generics, where_clause: Option<String>) -> Value {
    let mut type_params: Vec<Value> = Vec::new();
    let mut lifetime_params: Vec<String> = Vec::new();
    for param in &generics.params {
        match param {
            syn::GenericParam::Type(t) => {
                let mut p = Map::new();
                p.insert("name".to_string(), Value::String(t.ident.to_string()));
                let bounds: Vec<Value> = t
                    .bounds
                    .iter()
                    .map(|b| {
                        Value::String(truncate_text(
                            &b.to_token_stream().to_string(),
                            MAX_RAW_TOKENS,
                        ))
                    })
                    .collect();
                if !bounds.is_empty() {
                    p.insert("bounds".to_string(), Value::Array(bounds));
                }
                if let Some(default) = &t.default {
                    p.insert(
                        "default".to_string(),
                        Value::String(truncate_text(
                            &default.to_token_stream().to_string(),
                            MAX_RAW_TOKENS,
                        )),
                    );
                }
                type_params.push(Value::Object(p));
            }
            syn::GenericParam::Const(c) => {
                let mut p = Map::new();
                p.insert("name".to_string(), Value::String(c.ident.to_string()));
                p.insert("isConst".to_string(), Value::Bool(true));
                type_params.push(Value::Object(p));
            }
            syn::GenericParam::Lifetime(l) => {
                let name = format!("'{}", l.lifetime.ident);
                lifetime_params.push(name.clone());
                let mut p = Map::new();
                p.insert("name".to_string(), Value::String(name));
                p.insert("isLifetime".to_string(), Value::Bool(true));
                type_params.push(Value::Object(p));
            }
        }
    }
    let mut out = Map::new();
    out.insert("typeParams".to_string(), Value::Array(type_params));
    if let Some(w) = where_clause {
        out.insert("whereClause".to_string(), Value::String(w));
    }
    if !lifetime_params.is_empty() {
        out.insert(
            "lifetimeParams".to_string(),
            Value::Array(lifetime_params.into_iter().map(Value::String).collect()),
        );
    }
    Value::Object(out)
}

fn where_clause_to_string(generics: &syn::Generics) -> Option<String> {
    generics
        .where_clause
        .as_ref()
        .map(|w| truncate_text(&w.to_token_stream().to_string(), MAX_RAW_TOKENS))
}

fn bound_to_expr(ctx: &mut Ctx, bound: &TypeParamBound) -> Option<Value> {
    match bound {
        TypeParamBound::Trait(t) => path_to_expr(ctx, &t.path, t.span()),
        TypeParamBound::Lifetime(lt) => Some(identifier(
            &format!("'{}", lt.ident),
            lt.span(),
            ctx.file(),
            json!({ "isLifetime": true }),
        )),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Statements & blocks
// ---------------------------------------------------------------------------

fn map_block(
    ctx: &mut Ctx,
    block: &Block,
    as_fn_body: bool,
    prelude: Vec<Value>,
    span: Span,
) -> Value {
    let mut body = prelude;
    let stmts = &block.stmts;
    for (idx, stmt) in stmts.iter().enumerate() {
        let is_last = idx + 1 == stmts.len();
        match stmt {
            Stmt::Expr(expr, None) if is_last => {
                let mapped = map_expr(ctx, expr);
                if as_fn_body {
                    if mapped.get("type").and_then(|t| t.as_str()) == Some("ReturnStatement")
                        || mapped.get("type").and_then(|t| t.as_str()) == Some("ThrowStatement")
                    {
                        body.push(mapped);
                    } else if is_statement_like(&mapped) {
                        body.push(mapped);
                        body.push(return_stmt(
                            identifier("_", expr.span(), ctx.file(), empty_meta()),
                            expr.span(),
                            ctx.file(),
                            json!({ "synthetic": true }),
                        ));
                    } else {
                        body.push(return_stmt(mapped, expr.span(), ctx.file(), empty_meta()));
                    }
                } else if is_statement_like(&mapped) {
                    body.push(mapped);
                } else {
                    body.push(expression_stmt(
                        mapped,
                        expr.span(),
                        ctx.file(),
                        empty_meta(),
                    ));
                }
            }
            Stmt::Expr(expr, _has_semi) => {
                let mapped = map_expr(ctx, expr);
                if is_statement_like(&mapped) {
                    body.push(mapped);
                } else {
                    body.push(expression_stmt(
                        mapped,
                        expr.span(),
                        ctx.file(),
                        empty_meta(),
                    ));
                }
            }
            other => {
                let mut mapped = map_stmt(ctx, other);
                body.append(&mut mapped);
            }
        }
    }
    scoped_stmt(body, Value::Null, span, ctx.file(), empty_meta())
}

fn map_block_sequence(ctx: &mut Ctx, block: &Block, extra_meta: Value) -> Value {
    let mut exprs = Vec::new();
    for (idx, stmt) in block.stmts.iter().enumerate() {
        let is_last = idx + 1 == block.stmts.len();
        match stmt {
            Stmt::Expr(expr, None) if is_last => {
                exprs.push(map_expr(ctx, expr));
            }
            other => {
                let mut mapped = map_stmt(ctx, other);
                exprs.append(&mut mapped);
            }
        }
    }
    if exprs.is_empty() {
        return noop(block.span(), ctx.file(), extra_meta);
    }
    sequence(exprs, block.span(), ctx.file(), extra_meta)
}

fn build_let_else_guard(
    ctx: &mut Ctx,
    pat: &Pat,
    tmp_name: &str,
    span: Span,
    pattern_raw: &str,
    else_expr: &Expr,
) -> Value {
    let mut test = pattern_test_expr(ctx, pat, tmp_name, span);
    if test.is_null() {
        // Irrefutable / wildcard pattern: the else branch is syntactically
        // present but can never be taken at runtime.
        test = bool_literal(true, span, ctx.file(), empty_meta());
    }
    let else_mapped = map_expr(ctx, else_expr);
    let else_body = if else_mapped.get("type").and_then(|t| t.as_str()) == Some("ScopedStatement") {
        else_mapped
    } else if is_statement_like(&else_mapped) {
        scoped_stmt(
            vec![else_mapped],
            Value::Null,
            span,
            ctx.file(),
            empty_meta(),
        )
    } else {
        scoped_stmt(
            vec![expression_stmt(else_mapped, span, ctx.file(), empty_meta())],
            Value::Null,
            span,
            ctx.file(),
            empty_meta(),
        )
    };
    let mut if_meta = Map::new();
    if_meta.insert("isLetElse".to_string(), Value::Bool(true));
    if_meta.insert(
        "pattern".to_string(),
        Value::String(pattern_raw.to_string()),
    );
    if matches!(pat, Pat::Ident(_)) {
        if_meta.insert("isLetElseSimple".to_string(), Value::Bool(true));
    }
    if_meta.insert("tmpName".to_string(), Value::String(tmp_name.to_string()));
    // let-else semantics: run else branch when the pattern does NOT match.
    if_stmt(
        test,
        noop(span, ctx.file(), empty_meta()),
        else_body,
        span,
        ctx.file(),
        Value::Object(if_meta),
    )
}

fn map_stmt(ctx: &mut Ctx, stmt: &Stmt) -> Vec<Value> {
    match stmt {
        Stmt::Local(local) => {
            let attrs = extract_attrs(&local.attrs);
            let mut out = Vec::new();
            let span = local.span();
            let (pat, type_hint) = match &local.pat {
                Pat::Type(pt) => (&*pt.pat, Some(map_type(ctx, &pt.ty))),
                other => (other, None),
            };
            let pattern_raw = local.pat.to_token_stream().to_string();

            match (local.init.as_ref(), pat) {
                (None, Pat::Wild(_)) => {}
                (None, Pat::Ident(ip)) => {
                    let mut meta = attrs_meta(&attrs);
                    meta.insert("isLet".to_string(), Value::Bool(true));
                    meta.insert(
                        "mutability".to_string(),
                        Value::String(if ip.mutability.is_some() { "mut" } else { "" }.to_string()),
                    );
                    meta.insert("pattern".to_string(), Value::String(pattern_raw));
                    out.push(var_decl(
                        identifier(
                            &ip.ident.to_string(),
                            ip.ident.span(),
                            ctx.file(),
                            empty_meta(),
                        ),
                        Value::Null,
                        type_hint
                            .clone()
                            .unwrap_or_else(|| dynamic_type(span, ctx.file(), empty_meta())),
                        false,
                        span,
                        ctx.file(),
                        Value::Object(meta),
                    ));
                }
                (None, _) => {
                    // `let` pattern without initializer: synthesize temporary and bind.
                    let tmp_name = ctx.tmp("__let");
                    let tmp_id = identifier(&tmp_name, span, ctx.file(), empty_meta());
                    out.push(var_decl(
                        tmp_id.clone(),
                        Value::Null,
                        type_hint
                            .clone()
                            .unwrap_or_else(|| dynamic_type(span, ctx.file(), empty_meta())),
                        false,
                        span,
                        ctx.file(),
                        json!({ "isLet": true, "pattern": pattern_raw }),
                    ));
                    out.extend(collect_pattern_bindings(ctx, pat, &tmp_id, span));
                }
                (Some(init), Pat::Wild(_)) => {
                    // `let _ = expr;` still evaluates expr (important for sinks).
                    let expr_val = map_expr(ctx, &init.expr);
                    let mut meta = attrs_meta(&attrs);
                    meta.insert("isLetWild".to_string(), Value::Bool(true));
                    if is_statement_like(&expr_val) {
                        out.push(expr_val);
                    } else {
                        out.push(expression_stmt(
                            expr_val,
                            span,
                            ctx.file(),
                            Value::Object(meta),
                        ));
                    }
                }
                (Some(init), Pat::Ident(ip)) => {
                    let expr_val = map_expr(ctx, &init.expr);
                    let mut meta = attrs_meta(&attrs);
                    meta.insert("isLet".to_string(), Value::Bool(true));
                    meta.insert(
                        "mutability".to_string(),
                        Value::String(if ip.mutability.is_some() { "mut" } else { "" }.to_string()),
                    );
                    meta.insert("pattern".to_string(), Value::String(pattern_raw.clone()));
                    if ip.by_ref.is_some() {
                        meta.insert("byRef".to_string(), Value::Bool(true));
                    }
                    let ident_node = identifier(
                        &ip.ident.to_string(),
                        ip.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    );
                    out.push(var_decl(
                        ident_node.clone(),
                        expr_val,
                        type_hint
                            .clone()
                            .unwrap_or_else(|| dynamic_type(span, ctx.file(), empty_meta())),
                        false,
                        span,
                        ctx.file(),
                        Value::Object(meta),
                    ));
                    if let Some((_, subpat)) = &ip.subpat {
                        out.extend(collect_pattern_bindings(ctx, subpat, &ident_node, span));
                    }
                    if let Some((_, else_expr)) = &init.diverge {
                        out.push(build_let_else_guard(
                            ctx,
                            pat,
                            &ip.ident.to_string(),
                            span,
                            &pattern_raw,
                            else_expr,
                        ));
                    }
                }
                (Some(init), pat) => {
                    // Complex destructuring pattern: tmp = expr; bind each identifier from tmp.
                    let expr_val = map_expr(ctx, &init.expr);
                    let tmp_name = ctx.tmp("__let");
                    let tmp_id = identifier(&tmp_name, span, ctx.file(), empty_meta());
                    let mut tmp_meta = attrs_meta(&attrs);
                    tmp_meta.insert("isLet".to_string(), Value::Bool(true));
                    tmp_meta.insert("pattern".to_string(), Value::String(pattern_raw.clone()));
                    tmp_meta.insert("isDesugar".to_string(), Value::Bool(true));
                    out.push(var_decl(
                        tmp_id.clone(),
                        expr_val,
                        type_hint
                            .clone()
                            .unwrap_or_else(|| dynamic_type(span, ctx.file(), empty_meta())),
                        false,
                        span,
                        ctx.file(),
                        Value::Object(tmp_meta),
                    ));
                    let bindings = collect_pattern_bindings(ctx, pat, &tmp_id, span);
                    out.extend(bindings);
                    if let Some(LocalInit {
                        diverge: Some((_, else_expr)),
                        ..
                    }) = &local.init
                    {
                        out.push(build_let_else_guard(
                            ctx,
                            pat,
                            &tmp_name,
                            span,
                            &pattern_raw,
                            else_expr,
                        ));
                    }
                }
            }
            out
        }
        Stmt::Item(item) => map_item(ctx, item),
        Stmt::Macro(stmt_macro) => {
            let span = stmt_macro.span();
            let attrs = extract_attrs(&stmt_macro.attrs);
            let mut mapped = map_macro(ctx, &stmt_macro.mac, span);
            mapped = merge_meta(mapped, attrs_meta(&attrs));
            if is_statement_like(&mapped) {
                vec![mapped]
            } else {
                vec![expression_stmt(mapped, span, ctx.file(), empty_meta())]
            }
        }
        Stmt::Expr(expr, _) => {
            let mapped = map_expr(ctx, expr);
            if is_statement_like(&mapped) {
                vec![mapped]
            } else {
                vec![expression_stmt(
                    mapped,
                    expr.span(),
                    ctx.file(),
                    empty_meta(),
                )]
            }
        }
    }
}

fn is_statement_like(v: &Value) -> bool {
    matches!(
        v.get("type").and_then(|t| t.as_str()),
        Some(
            "IfStatement"
                | "SwitchStatement"
                | "WhileStatement"
                | "ForStatement"
                | "RangeStatement"
                | "LabeledStatement"
                | "ReturnStatement"
                | "BreakStatement"
                | "ContinueStatement"
                | "ThrowStatement"
                | "ScopedStatement"
                | "TryStatement"
                | "ExpressionStatement"
                | "Noop"
                | "FunctionDefinition"
                | "ClassDefinition"
                | "VariableDeclaration"
        )
    )
}

// ---------------------------------------------------------------------------
// Patterns
// ---------------------------------------------------------------------------

fn collect_pattern_bindings(
    ctx: &mut Ctx,
    pat: &Pat,
    value_expr: &Value,
    span: Span,
) -> Vec<Value> {
    let mut out = Vec::new();
    let pattern_raw = truncate_text(&pat.to_token_stream().to_string(), MAX_RAW_TOKENS);
    collect_pattern_bindings_inner(ctx, pat, value_expr, span, &pattern_raw, &mut out);
    out
}

fn collect_pattern_bindings_inner(
    ctx: &mut Ctx,
    pat: &Pat,
    value_expr: &Value,
    span: Span,
    pattern_raw: &str,
    out: &mut Vec<Value>,
) {
    match pat {
        Pat::Ident(PatIdent {
            by_ref,
            mutability,
            ident,
            subpat,
            ..
        }) => {
            let name = ident.to_string();
            if name != "_" {
                let mut meta = Map::new();
                meta.insert("isPatternBinding".to_string(), Value::Bool(true));
                meta.insert(
                    "pattern".to_string(),
                    Value::String(pattern_raw.to_string()),
                );
                if by_ref.is_some() {
                    meta.insert("byRef".to_string(), Value::Bool(true));
                }
                if mutability.is_some() {
                    meta.insert("mutability".to_string(), Value::String("mut".to_string()));
                }
                out.push(var_decl(
                    identifier(&name, ident.span(), ctx.file(), empty_meta()),
                    value_expr.clone(),
                    dynamic_type(span, ctx.file(), empty_meta()),
                    false,
                    pat.span(),
                    ctx.file(),
                    Value::Object(meta),
                ));
            }
            if let Some((_, inner)) = subpat {
                collect_pattern_bindings_inner(ctx, inner, value_expr, span, pattern_raw, out);
            }
        }
        Pat::Type(pt) => {
            collect_pattern_bindings_inner(ctx, &pt.pat, value_expr, span, pattern_raw, out);
        }
        Pat::Tuple(tuple) => {
            let single = tuple.elems.len() == 1;
            for (idx, elem) in tuple.elems.iter().enumerate() {
                let val = if single {
                    value_expr.clone()
                } else {
                    tuple_field_access(ctx, value_expr.clone(), idx, span)
                };
                collect_pattern_bindings_inner(ctx, elem, &val, span, pattern_raw, out);
            }
        }
        Pat::TupleStruct(ts) => {
            let single = ts.elems.len() == 1;
            for (idx, elem) in ts.elems.iter().enumerate() {
                let val = if single {
                    value_expr.clone()
                } else {
                    tuple_field_access(ctx, value_expr.clone(), idx, span)
                };
                collect_pattern_bindings_inner(ctx, elem, &val, span, pattern_raw, out);
            }
        }
        Pat::Struct(ps) => {
            for field in &ps.fields {
                let field_pat: &Pat = &field.pat;
                let val = match &field.member {
                    Member::Named(ident) => member_access(
                        value_expr.clone(),
                        identifier(&ident.to_string(), ident.span(), ctx.file(), empty_meta()),
                        false,
                        field_pat.span(),
                        ctx.file(),
                        json!({ "field": ident.to_string() }),
                    ),
                    Member::Unnamed(index) => tuple_field_access(
                        ctx,
                        value_expr.clone(),
                        index.index as usize,
                        field_pat.span(),
                    ),
                };
                collect_pattern_bindings_inner(ctx, field_pat, &val, span, pattern_raw, out);
            }
        }
        Pat::Slice(slice) => {
            for (idx, elem) in slice.elems.iter().enumerate() {
                let val = tuple_field_access(ctx, value_expr.clone(), idx, span);
                collect_pattern_bindings_inner(ctx, elem, &val, span, pattern_raw, out);
            }
        }
        Pat::Reference(r) => {
            collect_pattern_bindings_inner(ctx, &r.pat, value_expr, span, pattern_raw, out);
        }
        Pat::Paren(p) => {
            collect_pattern_bindings_inner(ctx, &p.pat, value_expr, span, pattern_raw, out);
        }
        Pat::Or(o) => {
            if let Some(first) = o.cases.first() {
                collect_pattern_bindings_inner(ctx, first, value_expr, span, pattern_raw, out);
            }
        }
        _ => {}
    }
}

fn tuple_field_access(ctx: &mut Ctx, object: Value, idx: usize, span: Span) -> Value {
    member_access(
        object,
        number_literal(idx as i64, span, ctx.file(), json!({ "tupleIndex": true })),
        true,
        span,
        ctx.file(),
        json!({ "tupleIndex": true }),
    )
}

fn pattern_placeholder(ctx: &mut Ctx, pat: &Pat, span: Span) -> Value {
    identifier(
        &format!(
            "<pattern:{}>",
            truncate_text(&pat.to_token_stream().to_string(), 200)
        ),
        span,
        ctx.file(),
        json!({ "patternPlaceholder": true }),
    )
}

fn pattern_test_expr(ctx: &mut Ctx, pat: &Pat, tmp_name: &str, span: Span) -> Value {
    match pat {
        Pat::Wild(_) => Value::Null,
        Pat::Ident(ip) => {
            let name = ip.ident.to_string();
            let starts_upper = name
                .chars()
                .next()
                .map(|c| c.is_uppercase())
                .unwrap_or(false);
            if starts_upper && ip.subpat.is_none() {
                identifier(&name, ip.ident.span(), ctx.file(), empty_meta())
            } else {
                Value::Null
            }
        }
        Pat::Lit(lit) => map_lit(ctx, &lit.lit, span),
        Pat::Path(p) => path_to_expr(ctx, &p.path, p.span()).unwrap_or(Value::Null),
        Pat::Range(range) => {
            let start = range
                .start
                .as_ref()
                .map(|e| map_expr(ctx, e))
                .unwrap_or_else(|| noop(span, ctx.file(), empty_meta()));
            let end = range
                .end
                .as_ref()
                .map(|e| map_expr(ctx, e))
                .unwrap_or_else(|| noop(span, ctx.file(), empty_meta()));
            let limits = range.limits.to_token_stream().to_string();
            let _ = limits;
            binary(
                "in",
                start,
                end,
                span,
                ctx.file(),
                json!({ "isRangePattern": true }),
            )
        }
        _ => {
            let tmp_id = identifier(tmp_name, span, ctx.file(), empty_meta());
            call_expr(
                identifier("__rust_pattern_match", span, ctx.file(), empty_meta()),
                vec![tmp_id, pattern_placeholder(ctx, pat, span)],
                span,
                ctx.file(),
                json!({ "isPatternMatch": true }),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

fn map_expr(ctx: &mut Ctx, expr: &Expr) -> Value {
    let span = expr.span();
    match expr {
        Expr::Array(arr) => {
            let mut props = Vec::new();
            for (idx, elem) in arr.elems.iter().enumerate() {
                let value = map_expr(ctx, elem);
                let key = number_literal(idx as i64, elem.span(), ctx.file(), empty_meta());
                props.push(object_property(
                    key,
                    value,
                    elem.span(),
                    ctx.file(),
                    empty_meta(),
                ));
            }
            object_expr(
                Value::Null,
                props,
                span,
                ctx.file(),
                json!({ "isArray": true, "rustKind": "array_literal" }),
            )
        }
        Expr::Assign(assign) => {
            let left = map_expr(ctx, &assign.left);
            let right = map_expr(ctx, &assign.right);
            assignment(left, right, "=", span, ctx.file(), empty_meta())
        }
        Expr::Async(async_expr) => {
            map_block_sequence(ctx, &async_expr.block, json!({ "isAsync": true }))
        }
        Expr::Await(await_expr) => {
            let inner = map_expr(ctx, &await_expr.base);
            call_expr(
                identifier("__rust_await", span, ctx.file(), empty_meta()),
                vec![inner],
                span,
                ctx.file(),
                json!({ "isAwait": true }),
            )
        }
        Expr::Binary(binary_expr) => {
            let operator = binop_to_str(&binary_expr.op);
            let left = map_expr(ctx, &binary_expr.left);
            let right = map_expr(ctx, &binary_expr.right);
            if is_assign_op(operator) {
                assignment(
                    left,
                    right,
                    operator,
                    span,
                    ctx.file(),
                    json!({ "rawOperator": operator }),
                )
            } else {
                binary(operator, left, right, span, ctx.file(), empty_meta())
            }
        }
        Expr::Block(block_expr) => {
            // Statement-like block used as expression: preserve as Sequence so values survive.
            map_block_sequence(ctx, &block_expr.block, json!({ "block": true }))
        }
        Expr::Break(b) => {
            let label_ident = b
                .label
                .as_ref()
                .map(|l| identifier(&l.ident.to_string(), l.span(), ctx.file(), empty_meta()))
                .unwrap_or(Value::Null);
            let label_name = b.label.as_ref().map(|l| l.ident.to_string());
            if let Some(break_expr) = &b.expr {
                let mapped = map_expr(ctx, break_expr);
                if let Some(result_name) = ctx.find_loop_result(label_name.as_deref()) {
                    let result_id = identifier(&result_name, span, ctx.file(), empty_meta());
                    let assign = assignment(
                        result_id,
                        mapped,
                        "=",
                        span,
                        ctx.file(),
                        json!({ "isLoopBreakValue": true }),
                    );
                    let br = break_stmt(
                        label_ident,
                        span,
                        ctx.file(),
                        json!({ "hasValue": true, "isLoopBreakValue": true }),
                    );
                    return sequence(
                        vec![assign, br],
                        span,
                        ctx.file(),
                        json!({ "isLoopBreak": true }),
                    );
                }
                return break_stmt(
                    label_ident,
                    span,
                    ctx.file(),
                    json!({ "hasValue": true, "breakValue": mapped }),
                );
            }
            break_stmt(label_ident, span, ctx.file(), json!({ "hasValue": false }))
        }
        Expr::Call(call) => {
            let callee = map_expr(ctx, &call.func);
            let mut args = Vec::new();
            for arg in &call.args {
                args.push(map_expr(ctx, arg));
            }
            let mut meta = Map::new();
            if let Some(rust_path) = expr_path_string(&call.func) {
                let is_path_call = rust_path.contains("::");
                meta.insert("rustPath".to_string(), Value::String(rust_path));
                if is_path_call {
                    meta.insert("isPathCall".to_string(), Value::Bool(true));
                }
            }
            extract_call_generic_args(ctx, &call.func, &mut meta);
            call_expr(callee, args, span, ctx.file(), Value::Object(meta))
        }
        Expr::Cast(cast) => cast_expr(
            map_expr(ctx, &cast.expr),
            map_type(ctx, &cast.ty),
            span,
            ctx.file(),
            empty_meta(),
        ),
        Expr::Closure(closure) => map_closure(ctx, closure),
        Expr::Const(const_block) => {
            map_block_sequence(ctx, &const_block.block, json!({ "isConst": true }))
        }
        Expr::Continue(c) => {
            let label = c
                .label
                .as_ref()
                .map(|l| identifier(&l.ident.to_string(), l.span(), ctx.file(), empty_meta()))
                .unwrap_or(Value::Null);
            continue_stmt(label, span, ctx.file(), empty_meta())
        }
        Expr::Field(field) => {
            let object = map_expr(ctx, &field.base);
            let (property, computed, meta) = match &field.member {
                Member::Named(ident) => (
                    identifier(&ident.to_string(), ident.span(), ctx.file(), empty_meta()),
                    false,
                    json!({ "field": ident.to_string() }),
                ),
                Member::Unnamed(index) => (
                    number_literal(
                        index.index as i64,
                        index.span(),
                        ctx.file(),
                        json!({ "tupleIndex": true }),
                    ),
                    true,
                    json!({ "tupleIndex": true }),
                ),
            };
            member_access(object, property, computed, span, ctx.file(), meta)
        }
        Expr::ForLoop(for_loop) => map_for_loop(ctx, for_loop),
        Expr::Group(group) => map_expr(ctx, &group.expr),
        Expr::If(if_expr) => map_if(ctx, if_expr),
        Expr::Index(index) => {
            let object = map_expr(ctx, &index.expr);
            let property = if let Expr::Range(range) = &*index.index {
                map_range_slice(ctx, range)
            } else {
                map_expr(ctx, &index.index)
            };
            member_access(
                object,
                property,
                true,
                span,
                ctx.file(),
                json!({ "isIndex": true }),
            )
        }
        Expr::Infer(_) => identifier("_", span, ctx.file(), json!({ "isInfer": true })),
        Expr::Let(expr_let) => map_expr_let(ctx, expr_let),
        Expr::Lit(lit) => map_lit(ctx, &lit.lit, span),
        Expr::Loop(loop_expr) => {
            let label_name = loop_expr.label.as_ref().map(|l| l.name.ident.to_string());
            let result_name = ctx.tmp("__loop_result");
            let result_id = identifier(&result_name, span, ctx.file(), empty_meta());
            ctx.loop_results.push(LoopResultCtx {
                result_name: result_name.clone(),
                label: label_name.clone(),
            });
            let body = map_block(ctx, &loop_expr.body, false, Vec::new(), loop_expr.span());
            ctx.loop_results.pop();
            let test = bool_literal(true, span, ctx.file(), empty_meta());
            let mut meta = Map::new();
            meta.insert("isLoop".to_string(), Value::Bool(true));
            if let Some(label) = &label_name {
                meta.insert("label".to_string(), Value::String(label.clone()));
            }
            let stmt = while_stmt(test, body, span, ctx.file(), Value::Object(meta));
            let loop_node = if let Some(label) = &loop_expr.label {
                labeled_stmt(
                    identifier(
                        &label.name.ident.to_string(),
                        label.name.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    stmt,
                    span,
                    ctx.file(),
                    empty_meta(),
                )
            } else {
                stmt
            };
            sequence(
                vec![
                    var_decl(
                        result_id.clone(),
                        Value::Null,
                        dynamic_type(span, ctx.file(), empty_meta()),
                        false,
                        span,
                        ctx.file(),
                        json!({ "isLoopResult": true }),
                    ),
                    loop_node,
                    result_id,
                ],
                span,
                ctx.file(),
                json!({ "isLoopDesugar": true, "loopResult": result_name }),
            )
        }
        Expr::Macro(expr_macro) => map_macro(ctx, &expr_macro.mac, span),
        Expr::Match(match_expr) => map_match(ctx, match_expr),
        Expr::MethodCall(method_call) => map_method_call(ctx, method_call),
        Expr::Paren(paren) => map_expr(ctx, &paren.expr),
        Expr::Path(path_expr) => path_to_expr(ctx, &path_expr.path, span).unwrap_or_else(|| {
            noop(
                span,
                ctx.file(),
                json!({ "unsupported": true, "rustKind": "empty_path" }),
            )
        }),
        Expr::Range(range) => map_range(ctx, range),
        Expr::RawAddr(raw) => reference_expr(
            map_expr(ctx, &raw.expr),
            span,
            ctx.file(),
            json!({ "raw": true, "mutability": if matches!(raw.mutability, syn::PointerMutability::Mut(_)) { "mut" } else { "const" } }),
        ),
        Expr::Reference(reference) => reference_expr(
            map_expr(ctx, &reference.expr),
            span,
            ctx.file(),
            json!({
                "mutability": if reference.mutability.is_some() { "mut" } else { "" }
            }),
        ),
        Expr::Repeat(repeat) => {
            let value = map_expr(ctx, &repeat.expr);
            let len = map_expr(ctx, &repeat.len);
            let key = number_literal(0, span, ctx.file(), empty_meta());
            let prop = object_property(key, value, span, ctx.file(), empty_meta());
            object_expr(
                Value::Null,
                vec![prop],
                span,
                ctx.file(),
                json!({ "isArray": true, "repeat": true, "length": len }),
            )
        }
        Expr::Return(ret) => {
            let arg = ret
                .expr
                .as_ref()
                .map(|e| map_expr(ctx, e))
                .unwrap_or_else(|| noop(span, ctx.file(), empty_meta()));
            return_stmt(arg, span, ctx.file(), empty_meta())
        }
        Expr::Struct(struct_expr) => {
            let mut props = Vec::new();
            for field in &struct_expr.fields {
                let value = map_expr(ctx, &field.expr);
                let key = match &field.member {
                    Member::Named(ident) => {
                        identifier(&ident.to_string(), ident.span(), ctx.file(), empty_meta())
                    }
                    Member::Unnamed(index) => number_literal(
                        index.index as i64,
                        index.span(),
                        ctx.file(),
                        json!({ "tupleIndex": true }),
                    ),
                };
                props.push(object_property(
                    key,
                    value,
                    field.span(),
                    ctx.file(),
                    empty_meta(),
                ));
            }
            if let Some(rest) = &struct_expr.rest {
                let rest_expr = map_expr(ctx, rest);
                props.push(spread_element(
                    rest_expr,
                    rest.span(),
                    ctx.file(),
                    empty_meta(),
                ));
            }
            let id = path_to_expr(ctx, &struct_expr.path, span).unwrap_or(Value::Null);
            let type_name = path_to_string(&struct_expr.path);
            object_expr(
                id,
                props,
                span,
                ctx.file(),
                json!({ "typeName": type_name, "isStructLiteral": true }),
            )
        }
        Expr::Try(try_expr) => {
            let inner = map_expr(ctx, &try_expr.expr);
            call_expr(
                identifier("__rust_try", span, ctx.file(), empty_meta()),
                vec![inner],
                span,
                ctx.file(),
                json!({ "isTry": true }),
            )
        }
        Expr::TryBlock(tb) => map_block_sequence(ctx, &tb.block, json!({ "isTryBlock": true })),
        Expr::Tuple(tuple) => {
            let elems: Vec<Value> = tuple.elems.iter().map(|e| map_expr(ctx, e)).collect();
            let meta = if elems.is_empty() {
                json!({ "unit": true })
            } else {
                empty_meta()
            };
            tuple_expr(elems, span, ctx.file(), meta)
        }
        Expr::Unary(unary_expr) => match &unary_expr.op {
            UnOp::Deref(_) => dereference_expr(
                map_expr(ctx, &unary_expr.expr),
                span,
                ctx.file(),
                empty_meta(),
            ),
            UnOp::Not(_) => unary(
                "!",
                map_expr(ctx, &unary_expr.expr),
                false,
                span,
                ctx.file(),
                empty_meta(),
            ),
            UnOp::Neg(_) => unary(
                "-",
                map_expr(ctx, &unary_expr.expr),
                false,
                span,
                ctx.file(),
                empty_meta(),
            ),
            _ => unary(
                "!",
                map_expr(ctx, &unary_expr.expr),
                false,
                span,
                ctx.file(),
                empty_meta(),
            ),
        },
        Expr::Unsafe(unsafe_expr) => {
            map_block_sequence(ctx, &unsafe_expr.block, json!({ "isUnsafe": true }))
        }
        Expr::Verbatim(tokens) => noop(
            span,
            ctx.file(),
            json!({ "unsupported": true, "verbatim": truncate_text(&tokens.to_string(), MAX_RAW_TOKENS) }),
        ),
        Expr::While(while_expr) => map_while(ctx, while_expr),
        Expr::Yield(y) => {
            let arg = y
                .expr
                .as_ref()
                .map(|e| map_expr(ctx, e))
                .unwrap_or_else(|| noop(span, ctx.file(), empty_meta()));
            make_node(
                "YieldExpression",
                span,
                ctx.file(),
                json!({ "argument": arg }),
                json!({ "synthetic": true }),
            )
        }
        _ => noop(
            span,
            ctx.file(),
            json!({ "unsupported": true, "rustKind": format!("{:?}", std::mem::discriminant(expr)) }),
        ),
    }
}

fn expr_path_string(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(p) => {
            let mut s = path_to_string(&p.path);
            if let Some(qself) = &p.qself {
                s = format!("<{}>::{}", qself.ty.to_token_stream(), s);
            }
            Some(s)
        }
        _ => None,
    }
}

fn extract_call_generic_args(ctx: &mut Ctx, func: &Expr, meta: &mut Map<String, Value>) {
    if let Expr::Path(p) = func {
        if let Some(last) = p.path.segments.last() {
            if let PathArguments::AngleBracketed(args) = &last.arguments {
                let mapped = map_generic_args(ctx, args);
                if !mapped.is_empty() {
                    meta.insert("genericArgs".to_string(), Value::Array(mapped));
                }
            }
        }
    }
}

fn map_generic_args(ctx: &mut Ctx, args: &syn::AngleBracketedGenericArguments) -> Vec<Value> {
    let mut out = Vec::new();
    for arg in &args.args {
        match arg {
            GenericArgument::Type(ty) => out.push(map_type(ctx, ty)),
            GenericArgument::Lifetime(lt) => out.push(identifier(
                &format!("'{}", lt.ident),
                lt.span(),
                ctx.file(),
                json!({ "isLifetime": true }),
            )),
            GenericArgument::Const(expr) => out.push(map_expr(ctx, expr)),
            _ => {}
        }
    }
    out
}

fn path_to_expr(ctx: &mut Ctx, path: &SynPath, span: Span) -> Option<Value> {
    let rust_path = path_to_string(path);
    if path.segments.is_empty() {
        return None;
    }
    let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    if segments.len() == 1 {
        let name = &segments[0];
        if name == "self" {
            return Some(this_expr(span, ctx.file(), json!({ "rustPath": "self" })));
        }
        if name == "Self" {
            return Some(identifier(
                "Self",
                path.segments[0].ident.span(),
                ctx.file(),
                json!({ "rustPath": "Self", "isSelfType": true }),
            ));
        }
        let mut meta = Map::new();
        meta.insert("rustPath".to_string(), Value::String(rust_path));
        return Some(identifier(
            name,
            path.segments[0].ident.span(),
            ctx.file(),
            Value::Object(meta),
        ));
    }
    let first = &path.segments[0];
    let mut expr = identifier(
        &first.ident.to_string(),
        first.ident.span(),
        ctx.file(),
        empty_meta(),
    );
    for seg in path.segments.iter().skip(1) {
        expr = member_access(
            expr,
            identifier(
                &seg.ident.to_string(),
                seg.ident.span(),
                ctx.file(),
                empty_meta(),
            ),
            false,
            span,
            ctx.file(),
            empty_meta(),
        );
    }
    let mut meta = Map::new();
    meta.insert("rustPath".to_string(), Value::String(rust_path));
    meta.insert(
        "pathSegments".to_string(),
        Value::Array(segments.into_iter().map(Value::String).collect()),
    );
    Some(merge_meta(expr, meta))
}

fn map_lit(ctx: &mut Ctx, lit: &syn::Lit, span: Span) -> Value {
    match lit {
        syn::Lit::Str(s) => string_literal(
            &s.value(),
            s.span(),
            ctx.file(),
            json!({ "raw": truncate_text(&s.to_token_stream().to_string(), MAX_RAW_TOKENS), "kind": "string" }),
        ),
        syn::Lit::ByteStr(s) => string_literal(
            String::from_utf8_lossy(&s.value()).as_ref(),
            s.span(),
            ctx.file(),
            json!({ "kind": "byte_string" }),
        ),
        syn::Lit::CStr(s) => string_literal(
            &s.value().to_string_lossy(),
            s.span(),
            ctx.file(),
            json!({ "kind": "c_string" }),
        ),
        syn::Lit::Byte(b) => number_literal(
            b.value() as i64,
            b.span(),
            ctx.file(),
            json!({ "kind": "byte" }),
        ),
        syn::Lit::Char(c) => string_literal(
            &c.value().to_string(),
            c.span(),
            ctx.file(),
            json!({ "kind": "char" }),
        ),
        syn::Lit::Int(i) => {
            let val = json_i64_from_lit(lit).unwrap_or_else(|| json!(i.base10_digits()));
            let mut meta = Map::new();
            meta.insert(
                "raw".to_string(),
                Value::String(i.to_token_stream().to_string()),
            );
            if !i.suffix().is_empty() {
                meta.insert("suffix".to_string(), Value::String(i.suffix().to_string()));
            }
            literal(val, "number", i.span(), ctx.file(), Value::Object(meta))
        }
        syn::Lit::Float(f) => {
            let val = f
                .base10_parse::<f64>()
                .ok()
                .map(|v| json!(v))
                .unwrap_or_else(|| json!(f.base10_digits()));
            let mut meta = Map::new();
            meta.insert(
                "raw".to_string(),
                Value::String(f.to_token_stream().to_string()),
            );
            if !f.suffix().is_empty() {
                meta.insert("suffix".to_string(), Value::String(f.suffix().to_string()));
            }
            literal(val, "number", f.span(), ctx.file(), Value::Object(meta))
        }
        syn::Lit::Bool(b) => bool_literal(b.value, b.span(), ctx.file(), empty_meta()),
        _ => noop(span, ctx.file(), json!({ "unsupportedLit": true })),
    }
}

fn map_closure(ctx: &mut Ctx, closure: &ExprClosure) -> Value {
    let span = closure.span();
    let mut params = Vec::new();
    let mut prelude = Vec::new();
    for (idx, pat) in closure.inputs.iter().enumerate() {
        let pat_span = pat.span();
        let (inner_pat, ty) = match pat {
            Pat::Type(pt) => (&*pt.pat, Some(map_type(ctx, &pt.ty))),
            other => (other, None),
        };
        let var_type = ty.unwrap_or_else(|| dynamic_type(pat_span, ctx.file(), empty_meta()));
        match inner_pat {
            Pat::Ident(ip) => {
                let mut meta = Map::new();
                meta.insert(
                    "parameterKind".to_string(),
                    Value::String("positional".to_string()),
                );
                meta.insert(
                    "pattern".to_string(),
                    Value::String(truncate_text(
                        &pat.to_token_stream().to_string(),
                        MAX_RAW_TOKENS,
                    )),
                );
                params.push(var_decl(
                    identifier(
                        &ip.ident.to_string(),
                        ip.ident.span(),
                        ctx.file(),
                        empty_meta(),
                    ),
                    Value::Null,
                    var_type,
                    true,
                    pat_span,
                    ctx.file(),
                    Value::Object(meta),
                ));
            }
            _ => {
                let synthetic = ctx.tmp("__closure_arg");
                let synth_id = identifier(&synthetic, pat_span, ctx.file(), empty_meta());
                prelude.extend(collect_pattern_bindings(
                    ctx, inner_pat, &synth_id, pat_span,
                ));
                params.push(var_decl(
                    synth_id,
                    Value::Null,
                    var_type,
                    true,
                    pat_span,
                    ctx.file(),
                    json!({ "parameterKind": "positional", "closureArg": idx }),
                ));
            }
        }
    }
    let return_type = match &closure.output {
        ReturnType::Default => dynamic_type(span, ctx.file(), empty_meta()),
        ReturnType::Type(_, ty) => map_type(ctx, ty),
    };
    let body = match &*closure.body {
        Expr::Block(block_expr) => map_block(ctx, &block_expr.block, true, prelude, span),
        other => {
            let mapped = map_expr(ctx, other);
            let mut body = prelude;
            if is_statement_like(&mapped)
                && mapped.get("type").and_then(|t| t.as_str()) != Some("ReturnStatement")
            {
                body.push(mapped);
                body.push(return_stmt(
                    identifier("_", span, ctx.file(), empty_meta()),
                    span,
                    ctx.file(),
                    json!({ "synthetic": true }),
                ));
            } else {
                body.push(return_stmt(mapped, span, ctx.file(), empty_meta()));
            }
            scoped_stmt(body, Value::Null, span, ctx.file(), empty_meta())
        }
    };
    let mut modifiers = Vec::new();
    if closure.movability.is_some() {
        modifiers.push("static".to_string());
    }
    if closure.asyncness.is_some() {
        modifiers.push("async".to_string());
    }
    if closure.constness.is_some() {
        modifiers.push("const".to_string());
    }
    if closure.capture.is_some() {
        modifiers.push("move".to_string());
    }
    let mut meta = Map::new();
    meta.insert("isClosure".to_string(), Value::Bool(true));
    meta.insert("isMove".to_string(), Value::Bool(closure.capture.is_some()));
    meta.insert(
        "isAsync".to_string(),
        Value::Bool(closure.asyncness.is_some()),
    );
    meta.insert("isUnsafe".to_string(), Value::Bool(false));
    meta.insert(
        "isConst".to_string(),
        Value::Bool(closure.constness.is_some()),
    );
    meta.insert("visibility".to_string(), Value::String(String::new()));
    function_def(
        Value::Null,
        params,
        return_type,
        body,
        modifiers,
        span,
        ctx.file(),
        Value::Object(meta),
    )
}

fn map_method_call(ctx: &mut Ctx, call: &ExprMethodCall) -> Value {
    let span = call.span();
    let receiver = map_expr(ctx, &call.receiver);
    let callee = member_access(
        receiver,
        identifier(
            &call.method.to_string(),
            call.method.span(),
            ctx.file(),
            empty_meta(),
        ),
        false,
        span,
        ctx.file(),
        json!({ "rustMethod": call.method.to_string() }),
    );
    let mut args = Vec::new();
    for arg in &call.args {
        args.push(map_expr(ctx, arg));
    }
    let mut meta = Map::new();
    meta.insert(
        "rustMethod".to_string(),
        Value::String(call.method.to_string()),
    );
    meta.insert("isMethodCall".to_string(), Value::Bool(true));
    if let Some(turbo) = &call.turbofish {
        let mapped = map_generic_args(ctx, turbo);
        if !mapped.is_empty() {
            meta.insert("genericArgs".to_string(), Value::Array(mapped));
        }
    }
    call_expr(callee, args, span, ctx.file(), Value::Object(meta))
}

fn map_block_with_result(
    ctx: &mut Ctx,
    block: &Block,
    prelude: Vec<Value>,
    result_id: &Value,
    branch_meta: Value,
    span: Span,
) -> Value {
    let mut body = prelude;
    let stmts = &block.stmts;
    for (idx, stmt) in stmts.iter().enumerate() {
        let is_last = idx + 1 == stmts.len();
        match stmt {
            Stmt::Expr(expr, None) if is_last => {
                let mapped = map_expr(ctx, expr);
                let ty = mapped.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if matches!(
                    ty,
                    "ReturnStatement" | "ThrowStatement" | "BreakStatement" | "ContinueStatement"
                ) || is_statement_like(&mapped)
                {
                    body.push(mapped);
                } else {
                    body.push(assignment(
                        result_id.clone(),
                        mapped,
                        "=",
                        expr.span(),
                        ctx.file(),
                        branch_meta.clone(),
                    ));
                }
            }
            Stmt::Expr(expr, _) => {
                let mapped = map_expr(ctx, expr);
                if is_statement_like(&mapped) {
                    body.push(mapped);
                } else {
                    body.push(expression_stmt(
                        mapped,
                        expr.span(),
                        ctx.file(),
                        empty_meta(),
                    ));
                }
            }
            other => {
                let mut mapped = map_stmt(ctx, other);
                body.append(&mut mapped);
            }
        }
    }
    scoped_stmt(body, Value::Null, span, ctx.file(), empty_meta())
}

/// Build an `IfStatement` whose branch tail expressions assign into `result_id`.
/// Returns (prelude statements, if statement). Prelude contains if-let temporary
/// declarations that must be evaluated before the condition.
fn build_if_node(ctx: &mut Ctx, if_expr: &ExprIf, result_id: &Value) -> (Vec<Value>, Value) {
    let span = if_expr.span();
    let mut prelude = Vec::new();
    let mut branch_prelude = Vec::new();
    let mut meta = Map::new();
    let test;

    if let Expr::Let(let_expr) = &*if_expr.cond {
        let tmp_name = ctx.tmp("__if_let");
        let tmp_id = identifier(&tmp_name, span, ctx.file(), empty_meta());
        prelude.push(var_decl(
            tmp_id.clone(),
            map_expr(ctx, &let_expr.expr),
            dynamic_type(span, ctx.file(), empty_meta()),
            false,
            span,
            ctx.file(),
            json!({ "isIfLetTmp": true }),
        ));
        branch_prelude = collect_pattern_bindings(ctx, &let_expr.pat, &tmp_id, span);
        test = call_expr(
            identifier("__rust_pattern_match", span, ctx.file(), empty_meta()),
            vec![tmp_id, pattern_placeholder(ctx, &let_expr.pat, span)],
            span,
            ctx.file(),
            json!({ "isPatternMatch": true }),
        );
        meta.insert("isIfLet".to_string(), Value::Bool(true));
        meta.insert(
            "pattern".to_string(),
            Value::String(truncate_text(
                &let_expr.pat.to_token_stream().to_string(),
                MAX_RAW_TOKENS,
            )),
        );
    } else {
        test = map_expr(ctx, &if_expr.cond);
    }

    let consequent = map_block_with_result(
        ctx,
        &if_expr.then_branch,
        branch_prelude,
        result_id,
        json!({ "ifBranchResult": true }),
        span,
    );

    let alternative = match &if_expr.else_branch {
        Some((_, else_expr)) => match &**else_expr {
            Expr::Block(block) => map_block_with_result(
                ctx,
                &block.block,
                Vec::new(),
                result_id,
                json!({ "ifBranchResult": true }),
                else_expr.span(),
            ),
            Expr::If(nested) => {
                let (nested_prelude, nested_if) = build_if_node(ctx, nested, result_id);
                if nested_prelude.is_empty() {
                    nested_if
                } else {
                    let mut exprs = nested_prelude;
                    exprs.push(nested_if);
                    scoped_stmt(
                        exprs,
                        Value::Null,
                        else_expr.span(),
                        ctx.file(),
                        empty_meta(),
                    )
                }
            }
            other => {
                let mapped = map_expr(ctx, other);
                if is_statement_like(&mapped) {
                    scoped_stmt(
                        vec![mapped],
                        Value::Null,
                        other.span(),
                        ctx.file(),
                        empty_meta(),
                    )
                } else {
                    scoped_stmt(
                        vec![assignment(
                            result_id.clone(),
                            mapped,
                            "=",
                            other.span(),
                            ctx.file(),
                            json!({ "ifBranchResult": true }),
                        )],
                        Value::Null,
                        other.span(),
                        ctx.file(),
                        empty_meta(),
                    )
                }
            }
        },
        None => Value::Null,
    };

    let attrs = extract_attrs(&if_expr.attrs);
    for (k, v) in attrs_meta(&attrs) {
        meta.insert(k, v);
    }
    let if_node = if_stmt(
        test,
        consequent,
        alternative,
        span,
        ctx.file(),
        Value::Object(meta),
    );
    (prelude, if_node)
}

fn map_if(ctx: &mut Ctx, if_expr: &ExprIf) -> Value {
    let span = if_expr.span();
    let result_name = ctx.tmp("__if_result");
    let result_id = identifier(&result_name, span, ctx.file(), empty_meta());
    let (prelude, if_node) = build_if_node(ctx, if_expr, &result_id);
    let mut exprs = Vec::new();
    exprs.push(var_decl(
        result_id.clone(),
        Value::Null,
        dynamic_type(span, ctx.file(), empty_meta()),
        false,
        span,
        ctx.file(),
        json!({ "isIfResult": true }),
    ));
    exprs.extend(prelude);
    exprs.push(if_node);
    exprs.push(result_id);
    sequence(exprs, span, ctx.file(), json!({ "isIfDesugar": true }))
}

fn map_while(ctx: &mut Ctx, while_expr: &syn::ExprWhile) -> Value {
    let span = while_expr.span();
    if let Expr::Let(let_expr) = &*while_expr.cond {
        let tmp_name = ctx.tmp("__while_let");
        let tmp_id = identifier(&tmp_name, span, ctx.file(), empty_meta());
        let init = map_expr(ctx, &let_expr.expr);
        let bindings = collect_pattern_bindings(ctx, &let_expr.pat, &tmp_id, span);
        let test = call_expr(
            identifier("__rust_pattern_match", span, ctx.file(), empty_meta()),
            vec![
                tmp_id.clone(),
                pattern_placeholder(ctx, &let_expr.pat, span),
            ],
            span,
            ctx.file(),
            json!({ "isPatternMatch": true }),
        );
        let body = map_block(ctx, &while_expr.body, false, bindings, span);
        let mut meta = Map::new();
        meta.insert("isWhileLet".to_string(), Value::Bool(true));
        meta.insert(
            "pattern".to_string(),
            Value::String(truncate_text(
                &let_expr.pat.to_token_stream().to_string(),
                MAX_RAW_TOKENS,
            )),
        );
        let while_node = while_stmt(test, body, span, ctx.file(), Value::Object(meta));
        let loop_node = sequence(
            vec![
                var_decl(
                    tmp_id,
                    init,
                    dynamic_type(span, ctx.file(), empty_meta()),
                    false,
                    span,
                    ctx.file(),
                    json!({ "isWhileLetTmp": true }),
                ),
                while_node,
            ],
            span,
            ctx.file(),
            empty_meta(),
        );
        return loop_node;
    }
    let test = map_expr(ctx, &while_expr.cond);
    let body = map_block(ctx, &while_expr.body, false, Vec::new(), span);
    let mut meta = Map::new();
    if let Some(label) = &while_expr.label {
        meta.insert(
            "label".to_string(),
            Value::String(label.name.ident.to_string()),
        );
    }
    let stmt = while_stmt(test, body, span, ctx.file(), Value::Object(meta));
    if let Some(label) = &while_expr.label {
        labeled_stmt(
            identifier(
                &label.name.ident.to_string(),
                label.name.ident.span(),
                ctx.file(),
                empty_meta(),
            ),
            stmt,
            span,
            ctx.file(),
            empty_meta(),
        )
    } else {
        stmt
    }
}

fn map_for_loop(ctx: &mut Ctx, for_loop: &ExprForLoop) -> Value {
    let span = for_loop.span();
    let (pat, ty) = match &*for_loop.pat {
        Pat::Type(pt) => (&*pt.pat, Some(map_type(ctx, &pt.ty))),
        other => (other, None),
    };
    let right = map_expr(ctx, &for_loop.expr);
    let mut body_prelude = Vec::new();
    let (value_decl, bindings) = match pat {
        Pat::Ident(ip) => {
            let mut meta = Map::new();
            meta.insert("isForBinding".to_string(), Value::Bool(true));
            meta.insert(
                "mutability".to_string(),
                Value::String(if ip.mutability.is_some() { "mut" } else { "" }.to_string()),
            );
            let decl = var_decl(
                identifier(
                    &ip.ident.to_string(),
                    ip.ident.span(),
                    ctx.file(),
                    empty_meta(),
                ),
                Value::Null,
                ty.unwrap_or_else(|| dynamic_type(span, ctx.file(), empty_meta())),
                false,
                span,
                ctx.file(),
                Value::Object(meta),
            );
            (decl, Vec::new())
        }
        other => {
            let tmp_name = ctx.tmp("__for_item");
            let tmp_id = identifier(&tmp_name, span, ctx.file(), empty_meta());
            let decl = var_decl(
                tmp_id.clone(),
                Value::Null,
                ty.unwrap_or_else(|| dynamic_type(span, ctx.file(), empty_meta())),
                false,
                span,
                ctx.file(),
                json!({ "isForBinding": true, "isDesugar": true }),
            );
            let bindings = collect_pattern_bindings(ctx, other, &tmp_id, span);
            (decl, bindings)
        }
    };
    body_prelude.extend(bindings);
    let body = map_block(ctx, &for_loop.body, false, body_prelude, span);
    let mut meta = Map::new();
    meta.insert("isFor".to_string(), Value::Bool(true));
    meta.insert(
        "pattern".to_string(),
        Value::String(truncate_text(
            &for_loop.pat.to_token_stream().to_string(),
            MAX_RAW_TOKENS,
        )),
    );
    if let Some(label) = &for_loop.label {
        meta.insert(
            "label".to_string(),
            Value::String(label.name.ident.to_string()),
        );
    }
    let stmt = range_stmt(
        Value::Null,
        value_decl,
        right,
        body,
        span,
        ctx.file(),
        Value::Object(meta),
    );
    if let Some(label) = &for_loop.label {
        labeled_stmt(
            identifier(
                &label.name.ident.to_string(),
                label.name.ident.span(),
                ctx.file(),
                empty_meta(),
            ),
            stmt,
            span,
            ctx.file(),
            empty_meta(),
        )
    } else {
        stmt
    }
}

fn map_expr_let(ctx: &mut Ctx, expr_let: &ExprLet) -> Value {
    let span = expr_let.span();
    call_expr(
        identifier("__rust_pattern_match", span, ctx.file(), empty_meta()),
        vec![
            map_expr(ctx, &expr_let.expr),
            pattern_placeholder(ctx, &expr_let.pat, span),
        ],
        span,
        ctx.file(),
        json!({ "isPatternMatch": true }),
    )
}

fn map_match(ctx: &mut Ctx, match_expr: &ExprMatch) -> Value {
    let span = match_expr.span();
    let tmp_name = ctx.tmp("__match");
    let result_name = ctx.tmp("__match_result");
    let tmp_id = identifier(&tmp_name, span, ctx.file(), empty_meta());
    let result_id = identifier(&result_name, span, ctx.file(), empty_meta());

    let mut cases = Vec::new();
    for arm in &match_expr.arms {
        let arm_span = arm.span();
        let test = pattern_test_expr(ctx, &arm.pat, &tmp_name, arm_span);
        let bindings = collect_pattern_bindings(ctx, &arm.pat, &tmp_id, arm_span);
        let mut arm_meta = Map::new();
        arm_meta.insert(
            "pattern".to_string(),
            Value::String(truncate_text(
                &arm.pat.to_token_stream().to_string(),
                MAX_RAW_TOKENS,
            )),
        );
        if arm.guard.is_some() {
            arm_meta.insert("guard".to_string(), Value::Bool(true));
        }
        if matches!(arm.pat, Pat::Wild(_)) {
            arm_meta.insert("isWildcard".to_string(), Value::Bool(true));
        }

        let mut arm_stmts: Vec<Value> = Vec::new();
        match &*arm.body {
            Expr::Block(block_expr) => {
                let block_span = block_expr.span();
                let mut block_body = Vec::new();
                let stmts = &block_expr.block.stmts;
                for (idx, stmt) in stmts.iter().enumerate() {
                    let is_last = idx + 1 == stmts.len();
                    match stmt {
                        Stmt::Expr(expr, None) if is_last => {
                            let mapped = map_expr(ctx, expr);
                            if is_statement_like(&mapped) {
                                block_body.push(mapped);
                            } else {
                                block_body.push(assignment(
                                    result_id.clone(),
                                    mapped,
                                    "=",
                                    expr.span(),
                                    ctx.file(),
                                    json!({ "matchArmResult": true }),
                                ));
                            }
                        }
                        other => {
                            let mut mapped = map_stmt(ctx, other);
                            block_body.append(&mut mapped);
                        }
                    }
                }
                arm_stmts.extend(block_body);
                let _ = block_span;
            }
            other => {
                let mapped = map_expr(ctx, other);
                if is_statement_like(&mapped)
                    && mapped.get("type").and_then(|t| t.as_str()) != Some("ReturnStatement")
                {
                    arm_stmts.push(mapped);
                } else {
                    arm_stmts.push(assignment(
                        result_id.clone(),
                        mapped,
                        "=",
                        arm_span,
                        ctx.file(),
                        json!({ "matchArmResult": true }),
                    ));
                }
            }
        }

        // Bindings must be visible in both guard and arm body.
        let mut body_prefix = bindings;
        if let Some((_, guard)) = &arm.guard {
            let guard_val = map_expr(ctx, guard);
            let consequent =
                scoped_stmt(arm_stmts, Value::Null, arm_span, ctx.file(), empty_meta());
            body_prefix.push(if_stmt(
                guard_val,
                consequent,
                Value::Null,
                arm_span,
                ctx.file(),
                json!({ "matchGuard": true }),
            ));
        } else {
            body_prefix.extend(arm_stmts);
        }
        let body = scoped_stmt(body_prefix, Value::Null, arm_span, ctx.file(), empty_meta());
        cases.push(case_clause(
            test,
            body,
            arm_span,
            ctx.file(),
            Value::Object(arm_meta),
        ));
    }

    let discriminant = identifier(&tmp_name, span, ctx.file(), empty_meta());
    let switch = switch_stmt(
        discriminant,
        cases,
        span,
        ctx.file(),
        json!({ "isMatchExpr": true, "matchTemp": tmp_name, "resultId": result_name }),
    );
    sequence(
        vec![
            var_decl(
                tmp_id,
                map_expr(ctx, &match_expr.expr),
                dynamic_type(span, ctx.file(), empty_meta()),
                false,
                span,
                ctx.file(),
                json!({ "isMatchTmp": true }),
            ),
            var_decl(
                result_id.clone(),
                Value::Null,
                dynamic_type(span, ctx.file(), empty_meta()),
                false,
                span,
                ctx.file(),
                json!({ "isMatchResult": true }),
            ),
            switch,
            result_id,
        ],
        span,
        ctx.file(),
        json!({ "isMatchDesugar": true }),
    )
}

fn map_range(ctx: &mut Ctx, range: &syn::ExprRange) -> Value {
    let span = range.span();
    let start = range
        .start
        .as_ref()
        .map(|e| map_expr(ctx, e))
        .unwrap_or_else(|| noop(span, ctx.file(), empty_meta()));
    let end = range
        .end
        .as_ref()
        .map(|e| map_expr(ctx, e))
        .unwrap_or_else(|| noop(span, ctx.file(), empty_meta()));
    call_expr(
        identifier("__rust_range", span, ctx.file(), empty_meta()),
        vec![start, end],
        span,
        ctx.file(),
        json!({
            "isRange": true,
            "inclusive": matches!(range.limits, syn::RangeLimits::Closed(_))
        }),
    )
}

fn map_range_slice(ctx: &mut Ctx, range: &syn::ExprRange) -> Value {
    let start = range
        .start
        .as_ref()
        .map(|e| map_expr(ctx, e))
        .unwrap_or(Value::Null);
    let end = range
        .end
        .as_ref()
        .map(|e| map_expr(ctx, e))
        .unwrap_or(Value::Null);
    slice_expr(
        start,
        end,
        Value::Null,
        range.span(),
        ctx.file(),
        empty_meta(),
    )
}

fn binop_to_str(op: &BinOp) -> &'static str {
    match op {
        BinOp::Add(_) => "+",
        BinOp::Sub(_) => "-",
        BinOp::Mul(_) => "*",
        BinOp::Div(_) => "/",
        BinOp::Rem(_) => "%",
        BinOp::And(_) => "&&",
        BinOp::Or(_) => "||",
        BinOp::BitXor(_) => "^",
        BinOp::BitAnd(_) => "&",
        BinOp::BitOr(_) => "|",
        BinOp::Shl(_) => "<<",
        BinOp::Shr(_) => ">>",
        BinOp::Eq(_) => "==",
        BinOp::Lt(_) => "<",
        BinOp::Le(_) => "<=",
        BinOp::Ne(_) => "!=",
        BinOp::Ge(_) => ">=",
        BinOp::Gt(_) => ">",
        BinOp::AddAssign(_) => "+=",
        BinOp::SubAssign(_) => "-=",
        BinOp::MulAssign(_) => "*=",
        BinOp::DivAssign(_) => "/=",
        BinOp::RemAssign(_) => "%=",
        BinOp::BitXorAssign(_) => "^=",
        BinOp::BitAndAssign(_) => "&=",
        BinOp::BitOrAssign(_) => "|=",
        BinOp::ShlAssign(_) => "<<=",
        BinOp::ShrAssign(_) => ">>=",
        _ => "?",
    }
}

fn is_assign_op(op: &str) -> bool {
    matches!(
        op,
        "+=" | "-=" | "*=" | "/=" | "%=" | "^=" | "&=" | "|=" | "<<=" | ">>="
    )
}

// ---------------------------------------------------------------------------
// Macros
// ---------------------------------------------------------------------------

fn map_macro(ctx: &mut Ctx, mac: &syn::Macro, span: Span) -> Value {
    let macro_path = path_to_string(&mac.path);
    let last = mac
        .path
        .segments
        .last()
        .map(|s| s.ident.to_string())
        .unwrap_or_default();
    let raw = truncate_text(&mac.tokens.to_string(), MAX_RAW_TOKENS);

    let mut base_meta = Map::new();
    base_meta.insert("isMacro".to_string(), Value::Bool(true));
    base_meta.insert("macroPath".to_string(), Value::String(macro_path.clone()));
    base_meta.insert("rawTokens".to_string(), Value::String(raw));

    // Statement/diverging macros
    if matches!(
        last.as_str(),
        "panic" | "todo" | "unimplemented" | "unreachable" | "compile_error"
    ) {
        let args = parse_macro_args(ctx, &mac.tokens, span);
        let call = call_expr(
            identifier("panic", span, ctx.file(), empty_meta()),
            args,
            span,
            ctx.file(),
            json!({ "isMacro": true, "macroPath": macro_path }),
        );
        let mut meta = base_meta;
        meta.insert("diverges".to_string(), Value::Bool(true));
        return throw_stmt(call, span, ctx.file(), Value::Object(meta));
    }

    if last == "vec" {
        let (elems, repeat) = parse_vec_macro_tokens(ctx, &mac.tokens, span);
        let mut props = Vec::new();
        for (idx, elem) in elems.into_iter().enumerate() {
            let key = number_literal(idx as i64, span, ctx.file(), empty_meta());
            props.push(object_property(key, elem, span, ctx.file(), empty_meta()));
        }
        let mut meta = base_meta;
        meta.insert("isArray".to_string(), Value::Bool(true));
        if repeat {
            meta.insert("repeat".to_string(), Value::Bool(true));
        }
        return object_expr(Value::Null, props, span, ctx.file(), Value::Object(meta));
    }

    let args = parse_macro_args(ctx, &mac.tokens, span);

    // Constant-like macros: fold to a literal string where possible.
    if matches!(
        last.as_str(),
        "include_str"
            | "include_bytes"
            | "env"
            | "option_env"
            | "line"
            | "file"
            | "column"
            | "module_path"
    ) {
        if let Some(first) = args.first() {
            if first.get("type").and_then(|t| t.as_str()) == Some("Literal") {
                return merge_meta(first.clone(), base_meta);
            }
        }
        if last == "line" || last == "column" {
            return merge_meta(number_literal(0, span, ctx.file(), empty_meta()), base_meta);
        }
        return merge_meta(
            string_literal("", span, ctx.file(), empty_meta()),
            base_meta,
        );
    }
    if last == "cfg" {
        return merge_meta(
            bool_literal(true, span, ctx.file(), empty_meta()),
            base_meta,
        );
    }

    // `format!`/`println!` captured identifiers in the format string.
    let mut format_meta = Map::new();
    let mut final_args = args;
    let is_format_like = matches!(
        last.as_str(),
        "format"
            | "format_args"
            | "println"
            | "eprintln"
            | "print"
            | "eprint"
            | "write"
            | "writeln"
    );
    if is_format_like {
        if let Some(first) = final_args.first() {
            if first.get("type").and_then(|t| t.as_str()) == Some("Literal") {
                if let Some(fmt) = first.get("value").and_then(|v| v.as_str()) {
                    format_meta.insert("formatString".to_string(), Value::String(fmt.to_string()));
                    let captures = extract_format_captures(fmt);
                    for name in captures {
                        let exists = final_args.iter().any(|a| {
                            a.get("type").and_then(|t| t.as_str()) == Some("Identifier")
                                && a.get("name").and_then(|n| n.as_str()) == Some(name.as_str())
                        });
                        if !exists {
                            final_args.push(identifier(
                                &name,
                                span,
                                ctx.file(),
                                json!({ "implicit": true, "formatCapture": true }),
                            ));
                        }
                    }
                }
            }
        }
    }

    let callee = if last == "dbg" {
        identifier("__rust_dbg", span, ctx.file(), empty_meta())
    } else {
        macro_path_to_callee(ctx, &mac.path, span)
    };
    let mut meta = base_meta;
    for (k, v) in format_meta {
        meta.insert(k, v);
    }
    if macro_path.starts_with("sqlx::") {
        let sql = final_args.iter().find_map(|a| {
            if a.get("type").and_then(|t| t.as_str()) == Some("Literal")
                && a.get("literalType").and_then(|t| t.as_str()) == Some("string")
            {
                a.get("value").and_then(|v| v.as_str()).map(String::from)
            } else {
                None
            }
        });
        if let Some(sql) = sql {
            meta.insert("sqlTemplate".to_string(), Value::String(sql));
        }
        meta.insert("sinkHint".to_string(), Value::String("SQL".to_string()));
    }
    call_expr(callee, final_args, span, ctx.file(), Value::Object(meta))
}

fn macro_path_to_callee(ctx: &mut Ctx, path: &SynPath, span: Span) -> Value {
    let segs: Vec<&syn::PathSegment> = path.segments.iter().collect();
    if segs.len() == 1 {
        return identifier(
            &segs[0].ident.to_string(),
            segs[0].ident.span(),
            ctx.file(),
            empty_meta(),
        );
    }
    let mut expr = identifier(
        &segs[0].ident.to_string(),
        segs[0].ident.span(),
        ctx.file(),
        empty_meta(),
    );
    for seg in segs.iter().skip(1) {
        expr = member_access(
            expr,
            identifier(
                &seg.ident.to_string(),
                seg.ident.span(),
                ctx.file(),
                empty_meta(),
            ),
            false,
            span,
            ctx.file(),
            empty_meta(),
        );
    }
    expr
}

fn split_top_level_tokens(tokens: &TokenStream, separator: char) -> Vec<TokenStream> {
    let mut out = Vec::new();
    let mut cur: Vec<TokenTree> = Vec::new();
    for tt in tokens.clone() {
        match &tt {
            TokenTree::Punct(p) if p.as_char() == separator => {
                out.push(cur.iter().cloned().collect());
                cur.clear();
            }
            _ => cur.push(tt),
        }
    }
    if !cur.is_empty() {
        out.push(cur.into_iter().collect());
    }
    out
}

fn token_fragment_span(fragment: &TokenStream, fallback: Span) -> Span {
    let mut first: Option<Span> = None;
    let mut last: Option<Span> = None;
    for tt in fragment.clone() {
        if first.is_none() {
            first = Some(tt.span());
        }
        last = Some(tt.span());
    }
    match (first, last) {
        (Some(f), Some(l)) => f.join(l).unwrap_or(fallback),
        _ => fallback,
    }
}

fn parse_token_expr(ctx: &mut Ctx, fragment: &TokenStream, fallback: Span) -> Value {
    let span = token_fragment_span(fragment, fallback);
    if fragment.is_empty() {
        return noop(span, ctx.file(), json!({ "emptyMacroArg": true }));
    }
    if let Ok(expr) = syn::parse2::<Expr>(fragment.clone()) {
        return map_expr(ctx, &expr);
    }
    if let Ok(lit) = syn::parse2::<syn::Lit>(fragment.clone()) {
        return map_lit(ctx, &lit, span);
    }
    let text = fragment.to_string();
    identifier(
        &format!("__macro_token_{}", truncate_text(&text, 60)),
        span,
        ctx.file(),
        json!({ "unparsedMacroToken": true, "raw": truncate_text(&text, MAX_RAW_TOKENS) }),
    )
}

fn parse_macro_args(ctx: &mut Ctx, tokens: &TokenStream, fallback: Span) -> Vec<Value> {
    let fragments = split_top_level_tokens(tokens, ',');
    let mut out = Vec::new();
    for fragment in fragments {
        if fragment.is_empty() {
            continue;
        }
        out.push(parse_token_expr(ctx, &fragment, fallback));
    }
    out
}

fn parse_vec_macro_tokens(
    ctx: &mut Ctx,
    tokens: &TokenStream,
    fallback: Span,
) -> (Vec<Value>, bool) {
    if tokens.is_empty() {
        return (Vec::new(), false);
    }
    let semi_parts = split_top_level_tokens(tokens, ';');
    if semi_parts.len() >= 2 {
        let elem = parse_token_expr(ctx, &semi_parts[0], fallback);
        let count = parse_token_expr(ctx, &semi_parts[1], fallback);
        let out = vec![elem];
        // Keep count expression as a meta via a synthetic identifier would lose it;
        // retain it only when count is a literal by embedding a second hidden marker
        // is unnecessary for UAST compatibility. Caller stores meta.repeat=true.
        let _ = count;
        return (out, true);
    }
    let parts = split_top_level_tokens(tokens, ',');
    let mut elems = Vec::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        elems.push(parse_token_expr(ctx, &part, fallback));
    }
    (elems, false)
}

fn extract_format_captures(fmt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && chars[j] != '}' {
                j += 1;
            }
            if j < chars.len() {
                let content: String = chars[start..j].iter().collect();
                let name_part = content.split(':').next().unwrap_or("");
                let name = name_part.split('!').next().unwrap_or(name_part);
                let name = name.trim();
                let mut name_chars = name.chars();
                let valid = name_chars
                    .next()
                    .map(|c| c.is_ascii_alphabetic() || c == '_')
                    .unwrap_or(false)
                    && name_chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
                if valid && !out.contains(&name.to_string()) {
                    out.push(name.to_string());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

fn map_type(ctx: &mut Ctx, ty: &Type) -> Value {
    let span = ty.span();
    match ty {
        Type::Array(arr) => array_type(
            map_type(ctx, &arr.elem),
            Some(map_expr(ctx, &arr.len)),
            span,
            ctx.file(),
            json!({ "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS) }),
        ),
        Type::BareFn(bare) => {
            let params: Vec<Value> = bare
                .inputs
                .iter()
                .map(|arg| map_type(ctx, &arg.ty))
                .collect();
            let results = match &bare.output {
                ReturnType::Default => Vec::new(),
                ReturnType::Type(_, out) => vec![map_type(ctx, out)],
            };
            func_type(
                params,
                results,
                span,
                ctx.file(),
                json!({
                    "isBareFn": true,
                    "unsafety": bare.unsafety.is_some(),
                    "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
                }),
            )
        }
        Type::Group(g) => map_type(ctx, &g.elem),
        Type::ImplTrait(it) => dynamic_type(
            span,
            ctx.file(),
            json!({
                "idName": "impl Trait",
                "bounds": truncate_text(&it.bounds.to_token_stream().to_string(), MAX_RAW_TOKENS),
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
        Type::Infer(_) => dynamic_type(span, ctx.file(), json!({ "isInfer": true })),
        Type::Macro(tm) => dynamic_type(
            span,
            ctx.file(),
            json!({
                "isTypeMacro": true,
                "macroPath": path_to_string(&tm.mac.path),
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
        Type::Never(_) => void_type(span, ctx.file(), json!({ "never": true })),
        Type::Paren(p) => map_type(ctx, &p.elem),
        Type::Path(tp) => map_type_path(ctx, tp, span),
        Type::Ptr(ptr) => pointer_type(
            "pointer",
            map_type(ctx, &ptr.elem),
            span,
            ctx.file(),
            json!({
                "mutability": if ptr.mutability.is_some() { "mut" } else { "const" },
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
        Type::Reference(r) => pointer_type(
            "reference",
            map_type(ctx, &r.elem),
            span,
            ctx.file(),
            json!({
                "mutability": if r.mutability.is_some() { "mut" } else { "" },
                "lifetime": r.lifetime.as_ref().map(|l| l.ident.to_string()),
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
        Type::Slice(s) => array_type(
            map_type(ctx, &s.elem),
            None,
            span,
            ctx.file(),
            json!({
                "isSlice": true,
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
        Type::TraitObject(to) => dynamic_type(
            span,
            ctx.file(),
            json!({
                "idName": "dyn Trait",
                "bounds": truncate_text(&to.bounds.to_token_stream().to_string(), MAX_RAW_TOKENS),
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
        Type::Tuple(tuple) => {
            if tuple.elems.is_empty() {
                void_type(span, ctx.file(), json!({ "unit": true }))
            } else {
                let elems: Vec<Value> = tuple.elems.iter().map(|t| map_type(ctx, t)).collect();
                tuple_type(elems, span, ctx.file(), empty_meta())
            }
        }
        Type::Verbatim(tokens) => dynamic_type(
            span,
            ctx.file(),
            json!({
                "unsupported": true,
                "verbatim": truncate_text(&tokens.to_string(), MAX_RAW_TOKENS)
            }),
        ),
        _ => dynamic_type(
            span,
            ctx.file(),
            json!({
                "unsupported": true,
                "rustType": truncate_text(&ty.to_token_stream().to_string(), MAX_RAW_TOKENS)
            }),
        ),
    }
}

fn map_type_path(ctx: &mut Ctx, tp: &syn::TypePath, span: Span) -> Value {
    let rust_path = path_to_string(&tp.path);
    let Some(last_seg) = tp.path.segments.last() else {
        return dynamic_type(span, ctx.file(), empty_meta());
    };
    let name = last_seg.ident.to_string();
    let prefix_segments: Vec<String> = tp
        .path
        .segments
        .iter()
        .take(tp.path.segments.len().saturating_sub(1))
        .map(|s| s.ident.to_string())
        .collect();
    let prefix = prefix_segments.join("::");
    let type_args = match &last_seg.arguments {
        PathArguments::AngleBracketed(args) => map_generic_args(ctx, args),
        _ => Vec::new(),
    };

    let mut meta = Map::new();
    meta.insert(
        "rustType".to_string(),
        Value::String(truncate_text(
            &tp.to_token_stream().to_string(),
            MAX_RAW_TOKENS,
        )),
    );
    meta.insert("rustPath".to_string(), Value::String(rust_path.clone()));
    if type_args.is_empty() && prefix.is_empty() {
        match name.as_str() {
            "bool" => {
                return primitive_type("boolean", &name, span, ctx.file(), Value::Object(meta))
            }
            "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64"
            | "u128" | "usize" | "f32" | "f64" => {
                return primitive_type("number", &name, span, ctx.file(), Value::Object(meta))
            }
            "char" | "str" => {
                return primitive_type("string", &name, span, ctx.file(), Value::Object(meta))
            }
            _ => {}
        }
    }
    if name == "Self" {
        meta.insert("isSelfType".to_string(), Value::Bool(true));
        return scoped_type(
            "Self",
            None,
            type_args,
            span,
            ctx.file(),
            Value::Object(meta),
        );
    }
    if matches!(name.as_str(), "Vec" | "VecDeque") && !type_args.is_empty() {
        return array_type(
            type_args[0].clone(),
            None,
            span,
            ctx.file(),
            Value::Object(meta),
        );
    }
    if matches!(name.as_str(), "HashMap" | "BTreeMap" | "IndexMap") && type_args.len() >= 2 {
        return map_type_node(
            type_args[0].clone(),
            type_args[1].clone(),
            span,
            ctx.file(),
            Value::Object(meta),
        );
    }
    let scope = if prefix.is_empty() {
        None
    } else {
        Some(identifier(&prefix, span, ctx.file(), empty_meta()))
    };
    let mut scoped = scoped_type(
        &name,
        scope,
        type_args,
        span,
        ctx.file(),
        Value::Object(meta),
    );
    if let Some(qself) = &tp.qself {
        scoped = merge_meta(
            scoped,
            json!({ "qself": truncate_text(&qself.ty.to_token_stream().to_string(), MAX_RAW_TOKENS) })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
    }
    scoped
}

fn sanitize_impl_part(value: &str) -> String {
    value
        .trim_start_matches('!')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

fn type_path_string(ty: &Type) -> String {
    match ty {
        Type::Path(tp) => path_to_string(&tp.path),
        other => truncate_text(&other.to_token_stream().to_string(), MAX_RAW_TOKENS),
    }
}
