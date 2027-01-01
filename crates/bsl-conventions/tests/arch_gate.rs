//! Architectural Clean / PoEAA / SSOT gates (G1-G6) with exact-count ratcheting.
//!
//! - **G1 (Crate Layer DAG):** runs `cargo metadata --no-deps --format-version 1 --offline`
//!   so Cargo itself resolves workspace inheritance, `package = "..."` renames, target
//!   dependencies, and nested workspace members (`crates/bsl-platform/tools/html-parser`).
//!   Every workspace crate belongs to an explicit [`Layer`], and upward dependencies
//!   (`dep_layer > layer`) are rejected.
//! - **G2-G6 (Source boundaries):** walks the exact production module graph reachable from
//!   every non-Tooling workspace package's `cargo metadata` production targets (`lib`, `bin`,
//!   `custom-build`) via `test_utils::rust_sources` — skipping `#![cfg(test)]` files and
//!   `#[cfg(test)]` / `#[test]` / `#[tokio::test(...)]` items, statements, expressions, fields,
//!   variants, and arms — and scans production comments using the same `syn` test-span ranges.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use syn::visit::{self, Visit};
use test_utils::rust_sources::{
    collect_module_edges, expr_attrs, impl_item_attrs, is_opaque_macro_ident, is_test_only_attrs,
    item_attrs, parse_cfg_if_branches, parse_macro_rules_bodies, prod_cfg_key,
    production_comments_syn, production_files_for_package, stmt_attrs, trait_item_attrs,
    ParsedMacroBody, ParsedSource,
};

type GateFindings = BTreeMap<(String, String), usize>;

fn record(out: &mut GateFindings, rule: &str, target: impl Into<String>, count: usize) {
    if count > 0 {
        *out.entry((rule.to_string(), target.into())).or_default() += count;
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf()
}

// ---------------------------------------------------------------------------
// G1: Complete Workspace Crate Layer DAG via `cargo metadata`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Utility,
    Syntax,
    Domain,
    Substrate,
    Semantic,
    Ide,
    Runtime,
    Entrypoint,
    Tooling,
}

fn crate_layer(name: &str) -> Option<Layer> {
    Some(match name {
        "stdx" | "paths" | "line-index" | "intern" | "profile" | "build-info"
        | "check-contract" => Layer::Utility,

        "lexer" | "parser-error" | "syntax" | "parser" | "code-chunk" => Layer::Syntax,

        "bsl-conventions" | "bsl-platform" | "bsl-metadata" | "bsl-config" | "bsl-types"
        | "epf-carrier" => Layer::Domain,

        "vfs" | "base-db" => Layer::Substrate,

        "cfg-types" | "sdbl-hir" | "hir-def" | "cfg" | "dataflow" | "hir-ty" | "hir" => {
            Layer::Semantic
        }

        "ide-db" | "ide-diagnostics" | "ide-assists" | "symbol-info" | "ide" => Layer::Ide,

        "vfs-notify" | "project-model" | "platform-help" | "html-parser" | "vcs"
        | "ide-host-core" | "bsl-search" | "bsl-debug" | "onec-client" | "naparnik" => {
            Layer::Runtime
        }

        "mcp-server" | "bsl-analyzer" | "bsl-check-executor" | "bsl-launcher" => Layer::Entrypoint,

        "xtask" | "test-utils" | "test-fixture" | "retired-material-gate" => Layer::Tooling,

        _ => return None,
    })
}

struct WorkspacePackage {
    name: String,
    manifest_dir: PathBuf,
    deps: BTreeSet<String>,
    /// Local dependency keys (`rename.unwrap_or(name)`) for non-dev (`normal` / `build`) deps.
    prod_dep_keys: BTreeSet<String>,
    /// `(dep_name, feature)` pairs enabled on non-dev (`normal` / `build`) dependencies.
    prod_dep_features: Vec<(String, String)>,
    /// Crate `[features]` map from `cargo metadata`.
    features: BTreeMap<String, Vec<String>>,
    /// Production target root source files (`lib`, `bin`, `custom-build`) from `cargo metadata`.
    prod_target_roots: Vec<PathBuf>,
}

fn feature_target_activates_test_support(pkg: &WorkspacePackage, target: &str) -> bool {
    if target == "test-support" {
        return true;
    }
    let Some((raw_lhs, rhs)) = target.split_once('/') else {
        return false;
    };
    let (lhs, weak) = match raw_lhs.strip_suffix('?') {
        Some(name) => (name, true),
        None => (raw_lhs, false),
    };
    if !weak && lhs == "test-support" && pkg.features.contains_key("test-support") {
        return true;
    }
    rhs == "test-support" && pkg.prod_dep_keys.contains(lhs)
}

fn parse_cargo_metadata_packages(json: &serde_json::Value) -> Vec<WorkspacePackage> {
    let mut out = Vec::new();
    let Some(packages) = json.get("packages").and_then(serde_json::Value::as_array) else {
        return out;
    };
    for pkg in packages {
        let Some(name) = pkg.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let manifest_dir = pkg
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .and_then(|p| Path::new(p).parent())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut deps = BTreeSet::new();
        let mut prod_dep_keys = BTreeSet::new();
        let mut prod_dep_features = Vec::new();
        if let Some(arr) = pkg.get("dependencies").and_then(serde_json::Value::as_array) {
            for dep in arr {
                let kind = dep.get("kind").and_then(serde_json::Value::as_str);
                if matches!(kind, Some("dev")) {
                    continue;
                }
                if let Some(dep_name) = dep.get("name").and_then(serde_json::Value::as_str) {
                    deps.insert(dep_name.to_string());
                    let dep_key =
                        dep.get("rename").and_then(serde_json::Value::as_str).unwrap_or(dep_name);
                    prod_dep_keys.insert(dep_key.to_string());
                    if let Some(feats) = dep.get("features").and_then(serde_json::Value::as_array) {
                        for feat in feats.iter().filter_map(serde_json::Value::as_str) {
                            prod_dep_features.push((dep_name.to_string(), feat.to_string()));
                        }
                    }
                }
            }
        }
        prod_dep_features.sort();
        prod_dep_features.dedup();
        let mut features = BTreeMap::new();
        if let Some(map) = pkg.get("features").and_then(serde_json::Value::as_object) {
            for (feat_name, val) in map {
                let targets = val
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                features.insert(feat_name.clone(), targets);
            }
        }
        let mut prod_target_roots = Vec::new();
        if let Some(targets) = pkg.get("targets").and_then(serde_json::Value::as_array) {
            for target in targets {
                let is_prod =
                    target.get("kind").and_then(serde_json::Value::as_array).is_some_and(|kinds| {
                        kinds.iter().any(|k| {
                            matches!(
                                k.as_str(),
                                Some(
                                    "lib"
                                        | "rlib"
                                        | "dylib"
                                        | "cdylib"
                                        | "staticlib"
                                        | "proc-macro"
                                        | "bin"
                                        | "custom-build"
                                )
                            )
                        })
                    });
                if is_prod {
                    if let Some(src_path) =
                        target.get("src_path").and_then(serde_json::Value::as_str)
                    {
                        prod_target_roots.push(PathBuf::from(src_path));
                    }
                }
            }
        }
        prod_target_roots.sort();
        prod_target_roots.dedup();
        out.push(WorkspacePackage {
            name: name.to_string(),
            manifest_dir,
            deps,
            prod_dep_keys,
            prod_dep_features,
            features,
            prod_target_roots,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn check_layer_graph(packages: &[WorkspacePackage], out: &mut GateFindings) -> Vec<String> {
    let workspace_crates: BTreeSet<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    let mut unclassified = Vec::new();

    for pkg in packages {
        let crate_name = &pkg.name;
        let deps = &pkg.deps;
        let Some(layer) = crate_layer(crate_name) else {
            unclassified.push(crate_name.clone());
            continue;
        };

        // Single-owner watcher crate: only `vfs-notify` may depend on `notify`.
        if crate_name != "vfs-notify" && deps.contains("notify") {
            record(out, "g1_crate_layer_dag", format!("{crate_name}->notify"), 1);
        }

        // `test-support` features must stay dev-only across EVERY workspace crate (including
        // `Tooling` members, because virtual-workspace builds unify normal/build features across
        // all members) so `#[cfg(any(test, feature = "test-support"))]` never compiles into prod.
        for (dep, feat) in &pkg.prod_dep_features {
            if feat == "test-support" {
                record(out, "g2_testing_in_prod", format!("{crate_name}->{dep}[test-support]"), 1);
            }
        }
        for (feat_name, targets) in &pkg.features {
            if feat_name == "test-support" {
                continue;
            }
            if targets.iter().any(|t| feature_target_activates_test_support(pkg, t)) {
                record(out, "g2_testing_in_prod", format!("{crate_name}[feature:{feat_name}]"), 1);
            }
        }

        if layer == Layer::Tooling {
            continue;
        }

        // Strict monotonic layer ordering: no production crate may depend on a higher
        // layer or on any `Tooling` crate; `stdx` may not depend on any workspace crate.
        for dep in deps {
            if crate_name == "stdx" {
                if workspace_crates.contains(dep.as_str()) || crate_layer(dep).is_some() {
                    record(out, "g1_crate_layer_dag", format!("{crate_name}->{dep}"), 1);
                }
                continue;
            }
            if let Some(dep_layer) = crate_layer(dep) {
                if dep_layer > layer {
                    record(out, "g1_crate_layer_dag", format!("{crate_name}->{dep}"), 1);
                }
            }
        }

        // Layer-specific external & intra-layer facade contracts.
        match layer {
            Layer::Syntax if deps.contains("salsa") => {
                record(out, "g1_crate_layer_dag", format!("{crate_name}->salsa"), 1);
            }
            Layer::Domain => {
                for dep in ["salsa", "ureq"] {
                    if deps.contains(dep) {
                        record(out, "g1_crate_layer_dag", format!("{crate_name}->{dep}"), 1);
                    }
                }
            }
            Layer::Semantic => {
                if crate_name == "hir-def" && deps.contains("rayon") {
                    record(out, "g1_crate_layer_dag", "hir-def->rayon", 1);
                }
                if crate_name == "hir" && deps.contains("parser") {
                    record(out, "g1_crate_layer_dag", "hir->parser", 1);
                }
                if crate_name == "sdbl-hir" && deps.contains("base-db") {
                    record(out, "g1_crate_layer_dag", "sdbl-hir->base-db", 1);
                }
            }
            Layer::Ide => {
                for dep in ["hir-def", "hir-ty"] {
                    if deps.contains(dep) {
                        record(out, "g1_crate_layer_dag", format!("{crate_name}->{dep}"), 1);
                    }
                }
                if crate_name == "ide-diagnostics" && deps.contains("bsl-platform") {
                    record(out, "g1_crate_layer_dag", "ide-diagnostics->bsl-platform", 1);
                }
            }
            Layer::Entrypoint if matches!(crate_name.as_str(), "mcp-server" | "bsl-analyzer") => {
                for dep in ["lexer", "parser", "sdbl-hir"] {
                    if deps.contains(dep) {
                        record(out, "g1_crate_layer_dag", format!("{crate_name}->{dep}"), 1);
                    }
                }
            }
            _ => {}
        }
    }

    unclassified
}

fn load_workspace_metadata_and_check_g1(
    root: &Path,
    out: &mut GateFindings,
) -> Vec<WorkspacePackage> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1", "--offline"])
        .current_dir(root)
        .output()
        .expect("failed to run `cargo metadata`");
    assert!(
        output.status.success(),
        "`cargo metadata` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("invalid `cargo metadata` JSON");
    let packages = parse_cargo_metadata_packages(&json);
    let unclassified = check_layer_graph(&packages, out);
    assert!(
        unclassified.is_empty(),
        "новые крейты workspace не отнесены к слою в crates/bsl-conventions/tests/arch_gate.rs::crate_layer: {unclassified:?}"
    );
    packages
}

// ---------------------------------------------------------------------------
// Domain-owned authoritative vocabularies (read directly from bsl-metadata / bsl-platform)
// ---------------------------------------------------------------------------

fn authoritative_mdo_collections() -> BTreeSet<String> {
    let out: BTreeSet<String> = bsl_metadata::mdo_collections::all_collection_dir_names()
        .map(|name| stdx::unicode::normalize_nfc(name).to_lowercase())
        .collect();
    assert!(
        out.len() >= 45
            && out.contains("catalogs")
            && out.contains("справочники")
            && out.contains("webservices")
            && out.contains("commonforms")
            && out.contains("recalculations")
            && out.contains("перерасчеты")
            && out.contains("перерасчёты"),
        "failed to load bilingual authoritative collection names from bsl-metadata (got {})",
        out.len()
    );
    out
}

fn authoritative_platform_event_handlers() -> BTreeSet<String> {
    let out: BTreeSet<String> = bsl_platform::event_handlers::all_module_event_handler_names()
        .map(str::to_lowercase)
        .collect();
    assert!(
        out.len() >= 60
            && out.contains("передзаписью")
            && out.contains("beforewrite")
            && out.contains("присозданиинасервере")
            && out.contains("oncreateatserver")
            && !out.contains("selection")
            && !out.contains("tuning"),
        "failed to load authoritative platform module event handlers from bsl-platform (got {})",
        out.len()
    );
    out
}

/// Collect handler module names dispatched as `handlers::<module>::<method>` from a parsed file.
fn collect_dispatched_handlers_syn(syntax: &syn::File, method: &str, out: &mut BTreeSet<String>) {
    struct DispatchVisitor<'a> {
        method: &'a str,
        out: &'a mut BTreeSet<String>,
    }
    impl<'ast> Visit<'ast> for DispatchVisitor<'_> {
        fn visit_item(&mut self, item: &'ast syn::Item) {
            if !is_test_only_attrs(item_attrs(item)) {
                visit::visit_item(self, item);
            }
        }
        fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
            if !is_test_only_attrs(impl_item_attrs(item)) {
                visit::visit_impl_item(self, item);
            }
        }
        fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
            if !is_test_only_attrs(trait_item_attrs(item)) {
                visit::visit_trait_item(self, item);
            }
        }
        fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
            if !is_test_only_attrs(stmt_attrs(stmt)) {
                visit::visit_stmt(self, stmt);
            }
        }
        fn visit_expr(&mut self, expr: &'ast syn::Expr) {
            if !is_test_only_attrs(expr_attrs(expr)) {
                visit::visit_expr(self, expr);
            }
        }
        fn visit_arm(&mut self, arm: &'ast syn::Arm) {
            if !is_test_only_attrs(&arm.attrs) {
                visit::visit_arm(self, arm);
            }
        }
        fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
            if !is_test_only_attrs(&fv.attrs) {
                visit::visit_field_value(self, fv);
            }
        }
        fn visit_path(&mut self, path: &'ast syn::Path) {
            let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
            for win in segs.windows(3) {
                if win[0] == "handlers" && win[2] == self.method {
                    self.out.insert(win[1].clone());
                }
            }
            visit::visit_path(self, path);
        }
    }
    let mut v = DispatchVisitor { method, out };
    v.visit_file(syntax);
}

fn collect_file_check_handlers(parsed_by_rel: &BTreeMap<String, &syn::File>) -> BTreeSet<String> {
    let mut modules = BTreeSet::new();
    for rel in [
        "crates/ide-diagnostics/src/runner.rs",
        "crates/ide-diagnostics/src/lib.rs",
        "crates/ide-diagnostics/src/slab.rs",
    ] {
        if let Some(parsed) = parsed_by_rel.get(rel) {
            for method in ["check", "dispatch", "check_file", "check_block"] {
                collect_dispatched_handlers_syn(parsed, method, &mut modules);
            }
        }
    }
    modules
}

fn collect_single_pass_handlers(parsed_by_rel: &BTreeMap<String, &syn::File>) -> BTreeSet<String> {
    let mut modules = BTreeSet::new();
    if let Some(parsed) = parsed_by_rel.get("crates/ide-diagnostics/src/single_pass.rs") {
        collect_dispatched_handlers_syn(parsed, "check_node", &mut modules);
        collect_dispatched_handlers_syn(parsed, "check_token", &mut modules);
    }
    modules
}

fn handler_top_module(rel: &str) -> Option<&str> {
    let rest = rel.strip_prefix("crates/ide-diagnostics/src/handlers/")?;
    if let Some((dir, _)) = rest.split_once('/') {
        return Some(dir);
    }
    rest.strip_suffix(".rs")
}

// ---------------------------------------------------------------------------
// G2-G6: `syn` AST Visitor with lexical `use` scoping & macro descent
// ---------------------------------------------------------------------------

const PER_METHOD_DIAG_QUERIES: &[&str] = &[
    "interface_method",
    "owner_has_form_context",
    "method_cfg",
    "method_path_terminates",
    "method_security_state",
    "method_effect_summary",
    "method_hir_metrics",
    "method_cyclomatic",
    "method_docs",
    "variable_docs",
    "reaching_definitions",
    "executed_query_texts",
    "executed_query_parameter_facts",
    "query_literal_flow_facts",
    "arg_diagnostics_of",
    "infer_owner",
    "for_each_body_executed_query",
];

const LOWER_FORBIDDEN_DB_IDENTS: &[&str] = &[
    "DefDatabase",
    "ConfigsDatabase",
    "SourceDatabase",
    "RootQueryDb",
    "HirDatabase",
    "RootDatabase",
    "TypeKernelDb",
    "Resolver",
];

const STDX_FORBIDDEN_TEST_INTERNALS: &[&str] = &[
    "inotify_init1",
    "unmarked_raw_reads",
    "exemption_defects",
    "assert_waits_for_pause",
    "assert_reads_unpaused",
    "AccessWatch",
];

const WATCHER_TYPES: &[&str] = &[
    "RecommendedWatcher",
    "PollWatcher",
    "INotifyWatcher",
    "ReadDirectoryChangesWatcher",
    "FsEventWatcher",
    "KqueueWatcher",
];

const WATCHER_CONSTRUCTORS: &[&str] = &["new", "with_config"];

const PLATFORM_SINGLETON_TYPES: &[&str] =
    &["PlatformDataInner", "PlatformData", "PlatformGlobalCatalog", "ProcessPlatform"];

#[derive(Clone, PartialEq, Eq)]
struct ResolvedPath {
    is_abs: bool,
    segs: Vec<String>,
}

struct UseEntries {
    /// Named bindings `(alias, full_path)` (preserving duplicates if any).
    bindings: Vec<(String, ResolvedPath)>,
    /// Anonymous trait imports `use path as _;`.
    anon: Vec<ResolvedPath>,
    /// Glob imports `use path::*;`.
    globs: Vec<ResolvedPath>,
}

fn extract_use_entries(
    tree: &syn::UseTree,
    is_abs: bool,
    prefix: &mut Vec<String>,
    out: &mut UseEntries,
) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            extract_use_entries(&p.tree, is_abs, prefix, out);
            prefix.pop();
        }
        syn::UseTree::Name(n) => {
            let ident = n.ident.to_string();
            if ident == "self" {
                if let Some(alias) = prefix.last().cloned() {
                    out.bindings.push((alias, ResolvedPath { is_abs, segs: prefix.clone() }));
                }
            } else {
                let mut full = prefix.clone();
                full.push(ident.clone());
                out.bindings.push((ident, ResolvedPath { is_abs, segs: full }));
            }
        }
        syn::UseTree::Rename(r) => {
            let ident = r.ident.to_string();
            let mut full = prefix.clone();
            if ident != "self" {
                full.push(ident);
            }
            let rename = r.rename.to_string();
            let path = ResolvedPath { is_abs, segs: full };
            if rename == "_" {
                out.anon.push(path);
            } else {
                out.bindings.push((rename, path));
            }
        }
        syn::UseTree::Group(g) => {
            for item in &g.items {
                extract_use_entries(item, is_abs, prefix, out);
            }
        }
        syn::UseTree::Glob(_) => {
            out.globs.push(ResolvedPath { is_abs, segs: prefix.clone() });
        }
    }
}

fn path_to_resolved(path: &syn::Path) -> ResolvedPath {
    ResolvedPath {
        is_abs: path.leading_colon.is_some(),
        segs: path.segments.iter().map(|s| s.ident.to_string()).collect(),
    }
}

fn is_testing_path(crate_name: &str, segs: &[String]) -> bool {
    segs.windows(2).any(|w| w[0] == "bsl_types" && w[1] == "testing")
        || (crate_name == "bsl-types"
            && segs.windows(2).any(|w| w[0] == "crate" && w[1] == "testing"))
        || segs.iter().any(|s| matches!(s.as_str(), "RootConfigCtx" | "InMemoryDb"))
}

fn expr_is_locale_ident(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Path(ep) => ep.path.is_ident("locale"),
        syn::Expr::Field(ef) => matches!(&ef.member, syn::Member::Named(id) if id == "locale"),
        syn::Expr::Reference(r) => expr_is_locale_ident(&r.expr),
        syn::Expr::Paren(p) => expr_is_locale_ident(&p.expr),
        syn::Expr::Group(g) => expr_is_locale_ident(&g.expr),
        _ => false,
    }
}

/// Returns true iff `expr` is a `format!(...)` macro whose Debug placeholder (`:?`, `:#?`,
/// `:x?`, `:X?`) specifically formats `locale` (positional, numbered, named, or captured).
fn is_debug_locale_format_macro(expr: &syn::Expr) -> bool {
    let syn::Expr::Macro(m) = expr else { return false };
    let last = m.mac.path.segments.last().map(|s| s.ident.to_string());
    if last.as_deref() != Some("format") {
        return false;
    }
    let Ok(args) = m.mac.parse_body_with(
        syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    let Some(syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(fmt_lit), .. })) = args.first()
    else {
        return false;
    };

    let mut positional: Vec<&syn::Expr> = Vec::new();
    let mut named: BTreeMap<String, &syn::Expr> = BTreeMap::new();
    for arg in args.iter().skip(1) {
        if let syn::Expr::Assign(assign) = arg {
            if let syn::Expr::Path(lhs) = &*assign.left {
                if let Some(ident) = lhs.path.get_ident() {
                    named.insert(ident.to_string(), &assign.right);
                    continue;
                }
            }
        }
        positional.push(arg);
    }

    let fmt = fmt_lit.value();
    let bytes = fmt.as_bytes();
    let mut i = 0usize;
    let mut next_pos = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if bytes.get(i + 1) == Some(&b'{') {
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'}' {
                end += 1;
            }
            if end >= bytes.len() {
                break;
            }
            let placeholder = &fmt[start..end];
            let (arg_ref, spec) = match placeholder.split_once(':') {
                Some((a, s)) => (a, Some(s)),
                None => (placeholder, None),
            };
            let is_debug_spec = spec.is_some_and(|s| s.ends_with('?'));

            let arg_expr: Option<&syn::Expr> = if arg_ref.is_empty() {
                let idx = next_pos;
                next_pos += 1;
                positional.get(idx).copied()
            } else if arg_ref.bytes().all(|b| b.is_ascii_digit()) {
                arg_ref.parse::<usize>().ok().and_then(|idx| positional.get(idx).copied())
            } else {
                named.get(arg_ref).copied()
            };

            if is_debug_spec {
                if arg_expr.is_some_and(expr_is_locale_ident) {
                    return true;
                }
                if arg_expr.is_none() && arg_ref == "locale" {
                    return true;
                }
            }
            i = end + 1;
            continue;
        }
        if bytes[i] == b'}' && bytes.get(i + 1) == Some(&b'}') {
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

const DEBUG_LOCALE_PREDICATE_METHODS: &[&str] =
    &["eq", "ne", "eq_ignore_ascii_case", "starts_with", "ends_with", "contains", "cmp"];

/// Unwraps representation conversions (`.as_str()`, `.as_bytes()`, `.trim()`, `&*`,
/// parentheses) around `format!(...)`, stopping before boolean/comparison predicates already
/// handled by `visit_expr_method_call` so `format!("{locale:?}").starts_with("En") == true`
/// is counted once rather than twice.
fn is_debug_locale_expr(expr: &syn::Expr) -> bool {
    if is_debug_locale_format_macro(expr) {
        return true;
    }
    match expr {
        syn::Expr::Reference(r) => is_debug_locale_expr(&r.expr),
        syn::Expr::Paren(p) => is_debug_locale_expr(&p.expr),
        syn::Expr::Group(g) => is_debug_locale_expr(&g.expr),
        syn::Expr::MethodCall(mc) => {
            !DEBUG_LOCALE_PREDICATE_METHODS.contains(&mc.method.to_string().as_str())
                && is_debug_locale_expr(&mc.receiver)
        }
        _ => false,
    }
}

/// Single-pass G6 table-ownership frame: accumulates distinct NFC-normalized collection
/// and platform event-handler names seen inside one AST table owner (`const`, `static`,
/// associated `const`, `match`, `matches!`, or outermost array / tuple / macro-expression
/// list outside an enclosing owner).
#[derive(Default)]
struct G6Frame {
    collections: BTreeSet<String>,
    event_handlers: BTreeSet<String>,
}

// shortcut: syntactic AST-owner counting without Rust dataflow analysis; literals inside
// one `const`/`static`/`match` body share that owner's frame, upgrade only if a real
// workspace false positive appears
enum G6Slot {
    Owner(G6Frame),
    Barrier,
}

/// Structurally extract expressions / items / statements from macro invocation arguments
/// via `syn` so calls inside `matches!`, `vec!`, `format!`, `assert*!`, `tracing::*!`,
/// and `thread_local!` are visited identically to regular Rust code.
fn parse_macro_body(mac: &syn::Macro) -> ParsedMacroBody {
    let last_ident = mac.path.segments.last().map(|s| s.ident.to_string());
    if last_ident.as_deref().is_some_and(is_opaque_macro_ident) {
        return ParsedMacroBody::Opaque;
    }

    if last_ident.as_deref() == Some("matches") {
        if let Ok((scrutinee, pat, guard)) =
            mac.parse_body_with(|input: syn::parse::ParseStream<'_>| {
                let scrutinee: syn::Expr = input.parse()?;
                let _comma: syn::Token![,] = input.parse()?;
                let pat = syn::Pat::parse_multi_with_leading_vert(input)?;
                let guard = if input.peek(syn::Token![if]) {
                    let _if: syn::Token![if] = input.parse()?;
                    Some(Box::new(input.parse::<syn::Expr>()?))
                } else {
                    None
                };
                let _ = input.parse::<Option<syn::Token![,]>>();
                Ok((Box::new(scrutinee), Box::new(pat), guard))
            })
        {
            return ParsedMacroBody::Matches { scrutinee, pat, guard };
        }
    }

    if let Ok(args) = mac
        .parse_body_with(syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated)
    {
        return ParsedMacroBody::Exprs(args.into_iter().collect());
    }

    if let Ok((elem, len)) = mac.parse_body_with(|input: syn::parse::ParseStream<'_>| {
        let elem: syn::Expr = input.parse()?;
        let _semi: syn::Token![;] = input.parse()?;
        let len: syn::Expr = input.parse()?;
        Ok((elem, len))
    }) {
        return ParsedMacroBody::Exprs(vec![elem, len]);
    }

    // Tracing-style field lists (`debug!(%a, key = ?b.to_lowercase(), "msg")`).
    if let Ok(exprs) = mac.parse_body_with(|input: syn::parse::ParseStream<'_>| {
        let mut exprs = Vec::new();
        while !input.is_empty() {
            if input.peek(syn::Ident) && input.peek2(syn::Token![=]) {
                let _: syn::Ident = input.parse()?;
                let _: syn::Token![=] = input.parse()?;
            }
            if input.peek(syn::Token![%]) {
                let _: syn::Token![%] = input.parse()?;
            } else if input.peek(syn::Token![?]) {
                let _: syn::Token![?] = input.parse()?;
            }
            let fork = input.fork();
            if fork.parse::<syn::Expr>().is_ok() && (fork.is_empty() || fork.peek(syn::Token![,])) {
                let expr: syn::Expr = input.parse()?;
                exprs.push(expr);
                let _ = input.parse::<Option<syn::Token![,]>>();
                continue;
            }
            while !input.is_empty() && !input.peek(syn::Token![,]) {
                let _ = input.step(|cursor| match cursor.token_tree() {
                    Some((_, next)) => Ok(((), next)),
                    None => Err(cursor.error("eof")),
                });
            }
            let _ = input.parse::<Option<syn::Token![,]>>();
        }
        if exprs.is_empty() {
            Err(input.error("no expressions found"))
        } else {
            Ok(exprs)
        }
    }) {
        return ParsedMacroBody::Exprs(exprs);
    }

    if let Ok(file) = mac.parse_body::<syn::File>() {
        if !file.items.is_empty() {
            return ParsedMacroBody::Items(file);
        }
    }

    if let Ok(stmts) = mac.parse_body_with(syn::Block::parse_within) {
        if !stmts.is_empty() {
            return ParsedMacroBody::Stmts(stmts);
        }
    }

    ParsedMacroBody::Opaque
}

/// Combine two disjunctive `cfg` guards (`Option<Vec<String>>`, where `None` = always true)
/// via logical AND (used when an alias in scope A is only reachable through a cfg-gated
/// `use super::*;` glob edge from scope B).
fn intersect_cfg_preds(a: &Option<Vec<String>>, b: &Option<Vec<String>>) -> Option<Vec<String>> {
    match (a, b) {
        (None, other) | (other, None) => other.clone(),
        (Some(pa), Some(pb)) => {
            let mut out = Vec::new();
            for x in pa {
                for y in pb {
                    if x == y {
                        if !out.contains(x) {
                            out.push(x.clone());
                        }
                    } else if format!("not({x})") == *y || format!("not({y})") == *x {
                        // Contradictory conjunction (`P && not(P)`) is never satisfiable.
                    } else {
                        let mut parts: Vec<&str> = x.split("&&").chain(y.split("&&")).collect();
                        parts.sort_unstable();
                        parts.dedup();
                        let combined = parts.join("&&");
                        if !out.contains(&combined) {
                            out.push(combined);
                        }
                    }
                }
            }
            Some(out)
        }
    }
}

/// Combine two disjunctive `cfg` guards via logical OR (used when the same alias or scope is
/// reachable via multiple complementary imports, e.g. `#[cfg(unix)] use super::*;` and
/// `#[cfg(not(unix))] use std::io as foo;`).
fn union_cfg_preds(slot: &mut Option<Vec<String>>, other: &Option<Vec<String>>) {
    match other {
        None => *slot = None,
        Some(preds) => {
            if let Some(existing) = slot {
                for p in preds {
                    if !existing.contains(p) {
                        existing.push(p.clone());
                    }
                }
            }
        }
    }
}

fn cfg_preds_guaranteed_present(cfg_preds: &Option<Vec<String>>, active_cfgs: &[String]) -> bool {
    let Some(preds) = cfg_preds else {
        return true;
    };
    let active_atoms: BTreeSet<&str> = active_cfgs.iter().flat_map(|c| c.split("&&")).collect();
    let mut residuals: Vec<String> = Vec::new();
    for p in preds {
        let rem: Vec<&str> = p.split("&&").filter(|atom| !active_atoms.contains(atom)).collect();
        if rem.is_empty() {
            return true;
        }
        residuals.push(rem.join("&&"));
    }
    residuals.iter().any(|p| {
        let neg = format!("not({p})");
        residuals.iter().any(|q| q == &neg)
    })
}

fn record_cfg_pred(slot: &mut Option<Vec<String>>, cfg_key: &Option<String>) {
    match cfg_key {
        None => *slot = None,
        Some(k) => {
            if let Some(preds) = slot {
                if !preds.contains(k) {
                    preds.push(k.clone());
                }
            }
        }
    }
}

struct AliasEntry {
    targets: Vec<ResolvedPath>,
    /// `None` means at least one unconditional (or `#[cfg(not(test))]`) declaration exists;
    /// `Some(preds)` stores the non-trivial `#[cfg(...)]` predicate keys of all declarations.
    cfg_preds: Option<Vec<String>>,
}

struct ScopeFrame {
    is_module: bool,
    /// Enclosing module scopes imported via `use super::*;`, `use super::super::*;`, etc.,
    /// mapped to the `#[cfg(...)]` predicates guarding that glob import (`None` = unconditional).
    super_glob_targets: BTreeMap<usize, Option<Vec<String>>>,
    /// `alias -> candidate expansion paths` declared in this scope.
    aliases: BTreeMap<String, AliasEntry>,
    globs: Vec<ResolvedPath>,
    /// Forbidden non-glob `use` imports in this scope that have not yet triggered their
    /// corresponding rule via `visit_path`. Each rule is cleared individually only when that
    /// exact rule fires on a path resolving through this alias, so an unused `#[cfg]` branch
    /// is never masked by a sibling `#[cfg]` branch or non-firing 1-segment reference.
    unused_forbidden_uses: BTreeMap<String, BTreeSet<&'static str>>,
}

struct ArchVisitor<'a> {
    rel: &'a str,
    crate_name: &'a str,
    is_file_check_handler: bool,
    is_single_pass_handler: bool,
    in_check_body: bool,
    /// Single-pass G6 ownership stack (no second AST walker, no double macro parsing).
    g6_stack: Vec<G6Slot>,
    scopes: Vec<ScopeFrame>,
    active_cfgs: Vec<String>,
    collections: &'a BTreeSet<String>,
    event_handlers: &'a BTreeSet<String>,
    out: &'a mut GateFindings,
}

impl<'a> ArchVisitor<'a> {
    fn forbidden_rules_for_path(&self, full: &[String], is_use: bool) -> Vec<&'static str> {
        let mut rules = Vec::new();
        let is_crate_ref = |crate_ident: &str| {
            full.first().map(String::as_str) == Some(crate_ident) && (is_use || full.len() >= 2)
        };
        if is_testing_path(self.crate_name, full) {
            rules.push("g2_testing_in_prod");
        }
        if self.crate_name != "platform-help"
            && self.rel != "crates/bsl-analyzer/src/help_bootstrap.rs"
            && is_crate_ref("platform_help")
        {
            rules.push("g3_single_help_bootstrap");
        }
        if self.rel.starts_with("crates/hir-def/src/body/lower/") {
            if is_crate_ref("salsa")
                || full.iter().any(|s| LOWER_FORBIDDEN_DB_IDENTS.contains(&s.as_str()))
            {
                rules.push("g4_lower_no_db");
            }
            if is_crate_ref("bsl_platform") {
                rules.push("g4_lower_platform_ratchet");
            }
        }
        rules
    }

    fn push_scope<'ast>(
        &mut self,
        is_module: bool,
        uses: impl Iterator<Item = &'ast syn::ItemUse>,
    ) {
        let mut aliases: BTreeMap<String, AliasEntry> = BTreeMap::new();
        let mut all_bindings: Vec<(Option<String>, String, ResolvedPath)> = Vec::new();
        let mut anon_uses: Vec<(Option<String>, ResolvedPath)> = Vec::new();
        let mut globs: Vec<(Option<String>, ResolvedPath)> = Vec::new();

        for item_use in uses {
            if is_test_only_attrs(&item_use.attrs) {
                continue;
            }
            let cfg_key = prod_cfg_key(&item_use.attrs);
            let is_abs = item_use.leading_colon.is_some();
            let mut prefix = Vec::new();
            let mut entries =
                UseEntries { bindings: Vec::new(), anon: Vec::new(), globs: Vec::new() };
            extract_use_entries(&item_use.tree, is_abs, &mut prefix, &mut entries);

            for g in entries.globs {
                globs.push((cfg_key.clone(), g));
            }
            for a in entries.anon {
                anon_uses.push((cfg_key.clone(), a));
            }
            for (alias, full) in entries.bindings {
                let entry = aliases.entry(alias.clone()).or_insert_with(|| AliasEntry {
                    targets: Vec::new(),
                    cfg_preds: Some(Vec::new()),
                });
                record_cfg_pred(&mut entry.cfg_preds, &cfg_key);
                if !entry.targets.contains(&full) {
                    entry.targets.push(full.clone());
                }
                all_bindings.push((cfg_key.clone(), alias, full));
            }
        }

        // Resolve `use super::*;`, `use super::super::*;`, etc. to their target module indices,
        // preserving the `#[cfg(...)]` predicates guarding each glob edge.
        let new_scope_idx = self.scopes.len();
        let mut super_glob_targets: BTreeMap<usize, Option<Vec<String>>> = BTreeMap::new();
        for (cfg_key, glob_prefix) in &globs {
            if !glob_prefix.is_abs
                && !glob_prefix.segs.is_empty()
                && glob_prefix.segs.iter().all(|s| s == "self" || s == "super")
            {
                let mut target = if is_module {
                    Some(new_scope_idx)
                } else {
                    self.enclosing_module_index(new_scope_idx)
                };
                for seg in &glob_prefix.segs {
                    if seg == "super" {
                        target = target.and_then(|m| self.enclosing_module_index(m));
                    }
                }
                if let Some(t) = target {
                    if t < new_scope_idx {
                        let slot = super_glob_targets.entry(t).or_insert_with(|| Some(Vec::new()));
                        record_cfg_pred(slot, cfg_key);
                    }
                }
            }
        }

        // Push frame first so chained/out-of-order imports (`use salsa as sa; use sa::Database as Db;`)
        // can be resolved to a fixed point within the same scope.
        let frame_globs: Vec<ResolvedPath> = globs.iter().map(|(_, g)| g.clone()).collect();
        self.scopes.push(ScopeFrame {
            is_module,
            super_glob_targets,
            aliases,
            globs: frame_globs,
            unused_forbidden_uses: BTreeMap::new(),
        });

        for (cfg_key, glob_prefix) in &globs {
            if let Some(k) = cfg_key {
                self.active_cfgs.push(k.clone());
            }
            for resolved in self.resolve_paths(glob_prefix) {
                for rule in self.forbidden_rules_for_path(&resolved, true) {
                    record(self.out, rule, self.rel, 1);
                }
            }
            if cfg_key.is_some() {
                self.active_cfgs.pop();
            }
        }
        // Anonymous trait imports (`use base_db::SourceDatabase as _;`) bind no path ident, so
        // evaluate every declaration independently (never colliding on `"_"`).
        for (cfg_key, full) in &anon_uses {
            if let Some(k) = cfg_key {
                self.active_cfgs.push(k.clone());
            }
            for resolved in self.resolve_paths(full) {
                for rule in self.forbidden_rules_for_path(&resolved, true) {
                    record(self.out, rule, self.rel, 1);
                }
            }
            if cfg_key.is_some() {
                self.active_cfgs.pop();
            }
        }
        let mut unused_forbidden_uses: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();
        for (cfg_key, alias, full) in all_bindings {
            if let Some(k) = &cfg_key {
                self.active_cfgs.push(k.clone());
            }
            for resolved in self.resolve_paths(&full) {
                let rules = self.forbidden_rules_for_path(&resolved, true);
                if !rules.is_empty() {
                    unused_forbidden_uses.entry(alias.clone()).or_default().extend(rules);
                }
            }
            if cfg_key.is_some() {
                self.active_cfgs.pop();
            }
        }
        if let Some(frame) = self.scopes.last_mut() {
            frame.unused_forbidden_uses = unused_forbidden_uses;
        }
    }

    fn pop_scope(&mut self) {
        if let Some(frame) = self.scopes.pop() {
            for rules in frame.unused_forbidden_uses.into_values() {
                for rule in rules {
                    record(self.out, rule, self.rel, 1);
                }
            }
        }
    }

    fn enclosing_module_index(&self, search_top: usize) -> Option<usize> {
        (0..search_top).rev().find(|&idx| self.scopes[idx].is_module)
    }

    /// Walk all lexical scopes visible from `start_scope` (enclosing blocks plus any
    /// `use super::*;` / `use super::super::*;` module globs), returning `(scope_idx, path_cfg)`
    /// where `path_cfg` is the combined `#[cfg]` condition (`None` = unconditional) under which
    /// `scope_idx` is reachable from `start_scope`.
    fn visible_scopes_from(&self, start_scope: usize) -> Vec<(usize, Option<Vec<String>>)> {
        let mut best: BTreeMap<usize, Option<Vec<String>>> = BTreeMap::new();
        let mut order: Vec<usize> = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        if start_scope < self.scopes.len() {
            best.insert(start_scope, None);
            order.push(start_scope);
            queue.push_back((start_scope, None));
        }
        while let Some((idx, path_cfg)) = queue.pop_front() {
            let frame = &self.scopes[idx];
            if !frame.is_module && idx > 0 {
                let next = idx - 1;
                let changed = match best.get_mut(&next) {
                    None => {
                        best.insert(next, path_cfg.clone());
                        order.push(next);
                        true
                    }
                    Some(slot) => {
                        let before = slot.clone();
                        union_cfg_preds(slot, &path_cfg);
                        *slot != before
                    }
                };
                if changed {
                    queue.push_back((next, best[&next].clone()));
                }
            }
            for (&target, glob_cfg) in &frame.super_glob_targets {
                let next_cfg = intersect_cfg_preds(&path_cfg, glob_cfg);
                if matches!(&next_cfg, Some(v) if v.is_empty()) {
                    continue;
                }
                let changed = match best.get_mut(&target) {
                    None => {
                        best.insert(target, next_cfg);
                        order.push(target);
                        true
                    }
                    Some(slot) => {
                        let before = slot.clone();
                        union_cfg_preds(slot, &next_cfg);
                        *slot != before
                    }
                };
                if changed {
                    queue.push_back((target, best[&target].clone()));
                }
            }
        }
        order.into_iter().map(|idx| (idx, best[&idx].clone())).collect()
    }

    fn alias_visible_from(
        &self,
        start_scope: usize,
        ident: &str,
        seen: &BTreeSet<(usize, String)>,
    ) -> bool {
        self.visible_scopes_from(start_scope).into_iter().any(|(idx, _)| {
            self.scopes[idx].aliases.contains_key(ident)
                && !seen.contains(&(idx, ident.to_string()))
        })
    }

    fn resolve_paths(&self, path: &ResolvedPath) -> Vec<Vec<String>> {
        self.resolve_paths_with_touched(path).0
    }

    /// Resolve `path` to all fixed-point expansions through the active lexical `use` scope stack:
    /// - preserves absolute `::crate::...` paths without local alias shadowing;
    /// - handles chained `self::` / `super::` prefixes and `use super::super::*;` globs;
    /// - preserves both branches when an alias exists only under `#[cfg(...)]`;
    /// - returns the exact `(scope_idx, alias)` entries traversed so callers clear only rules
    ///   that actually fired.
    fn resolve_paths_with_touched(
        &self,
        path: &ResolvedPath,
    ) -> (Vec<Vec<String>>, Vec<(usize, String)>) {
        struct ResolveState {
            path: ResolvedPath,
            start_scope: usize,
            seen: BTreeSet<(usize, String)>,
            depth: usize,
        }
        let mut out = Vec::new();
        let mut touched = Vec::new();
        let Some(top_scope) = self.scopes.len().checked_sub(1) else {
            return (vec![path.segs.clone()], touched);
        };
        let mut stack = vec![ResolveState {
            path: path.clone(),
            start_scope: top_scope,
            seen: BTreeSet::new(),
            depth: 0,
        }];

        while let Some(ResolveState { path, start_scope, seen, depth }) = stack.pop() {
            if path.is_abs || depth >= 16 {
                out.push(path.segs);
                continue;
            }
            let Some(first) = path.segs.first().cloned() else {
                out.push(path.segs);
                continue;
            };
            if first == "self" || first == "super" {
                let prefix_len = path
                    .segs
                    .iter()
                    .take_while(|s| s.as_str() == "self" || s.as_str() == "super")
                    .count();
                if prefix_len < path.segs.len() {
                    let mut target_mod = self.enclosing_module_index(start_scope + 1);
                    for seg in &path.segs[..prefix_len] {
                        if seg == "super" {
                            target_mod = target_mod.and_then(|m| self.enclosing_module_index(m));
                        }
                    }
                    if let Some(mod_idx) = target_mod {
                        if self.alias_visible_from(mod_idx, &path.segs[prefix_len], &seen) {
                            stack.push(ResolveState {
                                path: ResolvedPath {
                                    is_abs: false,
                                    segs: path.segs[prefix_len..].to_vec(),
                                },
                                start_scope: mod_idx,
                                seen,
                                depth: depth + 1,
                            });
                            continue;
                        }
                    }
                }
                out.push(path.segs);
                continue;
            }
            let mut matched_sources: Vec<(usize, Vec<ResolvedPath>)> = Vec::new();
            let mut combined_cfg: Option<Vec<String>> = Some(Vec::new());
            let mut covered = false;
            for (idx, scope_cfg) in self.visible_scopes_from(start_scope) {
                if seen.contains(&(idx, first.clone())) {
                    continue;
                }
                if let Some(entry) = self.scopes[idx].aliases.get(&first) {
                    let eff_cfg = intersect_cfg_preds(&scope_cfg, &entry.cfg_preds);
                    if matches!(&eff_cfg, Some(v) if v.is_empty()) {
                        continue;
                    }
                    matched_sources.push((idx, entry.targets.clone()));
                    union_cfg_preds(&mut combined_cfg, &eff_cfg);
                    if cfg_preds_guaranteed_present(&combined_cfg, &self.active_cfgs) {
                        covered = true;
                        break;
                    }
                }
            }
            if matched_sources.is_empty() {
                out.push(path.segs);
            } else {
                for (decl_idx, targets) in matched_sources {
                    let mut next_seen = seen.clone();
                    next_seen.insert((decl_idx, first.clone()));
                    touched.push((decl_idx, first.clone()));
                    for expanded in targets {
                        if !expanded.is_abs
                            && expanded.segs.as_slice() == std::slice::from_ref(&first)
                        {
                            // Identity crate/module import (`use bsl_platform;`) is a complete
                            // terminal candidate in its own `#[cfg]` branch.
                            out.push(path.segs.clone());
                        } else {
                            let mut next_segs = expanded.segs;
                            next_segs.extend_from_slice(&path.segs[1..]);
                            stack.push(ResolveState {
                                path: ResolvedPath { is_abs: expanded.is_abs, segs: next_segs },
                                start_scope: decl_idx,
                                seen: next_seen.clone(),
                                depth: depth + 1,
                            });
                        }
                    }
                }
                if !covered {
                    // None of the visible cfg-gated sources (individually or together) covers all
                    // active builds, so also keep the unshadowed external-crate path.
                    out.push(path.segs);
                }
            }
        }
        (out, touched)
    }

    fn has_exact_glob(&self, prefix: &[&str]) -> bool {
        let Some(top_scope) = self.scopes.len().checked_sub(1) else {
            return false;
        };
        for (idx, _) in self.visible_scopes_from(top_scope) {
            if self.scopes[idx].globs.iter().any(|g| {
                g.segs.len() == prefix.len()
                    && g.segs.iter().zip(prefix).all(|(a, b)| a.as_str() == *b)
            }) {
                return true;
            }
        }
        false
    }

    fn type_resolves_to_ident(&self, ty: &syn::Type, target: &str) -> bool {
        struct PathCollector(Vec<ResolvedPath>);
        impl<'ast> Visit<'ast> for PathCollector {
            fn visit_type_path(&mut self, tp: &'ast syn::TypePath) {
                self.0.push(path_to_resolved(&tp.path));
                visit::visit_type_path(self, tp);
            }
        }
        let mut col = PathCollector(Vec::new());
        col.visit_type(ty);
        col.0.into_iter().any(|rp| {
            self.resolve_paths(&rp).into_iter().any(|resolved| resolved.iter().any(|s| s == target))
        })
    }

    fn is_platform_singleton_type(&self, rp: &ResolvedPath) -> bool {
        self.resolve_paths(rp).into_iter().any(|resolved| {
            resolved.last().is_some_and(|last| PLATFORM_SINGLETON_TYPES.contains(&last.as_str()))
        })
    }

    fn is_watcher_constructor_call(&self, ep: &syn::ExprPath) -> bool {
        let rp = path_to_resolved(&ep.path);
        let resolved_list = self.resolve_paths(&rp);
        for resolved in &resolved_list {
            let last = resolved.last().map(String::as_str).unwrap_or("");
            if last == "recommended_watcher" {
                return true;
            }
            if ep.qself.is_some()
                && WATCHER_CONSTRUCTORS.contains(&last)
                && resolved.iter().any(|s| s == "Watcher")
            {
                return true;
            }
        }
        if rp.segs.len() >= 2
            && rp.segs.last().is_some_and(|l| WATCHER_CONSTRUCTORS.contains(&l.as_str()))
        {
            let recv_rp =
                ResolvedPath { is_abs: rp.is_abs, segs: rp.segs[..rp.segs.len() - 1].to_vec() };
            for receiver_resolved in self.resolve_paths(&recv_rp) {
                if receiver_resolved.last().is_some_and(|ty| WATCHER_TYPES.contains(&ty.as_str())) {
                    return true;
                }
                let is_notify_watcher = receiver_resolved.first().map(String::as_str)
                    == Some("notify")
                    && receiver_resolved.last().map(String::as_str) == Some("Watcher");
                let is_glob_watcher =
                    receiver_resolved.as_slice() == ["Watcher"] && self.has_exact_glob(&["notify"]);
                if is_notify_watcher || is_glob_watcher {
                    return true;
                }
            }
        }
        false
    }
    fn in_g6_owner(&self) -> bool {
        matches!(self.g6_stack.last(), Some(G6Slot::Owner(_)))
    }

    fn push_g6_owner(&mut self) {
        self.g6_stack.push(G6Slot::Owner(G6Frame::default()));
    }

    fn pop_g6_owner(&mut self) {
        if let Some(G6Slot::Owner(frame)) = self.g6_stack.pop() {
            if !matches!(self.crate_name, "bsl-metadata" | "bsl-conventions")
                && frame.collections.len() >= 4
            {
                record(self.out, "g6_duplicate_mdo_collection_table", self.rel, 1);
            }
            if self.crate_name != "bsl-platform" && frame.event_handlers.len() >= 4 {
                record(self.out, "g6_duplicate_platform_event_handler_table", self.rel, 1);
            }
        }
    }

    fn push_g6_barrier(&mut self) {
        self.g6_stack.push(G6Slot::Barrier);
    }

    fn pop_g6_barrier(&mut self) {
        let _ = self.g6_stack.pop();
    }

    fn visit_parsed_macro_body(&mut self, body: ParsedMacroBody) {
        match body {
            ParsedMacroBody::Matches { scrutinee, pat, guard } => {
                if is_debug_locale_expr(&scrutinee) {
                    record(self.out, "g4_no_debug_locale_dispatch", self.rel, 1);
                }
                self.push_g6_barrier();
                self.visit_expr(&scrutinee);
                self.pop_g6_barrier();

                self.push_g6_owner();
                self.visit_pat(&pat);
                if let Some(g) = guard {
                    self.visit_expr(&g);
                }
                self.pop_g6_owner();
            }
            ParsedMacroBody::Exprs(exprs) => {
                let opened = !self.in_g6_owner();
                if opened {
                    self.push_g6_owner();
                }
                for expr in &exprs {
                    self.visit_expr(expr);
                }
                if opened {
                    self.pop_g6_owner();
                }
            }
            ParsedMacroBody::Items(file) => {
                let uses = file.items.iter().filter_map(|item| match item {
                    syn::Item::Use(u) => Some(u),
                    _ => None,
                });
                self.push_scope(false, uses);
                for item in &file.items {
                    self.visit_item(item);
                }
                self.pop_scope();
            }
            ParsedMacroBody::Stmts(stmts) => {
                let uses = stmts.iter().filter_map(|stmt| match stmt {
                    syn::Stmt::Item(syn::Item::Use(u)) => Some(u),
                    _ => None,
                });
                self.push_scope(false, uses);
                for stmt in &stmts {
                    self.visit_stmt(stmt);
                }
                self.pop_scope();
            }
            ParsedMacroBody::Opaque => {}
        }
    }

    fn visit_macro_rules_bodies(&mut self, mac: &syn::Macro) {
        self.push_g6_barrier();
        for body in parse_macro_rules_bodies(mac) {
            self.visit_parsed_macro_body(body);
        }
        self.pop_g6_barrier();
    }
}

impl<'ast> Visit<'ast> for ArchVisitor<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if is_test_only_attrs(&file.attrs) {
            return;
        }
        let uses = file.items.iter().filter_map(|item| match item {
            syn::Item::Use(u) => Some(u),
            _ => None,
        });
        self.push_scope(true, uses);
        visit::visit_file(self, file);
        self.pop_scope();
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = item_attrs(item);
        if is_test_only_attrs(attrs) {
            return;
        }
        let cfg = prod_cfg_key(attrs);
        if let Some(k) = &cfg {
            self.active_cfgs.push(k.clone());
        }
        visit::visit_item(self, item);
        if cfg.is_some() {
            self.active_cfgs.pop();
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = impl_item_attrs(item);
        if is_test_only_attrs(attrs) {
            return;
        }
        let cfg = prod_cfg_key(attrs);
        if let Some(k) = &cfg {
            self.active_cfgs.push(k.clone());
        }
        visit::visit_impl_item(self, item);
        if cfg.is_some() {
            self.active_cfgs.pop();
        }
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let attrs = trait_item_attrs(item);
        if is_test_only_attrs(attrs) {
            return;
        }
        let cfg = prod_cfg_key(attrs);
        if let Some(k) = &cfg {
            self.active_cfgs.push(k.clone());
        }
        visit::visit_trait_item(self, item);
        if cfg.is_some() {
            self.active_cfgs.pop();
        }
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        if let Some((_, items)) = &item.content {
            let uses = items.iter().filter_map(|i| match i {
                syn::Item::Use(u) => Some(u),
                _ => None,
            });
            self.push_scope(true, uses);
            visit::visit_item_mod(self, item);
            self.pop_scope();
        }
    }

    fn visit_item_use(&mut self, _item: &'ast syn::ItemUse) {
        // Handled per lexical scope in `push_scope` so order-independent module/block
        // imports are visible to all siblings and never double-counted.
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        if item.ident.is_some() {
            self.visit_macro_rules_bodies(&item.mac);
            return;
        }
        visit::visit_item_macro(self, item);
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let uses = block.stmts.iter().filter_map(|stmt| match stmt {
            syn::Stmt::Item(syn::Item::Use(u)) => Some(u),
            _ => None,
        });
        self.push_scope(false, uses);
        visit::visit_block(self, block);
        self.pop_scope();
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if is_test_only_attrs(&field.attrs) {
            return;
        }
        visit::visit_field(self, field);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if is_test_only_attrs(&variant.attrs) {
            return;
        }
        visit::visit_variant(self, variant);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if is_test_only_attrs(&arm.attrs) {
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        if is_test_only_attrs(&fv.attrs) {
            return;
        }
        visit::visit_field_value(self, fv);
    }

    fn visit_field_pat(&mut self, fp: &'ast syn::FieldPat) {
        if is_test_only_attrs(&fp.attrs) {
            return;
        }
        visit::visit_field_pat(self, fp);
    }

    fn visit_pat_type(&mut self, pt: &'ast syn::PatType) {
        if is_test_only_attrs(&pt.attrs) {
            return;
        }
        visit::visit_pat_type(self, pt);
    }

    fn visit_receiver(&mut self, r: &'ast syn::Receiver) {
        if is_test_only_attrs(&r.attrs) {
            return;
        }
        visit::visit_receiver(self, r);
    }

    fn visit_bare_fn_arg(&mut self, arg: &'ast syn::BareFnArg) {
        if is_test_only_attrs(&arg.attrs) {
            return;
        }
        visit::visit_bare_fn_arg(self, arg);
    }

    fn visit_generic_param(&mut self, param: &'ast syn::GenericParam) {
        let attrs = match param {
            syn::GenericParam::Lifetime(l) => &l.attrs,
            syn::GenericParam::Type(t) => &t.attrs,
            syn::GenericParam::Const(c) => &c.attrs,
        };
        if is_test_only_attrs(attrs) {
            return;
        }
        visit::visit_generic_param(self, param);
    }

    fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
        if let Some(G6Slot::Owner(frame)) = self.g6_stack.last_mut() {
            let key = stdx::unicode::normalize_nfc(&lit.value()).to_lowercase();
            if self.collections.contains(&key) {
                frame.collections.insert(key.clone());
            }
            if self.event_handlers.contains(&key) {
                frame.event_handlers.insert(key);
            }
        }
    }

    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        // Attribute strings (e.g. `#[doc = "..."]`) are never table entries.
        self.push_g6_barrier();
        visit::visit_attribute(self, attr);
        self.pop_g6_barrier();
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if is_test_only_attrs(stmt_attrs(stmt)) {
            return;
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if is_test_only_attrs(expr_attrs(expr)) {
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        if self.crate_name == "stdx"
            && STDX_FORBIDDEN_TEST_INTERNALS.contains(&item.ident.to_string().as_str())
        {
            record(self.out, "g2_stdx_no_test_internals", self.rel, 1);
        }
        visit::visit_item_struct(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        if self.crate_name == "stdx"
            && STDX_FORBIDDEN_TEST_INTERNALS.contains(&item.sig.ident.to_string().as_str())
        {
            record(self.out, "g2_stdx_no_test_internals", self.rel, 1);
        }
        let prev = self.in_check_body;
        if self.is_file_check_handler && item.sig.ident == "check_body" {
            self.in_check_body = true;
        }
        self.push_g6_barrier();
        visit::visit_item_fn(self, item);
        self.pop_g6_barrier();
        self.in_check_body = prev;
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        if self.crate_name == "stdx"
            && STDX_FORBIDDEN_TEST_INTERNALS.contains(&item.sig.ident.to_string().as_str())
        {
            record(self.out, "g2_stdx_no_test_internals", self.rel, 1);
        }
        self.push_g6_barrier();
        visit::visit_impl_item_fn(self, item);
        self.pop_g6_barrier();
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        self.push_g6_barrier();
        visit::visit_trait_item_fn(self, item);
        self.pop_g6_barrier();
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        self.push_g6_owner();
        visit::visit_item_const(self, item);
        self.pop_g6_owner();
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        self.push_g6_owner();
        visit::visit_item_static(self, item);
        self.pop_g6_owner();
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        self.push_g6_owner();
        visit::visit_impl_item_const(self, item);
        self.pop_g6_owner();
    }

    fn visit_trait_item_const(&mut self, item: &'ast syn::TraitItemConst) {
        if is_test_only_attrs(&item.attrs) {
            return;
        }
        if item.default.is_some() {
            self.push_g6_owner();
            visit::visit_trait_item_const(self, item);
            self.pop_g6_owner();
        } else {
            visit::visit_trait_item_const(self, item);
        }
    }

    fn visit_expr_array(&mut self, expr: &'ast syn::ExprArray) {
        let opened = !self.in_g6_owner();
        if opened {
            self.push_g6_owner();
        }
        visit::visit_expr_array(self, expr);
        if opened {
            self.pop_g6_owner();
        }
    }

    fn visit_expr_tuple(&mut self, expr: &'ast syn::ExprTuple) {
        let opened = !self.in_g6_owner();
        if opened {
            self.push_g6_owner();
        }
        visit::visit_expr_tuple(self, expr);
        if opened {
            self.pop_g6_owner();
        }
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_))
            && (is_debug_locale_expr(&expr.left) || is_debug_locale_expr(&expr.right))
        {
            record(self.out, "g4_no_debug_locale_dispatch", self.rel, 1);
        }
        visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_match(&mut self, expr: &'ast syn::ExprMatch) {
        if is_debug_locale_expr(&expr.expr) {
            record(self.out, "g4_no_debug_locale_dispatch", self.rel, 1);
        }
        for attr in &expr.attrs {
            self.visit_attribute(attr);
        }
        self.push_g6_barrier();
        self.visit_expr(&expr.expr);
        self.pop_g6_barrier();

        self.push_g6_owner();
        for arm in &expr.arms {
            self.visit_arm(arm);
        }
        self.pop_g6_owner();
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        visit::visit_macro(self, mac);
        if mac.path.segments.last().is_some_and(|s| s.ident == "cfg_if") {
            for branch in parse_cfg_if_branches(mac) {
                if !branch.is_test {
                    if let Some(k) = &branch.cfg_key {
                        self.active_cfgs.push(k.clone());
                    }
                    self.visit_parsed_macro_body(branch.body);
                    if branch.cfg_key.is_some() {
                        self.active_cfgs.pop();
                    }
                }
            }
            return;
        }
        let body = parse_macro_body(mac);
        self.visit_parsed_macro_body(body);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();

        // G4: Branching on Debug-formatted locale via string inspection methods
        // (e.g. `format!("{locale:?}").starts_with("En")`).
        if DEBUG_LOCALE_PREDICATE_METHODS.contains(&method.as_str())
            && is_debug_locale_expr(&call.receiver)
        {
            record(self.out, "g4_no_debug_locale_dispatch", self.rel, 1);
        }

        // G3: Any `downcast_ref` / `downcast_mut` / `downcast` targeting `RootDatabaseImpl`
        // (including through lexical type aliases such as `use ide::RootDatabaseImpl as Db;`).
        if matches!(
            self.crate_name,
            "ide" | "ide-diagnostics" | "symbol-info" | "mcp-server" | "bsl-analyzer"
        ) && matches!(method.as_str(), "downcast_ref" | "downcast_mut" | "downcast")
        {
            if let Some(tf) = &call.turbofish {
                let targets_rdb = tf.args.iter().any(|arg| {
                    matches!(arg, syn::GenericArgument::Type(ty) if self.type_resolves_to_ident(ty, "RootDatabaseImpl"))
                });
                if targets_rdb {
                    record(self.out, "g3_no_db_downcast", self.rel, 1);
                }
            }
        }

        // G4: `.to_lowercase()` / `.to_uppercase()` in Domain & Semantic crates
        // (prefer `stdx::case::{fold_lower, fold_lower_per_char, eq_ignore_case}`).
        if matches!(method.as_str(), "to_lowercase" | "to_uppercase")
            && crate_layer(self.crate_name)
                .is_some_and(|l| matches!(l, Layer::Domain | Layer::Semantic))
        {
            record(self.out, "g4_no_to_lowercase_in_domain", self.rel, 1);
        }

        // G5: Per-method queries inside file-level `check(ctx)` handlers (outside `check_body`).
        if self.is_file_check_handler
            && !self.in_check_body
            && PER_METHOD_DIAG_QUERIES.contains(&method.as_str())
        {
            record(self.out, "g5_per_method_query_in_file_check", self.rel, 1);
        }

        // G5: `.descendants()` / `.descendants_with_tokens()` inside `single_pass` handlers.
        if self.is_single_pass_handler
            && matches!(method.as_str(), "descendants" | "descendants_with_tokens")
        {
            record(self.out, "g5_descendants_in_single_pass", self.rel, 1);
        }

        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(ep) = &*call.func {
            let rp = path_to_resolved(&ep.path);
            let resolved_list = self.resolve_paths(&rp);

            // G3: `PlatformDataInner::instance()` / `PlatformData::instance()` /
            // `PlatformGlobalCatalog::instance()` (including through lexical `use ... as Alias`).
            if matches!(
                self.crate_name,
                "hir" | "ide" | "ide-diagnostics" | "symbol-info" | "mcp-server"
            ) && rp.segs.len() >= 2
                && resolved_list.iter().any(|r| r.last().map(String::as_str) == Some("instance"))
                && self.is_platform_singleton_type(&ResolvedPath {
                    is_abs: rp.is_abs,
                    segs: rp.segs[..rp.segs.len() - 1].to_vec(),
                })
            {
                record(self.out, "g3_no_platform_singleton", self.rel, 1);
            }

            // G3: `notify` watcher construction call sites outside `vfs-notify`
            // (strictly separated from `use notify::Watcher;` imports).
            if self.crate_name != "vfs-notify" && self.is_watcher_constructor_call(ep) {
                record(self.out, "g3_single_watcher", self.rel, 1);
            }

            // G5: `for_each_body_executed_query(...)` free-function call in file-level handlers.
            if self.is_file_check_handler
                && !self.in_check_body
                && resolved_list
                    .iter()
                    .any(|r| r.last().map(String::as_str) == Some("for_each_body_executed_query"))
            {
                record(self.out, "g5_per_method_query_in_file_check", self.rel, 1);
            }

            // G5: Direct `LineIndex::new(...)` constructors in `ide` / `ide-diagnostics`.
            if matches!(self.crate_name, "ide" | "ide-diagnostics")
                && resolved_list.iter().any(|r| {
                    r.len() >= 2 && r[r.len() - 2] == "LineIndex" && r[r.len() - 1] == "new"
                })
            {
                record(self.out, "g5_line_index_new_in_ide", self.rel, 1);
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let rp = path_to_resolved(path);
        let (resolved_list, touched_aliases) = self.resolve_paths_with_touched(&rp);

        // G2 / G3 / G4 path-based rules (import-style independent; deduplicated across candidates).
        let mut fired_rules: BTreeSet<&'static str> = BTreeSet::new();
        for resolved in &resolved_list {
            for rule in self.forbidden_rules_for_path(resolved, false) {
                fired_rules.insert(rule);
            }
            if self.crate_name == "stdx"
                && resolved.iter().any(|s| STDX_FORBIDDEN_TEST_INTERNALS.contains(&s.as_str()))
            {
                fired_rules.insert("g2_stdx_no_test_internals");
            }
        }
        for rule in fired_rules {
            for (scope_idx, alias) in &touched_aliases {
                if let Some(pending) = self.scopes[*scope_idx].unused_forbidden_uses.get_mut(alias)
                {
                    pending.remove(rule);
                }
            }
            record(self.out, rule, self.rel, 1);
        }

        visit::visit_path(self, path);
    }
}

// ---------------------------------------------------------------------------
// G6: Non-test comment scanner (uses `syn` test-span ranges from `test_utils::rust_sources`)
// ---------------------------------------------------------------------------

fn contains_process_ref_in_comment(comment: &str) -> bool {
    let bytes = comment.as_bytes();
    for (i, ch) in comment.char_indices() {
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_ok && ch != '§' {
            continue;
        }
        let tail = &comment[i..];
        if let Some(rest) = tail.strip_prefix("card #").or_else(|| tail.strip_prefix("Card #")) {
            if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return true;
            }
        }
        if tail.starts_with("Codex round") || tail.starts_with("codex round") {
            return true;
        }
        if let Some(rest) = tail.strip_prefix("PR") {
            let (has_sep, after_prefix) = if let Some(r) = rest.strip_prefix('#') {
                (true, r)
            } else if let Some(r) = rest.strip_prefix(" #") {
                (true, r)
            } else {
                (false, rest)
            };
            let digits = after_prefix.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 {
                let next = after_prefix.as_bytes().get(digits).copied();
                let next_non_ident = !next.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
                if (has_sep && next_non_ident) || next == Some(b':') {
                    return true;
                }
            }
        }
        if let Some(rest) = tail.strip_prefix("Slice ") {
            if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return true;
            }
        }
        if let Some(rest) = tail.strip_prefix('M') {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 {
                if let Some(after) = rest[digits..].strip_prefix(" Task ") {
                    if after.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                        return true;
                    }
                }
            }
        }
        if tail.starts_with('§') && tail.to_ascii_lowercase().contains("follow-up") {
            return true;
        }
    }
    false
}

struct ScanContext<'a> {
    file_check_handlers: &'a BTreeSet<String>,
    single_pass_handlers: &'a BTreeSet<String>,
    collections: &'a BTreeSet<String>,
    event_handlers: &'a BTreeSet<String>,
}

fn scan_parsed_source(
    crate_name: &str,
    rel: &str,
    source: &str,
    parsed: &ParsedSource,
    ctx: &ScanContext<'_>,
    out: &mut GateFindings,
) {
    let top_mod = handler_top_module(rel);
    let mut visitor = ArchVisitor {
        rel,
        crate_name,
        is_file_check_handler: top_mod.is_some_and(|m| ctx.file_check_handlers.contains(m)),
        is_single_pass_handler: top_mod.is_some_and(|m| ctx.single_pass_handlers.contains(m)),
        in_check_body: false,
        g6_stack: Vec::new(),
        scopes: Vec::new(),
        active_cfgs: Vec::new(),
        collections: ctx.collections,
        event_handlers: ctx.event_handlers,
        out,
    };
    match parsed {
        ParsedSource::File(file) => {
            if is_test_only_attrs(&file.attrs) {
                return;
            }
            visitor.visit_file(file);
        }
        ParsedSource::Expr(expr) => {
            visitor.push_scope(true, std::iter::empty());
            visitor.visit_expr(expr);
            visitor.pop_scope();
        }
    }

    let proc_ref_hits = production_comments_syn(source, parsed)
        .iter()
        .filter(|c| contains_process_ref_in_comment(c))
        .count();
    record(out, "g6_process_ref_comments", rel, proc_ref_hits);
}

fn load_arch_allowlist(path: &Path) -> GateFindings {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut rows = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(rule), Some(target), Some(count)) = (parts.next(), parts.next(), parts.next())
        else {
            panic!("строка arch_gate_allowlist не из трёх колонок: {line:?}");
        };
        let count: usize = count.parse().unwrap_or_else(|_| panic!("не число: {line:?}"));
        assert!(
            rows.insert((rule.to_string(), target.to_string()), count).is_none(),
            "дубль в arch_gate_allowlist: {rule}\t{target}"
        );
    }
    rows
}

#[test]
fn workspace_respects_clean_architecture_gates() {
    let root = workspace_root();
    let mut findings = GateFindings::new();

    let packages = load_workspace_metadata_and_check_g1(&root, &mut findings);

    let mut ast_cache: BTreeMap<PathBuf, (String, ParsedSource)> = BTreeMap::new();
    let mut pkg_prod_files: Vec<(String, PathBuf, String)> = Vec::new();
    for pkg in &packages {
        if crate_layer(&pkg.name) == Some(Layer::Tooling) {
            continue;
        }
        let src_dir = pkg.manifest_dir.join("src");
        for path in production_files_for_package(
            Some(&src_dir),
            &pkg.prod_target_roots,
            &[],
            &mut ast_cache,
        ) {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            pkg_prod_files.push((pkg.name.clone(), path, rel));
        }
    }
    pkg_prod_files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

    let parsed_by_rel: BTreeMap<String, &syn::File> = pkg_prod_files
        .iter()
        .filter_map(|(_, path, rel)| match &ast_cache.get(path)?.1 {
            ParsedSource::File(file) => Some((rel.clone(), file)),
            ParsedSource::Expr(_) => None,
        })
        .collect();
    let file_check_handlers = collect_file_check_handlers(&parsed_by_rel);
    let single_pass_handlers = collect_single_pass_handlers(&parsed_by_rel);
    let collections = authoritative_mdo_collections();
    let event_handlers = authoritative_platform_event_handlers();

    let scan_ctx = ScanContext {
        file_check_handlers: &file_check_handlers,
        single_pass_handlers: &single_pass_handlers,
        collections: &collections,
        event_handlers: &event_handlers,
    };

    for (crate_name, path, rel) in &pkg_prod_files {
        let (source, parsed) = ast_cache.get(path).unwrap();
        scan_parsed_source(crate_name, rel, source, parsed, &scan_ctx, &mut findings);
    }

    let allowlist_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/arch_gate_allowlist.tsv");
    let allowlist = load_arch_allowlist(&allowlist_path);

    let mut missing = Vec::new();
    let mut grown = Vec::new();
    let mut tighten = Vec::new();
    for ((rule, target), &count) in &findings {
        match allowlist.get(&(rule.clone(), target.clone())) {
            None => missing.push(format!("{rule}\t{target}\t{count}")),
            Some(&cap) if count > cap => {
                grown.push(format!("{rule}\t{target}: стало {count} > потолка {cap}"));
            }
            Some(&cap) if count < cap => {
                tighten.push(format!(
                    "{rule}\t{target}: снизилось до {count} (потолок {cap}) — обнови arch_gate_allowlist.tsv"
                ));
            }
            Some(_) => {}
        }
    }

    let stale: Vec<String> = allowlist
        .keys()
        .filter(|key| !findings.contains_key(*key))
        .map(|(rule, target)| format!("{rule}\t{target} — нарушение устранено, удали строку"))
        .collect();

    assert!(
        missing.is_empty() && grown.is_empty() && tighten.is_empty() && stale.is_empty(),
        "архитектурный гейт (Clean/PoEAA/SSOT) нарушен.\n\
         \nНовые нарушения (запрещены; не добавляй в allowlist без архитектурного решения):\n{}\
         \nРост существующего долга выше потолка:\n{}\
         \nДолг снизился — затяни храповик в arch_gate_allowlist.tsv:\n{}\
         \nУстранённые строки — удали из arch_gate_allowlist.tsv:\n{}\n",
        missing.join("\n"),
        grown.join("\n"),
        tighten.join("\n"),
        stale.join("\n"),
    );
}

// ---------------------------------------------------------------------------
// Detector self-tests
// ---------------------------------------------------------------------------

fn scan_snippet(
    crate_name: &str,
    rel: &str,
    source: &str,
    ctx: &ScanContext<'_>,
    out: &mut GateFindings,
) {
    let parsed = ParsedSource::File(syn::parse_file(source).expect("valid Rust snippet"));
    scan_parsed_source(crate_name, rel, source, &parsed, ctx, out);
}

#[test]
fn g1_detector_enforces_monotonic_layer_dag_and_discovers_nested_packages() {
    let meta = serde_json::json!({
        "packages": [
            {
                "name": "stdx",
                "manifest_path": "/ws/crates/stdx/Cargo.toml",
                "dependencies": [
                    {"name": "paths", "kind": null},
                    {"name": "syntax", "kind": null}
                ]
            },
            {
                "name": "syntax",
                "manifest_path": "/ws/crates/syntax/Cargo.toml",
                "dependencies": [
                    {"name": "cfg-types", "kind": null},
                    {"name": "bsl-conventions", "kind": null},
                    {"name": "base-db", "kind": "dev"}
                ]
            },
            {
                "name": "hir-ty",
                "manifest_path": "/ws/crates/hir-ty/Cargo.toml",
                "dependencies": [
                    {"name": "vcs", "kind": null},
                    {"name": "ide-db", "kind": null}
                ]
            },
            {
                "name": "sdbl-hir",
                "manifest_path": "/ws/crates/sdbl-hir/Cargo.toml",
                "dependencies": [
                    {"name": "base-db", "kind": null}
                ]
            },
            {
                "name": "html-parser",
                "manifest_path": "/ws/crates/bsl-platform/tools/html-parser/Cargo.toml",
                "dependencies": [],
                "targets": [
                    {"kind": ["lib"], "src_path": "/ws/crates/bsl-platform/tools/html-parser/src/lib.rs"},
                    {"kind": ["test"], "src_path": "/ws/crates/bsl-platform/tools/html-parser/tests/int.rs"}
                ]
            },
            {
                "name": "bsl-analyzer",
                "manifest_path": "/ws/crates/bsl-analyzer/Cargo.toml",
                "dependencies": [
                    {"name": "notify", "kind": null},
                    {"name": "bsl-types", "rename": "types_alias", "kind": null, "features": ["test-support"]},
                    {"name": "bsl-conventions", "kind": "dev", "features": ["test-support"]}
                ],
                "features": {
                    "default": ["test-support"],
                    "extra": ["types_alias/test-support"],
                    "dev-only": ["bsl-conventions/test-support"],
                    "test-support": ["types_alias/test-support"]
                }
            },
            {
                "name": "bsl-conventions",
                "manifest_path": "/ws/crates/bsl-conventions/Cargo.toml",
                "dependencies": [
                    {"name": "serde", "rename": "test-support", "kind": null, "optional": true}
                ],
                "features": {
                    "default": ["test-support/derive"],
                    "weak-only": ["test-support?/derive"],
                    "test-support": ["dep:test-support"]
                }
            },
            {
                "name": "test-fixture",
                "manifest_path": "/ws/crates/test-fixture/Cargo.toml",
                "dependencies": [
                    {"name": "bsl-types", "kind": null, "features": ["test-support"]}
                ]
            },
            {
                "name": "brand-new-crate",
                "manifest_path": "/ws/crates/brand-new-crate/Cargo.toml",
                "dependencies": []
            }
        ]
    });
    let packages = parse_cargo_metadata_packages(&meta);
    assert!(
        packages.iter().any(|p| p.name == "html-parser"
            && p.prod_target_roots
                == vec![PathBuf::from("/ws/crates/bsl-platform/tools/html-parser/src/lib.rs")]),
        "nested workspace package must keep only production target roots (excluding tests)"
    );

    let mut findings = GateFindings::new();
    let unclassified = check_layer_graph(&packages, &mut findings);

    assert_eq!(unclassified, vec!["brand-new-crate"]);
    assert_eq!(findings.get(&("g1_crate_layer_dag".into(), "stdx->paths".into())), Some(&1));
    assert_eq!(findings.get(&("g1_crate_layer_dag".into(), "stdx->syntax".into())), Some(&1));
    assert_eq!(findings.get(&("g1_crate_layer_dag".into(), "syntax->cfg-types".into())), Some(&1));
    assert_eq!(
        findings.get(&("g1_crate_layer_dag".into(), "syntax->bsl-conventions".into())),
        Some(&1)
    );
    assert_eq!(findings.get(&("g1_crate_layer_dag".into(), "hir-ty->vcs".into())), Some(&1));
    assert_eq!(findings.get(&("g1_crate_layer_dag".into(), "hir-ty->ide-db".into())), Some(&1));
    assert_eq!(findings.get(&("g1_crate_layer_dag".into(), "sdbl-hir->base-db".into())), Some(&1));
    assert_eq!(
        findings.get(&("g1_crate_layer_dag".into(), "bsl-analyzer->notify".into())),
        Some(&1)
    );
    assert_eq!(
        findings
            .get(&("g2_testing_in_prod".into(), "bsl-analyzer->bsl-types[test-support]".into())),
        Some(&1)
    );
    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "bsl-analyzer[feature:default]".into())),
        Some(&1)
    );
    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "bsl-analyzer[feature:extra]".into())),
        Some(&1)
    );
    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "bsl-conventions[feature:default]".into())),
        Some(&1)
    );
    assert_eq!(
        findings
            .get(&("g2_testing_in_prod".into(), "test-fixture->bsl-types[test-support]".into())),
        Some(&1)
    );
    assert_eq!(
        findings.len(),
        13,
        "dev-only feature targets, weak optional dep features, and own test-support feature must not fire: {findings:?}"
    );
}

#[test]
fn g2_g3_g4_detectors_handle_scoping_macros_globs_and_positional_debug_locale() {
    let mut findings = GateFindings::new();
    let empty = BTreeSet::new();
    let empty_ctx = ScanContext {
        file_check_handlers: &empty,
        single_pass_handlers: &empty,
        collections: &empty,
        event_handlers: &empty,
    };

    // Lexical `use` scoping, expression-level #[cfg(test)], watcher constructor separation,
    // and aliased `platform_help` calls.
    scan_snippet(
        "ide",
        "crates/ide/src/bad.rs",
        r#"
use bsl_platform::PlatformData as Data;
use bsl_types::testing::*;
use line_index::LineIndex as Index;
use notify::Watcher;
use platform_help::bootstrap;
pub fn f(db: &mut dyn RootDatabase) {
    let _ = bsl_types::testing::InMemoryDb::new();
    let _ = db.as_any().downcast_ref::<ide_db::RootDatabaseImpl>();
    let _ = db.as_any().downcast_mut::<RootDatabaseImpl>();
    let _ = Data::instance();
    let _ = notify::RecommendedWatcher::new(|_| {}, Default::default());
    let _ = notify::RecommendedWatcher::new(|_| {}, Default::default());
    let _ = bootstrap(None, root);
    let _ = bootstrap(None, root);
    #[cfg(test)]
    {
        let _ = line_index::LineIndex::new("ignored_in_test_block");
    }
}
pub fn shadow() {
    use std::string::String as Index;
    let _ = Index::new();
}
pub fn after_shadow() {
    let platform_help = "local_var_not_crate";
    let _ = platform_help;
    let _ = Index::new("counted");
}
#[tokio::test(flavor = "multi_thread")]
async fn ignored_async_test() {
    let _ = Data::instance();
    let _ = Index::new("a");
}
"#,
        &empty_ctx,
        &mut findings,
    );

    // stdx declaration of test-only function must be caught even with zero call sites.
    scan_snippet(
        "stdx",
        "crates/stdx/src/read_gate.rs",
        "pub fn unmarked_raw_reads(_: &std::path::Path, _: &[&str]) -> Vec<String> { Vec::new() }",
        &empty_ctx,
        &mut findings,
    );

    // Unused testing import in nested crate `html-parser` (Runtime layer: `.to_lowercase()` allowed).
    scan_snippet(
        "html-parser",
        "crates/bsl-platform/tools/html-parser/src/scraper_parser.rs",
        "use bsl_types::testing::RootConfigCtx;\npub fn f(s: &str) -> String { s.to_lowercase() }\n",
        &empty_ctx,
        &mut findings,
    );

    // Macro descent in Domain/Semantic (`matches!(value.to_lowercase()...)`).
    scan_snippet(
        "bsl-platform",
        "crates/bsl-platform/src/global_catalog.rs",
        r#"pub fn check(value: &str) -> bool { matches!(value.to_lowercase().as_str(), "none") }"#,
        &empty_ctx,
        &mut findings,
    );

    // Positional / named / `.as_str()` / `self.locale` / `.starts_with()` Debug-locale dispatch checks.
    scan_snippet(
        "bsl-types",
        "crates/bsl-types/src/bad.rs",
        r#"
pub struct C { pub locale: stdx::Locale }
impl C { pub fn en(&self) -> bool { format!("{:?}", self.locale) == "En" } }
pub fn f(locale: stdx::Locale, err: &str, msg: &str) -> bool {
    let _ok = format!("{}: {:?}", locale, err) == msg;
    let _str = stringify!(err.to_lowercase());
    let a = format!("{locale:?}") == "En";
    let b = format!("{:?}", locale) == "En";
    let c = format!("{locale:?}").as_str() == "En";
    let d = match format!("{locale:#?}").as_str() { "En" => true, _ => false };
    let e = matches!(format!("{1:?} {0}", err, locale).as_str(), "En");
    let g = format!("{locale:?}").starts_with("En");
    a || b || c || d || e || g
}
struct S { #[cfg(test)] label: String }
fn make() -> S { S { #[cfg(test)] label: "ABC".to_lowercase() } }
"#,
        &empty_ctx,
        &mut findings,
    );

    // Chained `use` imports + `TypeKernelDb` + `matches!` pattern paths in `body/lower`.
    scan_snippet(
        "hir-def",
        "crates/hir-def/src/body/lower/probe.rs",
        r#"
use salsa as sa;
use sa::Database as Db;
pub fn probe(_: &dyn Db, _: &dyn bsl_types::intern::TypeKernelDb, cat: u8) -> bool {
    matches!(cat, bsl_platform::security::Category::OsUsers | bsl_platform::security::Category::Internet)
}
"#,
        &empty_ctx,
        &mut findings,
    );

    // Glob import `use notify::*;` + trait constructor `Watcher::new(...)`,
    // whereas `use notify::event::*; local::Watcher::new()` must NOT fire.
    scan_snippet(
        "ide",
        "crates/ide/src/glob_watch.rs",
        "use notify::*;\npub fn f() { let _ = Watcher::new(|_| {}, Default::default()); }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "mcp-server",
        "crates/mcp-server/src/event_glob.rs",
        "use notify::event::*;\nmod local { pub struct Watcher; impl Watcher { pub fn new() -> Self { Self } } }\npub fn f() { let _ = local::Watcher::new(); }\n",
        &empty_ctx,
        &mut findings,
    );

    // Anonymous trait imports (`as _`) must not overwrite each other; inner block aliasing
    // must not shadow the crate prefix of an outer `use`.
    scan_snippet(
        "hir-def",
        "crates/hir-def/src/body/lower/anon.rs",
        "use base_db::SourceDatabase as _;\nuse std::fmt::Write as _;\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "hir-def",
        "crates/hir-def/src/body/lower/shadow.rs",
        "use bsl_platform::security::Category;\npub fn f() { use std::fmt as bsl_platform; let _ = bsl_platform::Error; let _ = Category::OsUsers; }\n",
        &empty_ctx,
        &mut findings,
    );

    // `format!("{locale:?}").starts_with("En") == true` must count once (not twice),
    // while `.as_bytes() == b"En"` still counts, conditional duplicate `use` aliases preserve
    // forbidden branches, downcast resolves aliases, and `#![cfg(test)]` files are skipped.
    scan_snippet(
        "ide",
        "crates/ide/src/single_debug_locale.rs",
        "pub fn f(locale: stdx::Locale) -> bool { format!(\"{locale:?}\").starts_with(\"En\") == true }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/bytes_debug_locale.rs",
        "pub fn en(locale: stdx::Locale) -> bool { format!(\"{locale:?}\").as_bytes() == b\"En\" }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "hir-def",
        "crates/hir-def/src/body/lower/conditional.rs",
        "#[cfg(unix)] use base_db::SourceDatabase as Context;\n#[cfg(not(unix))] use std::fmt::Debug as Context;\npub fn probe(_: &dyn Context) {}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-analyzer",
        "crates/bsl-analyzer/src/aliased_downcast.rs",
        "use ide::RootDatabaseImpl as Db;\npub fn f(x: &dyn std::any::Any) -> bool { x.downcast_ref::<Db>().is_some() }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-metadata",
        "crates/bsl-metadata/src/inner_cfg_test.rs",
        "#![cfg(test)]\npub fn probe(s: &str) -> String { s.to_lowercase() }\n",
        &empty_ctx,
        &mut findings,
    );
    // Identity crate import among cfg alternatives, `super::` resolution, `macro_rules!` body,
    // and `#[cfg(any(test))]`.
    scan_snippet(
        "hir-def",
        "crates/hir-def/src/body/lower/conditional_crate.rs",
        "#[cfg(not(unix))] use std::fmt as bsl_platform;\n#[cfg(unix)] use bsl_platform;\n#[cfg(unix)] pub fn probe() { let _ = bsl_platform::security::registry(); }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/super_alias.rs",
        "use platform_help::bootstrap;\npub fn a() { let _ = bootstrap(None, root); }\nmod inner { pub fn b() { let _ = super::bootstrap(None, root); } }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/macro_def.rs",
        "macro_rules! m { () => { bsl_types::testing::InMemoryDb::new() } }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-metadata",
        "crates/bsl-metadata/src/any_test.rs",
        "#[cfg(any(test))]\nmod tests { fn t(s: &str) -> String { s.to_lowercase() } }\n",
        &empty_ctx,
        &mut findings,
    );
    // `#[cfg(test)]` fn parameter and local `self::platform_help` submodule must NOT fire.
    scan_snippet(
        "ide",
        "crates/ide/src/cfg_param.rs",
        "pub fn prod(#[cfg(test)] _p: &bsl_types::testing::InMemoryDb) {}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-analyzer",
        "crates/bsl-analyzer/src/bin/cli/mod.rs",
        "pub mod platform_help;\npub use self::platform_help::PlatformHelpCommand;\n",
        &empty_ctx,
        &mut findings,
    );
    // Multi-level `super::super::` and `super::` through `use super::*;`, conditional crate
    // re-export whose sibling branch doesn't fire the forbidden rule, and `#[cfg(test)]`
    // generic call expression with process-ref comment.
    scan_snippet(
        "ide",
        "crates/ide/src/deep_super.rs",
        "use platform_help::bootstrap;\nuse line_index::LineIndex as Idx;\nmod outer {\n    use super::*;\n    mod inner {\n        pub fn a() { let _ = super::bootstrap(None, root); }\n        pub fn b() { let _ = super::super::bootstrap(None, root); }\n        pub fn c() { let _ = super::super::Idx::new(\"x\"); }\n    }\n}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/cfg_crate_reexport.rs",
        "#[cfg(windows)] pub use platform_help as Backend;\n#[cfg(not(windows))] pub use std::fmt::Error as Backend;\n#[cfg(not(windows))] pub fn make() -> Backend { Backend }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/deep_glob.rs",
        "use line_index::LineIndex as Idx;\nmod outer {\n    mod inner {\n        use super::super::*;\n        pub fn a() { let _ = Idx::new(\"x\"); }\n    }\n}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "hir-def",
        "crates/hir-def/src/body/lower/cfg_prefix.rs",
        "#[cfg(windows)] pub use ::bsl_platform::capability;\n#[cfg(not(windows))] pub use std::fmt as bsl_platform;\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/local_not_test_alias.rs",
        "mod real { pub fn run() {} }\n#[cfg(not(test))] use self::real as platform_help;\n#[cfg(not(test))] pub fn f() { platform_help::run(); }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "hir-ty",
        "crates/hir-ty/src/macro_reexport.rs",
        "macro_rules! expose { () => { pub use bsl_types::testing::InMemoryDb as Db; }; }\nexpose!();\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-analyzer",
        "crates/bsl-analyzer/src/cfg_glob_probe.rs",
        "#[cfg(unix)] use std::fmt as platform_help;\nmod child {\n    #[cfg(not(unix))] use super::*;\n    #[cfg(unix)] pub fn f(p: &std::path::Path) { platform_help::bootstrap(None, p); }\n}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/complementary_super_glob.rs",
        "pub use std::fmt as platform_help;\nmod child {\n    #[cfg(unix)] use super::*;\n    #[cfg(not(unix))] use std::io as platform_help;\n    pub fn run(_: platform_help::Error) {}\n}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-types",
        "crates/bsl-types/src/cfg_if_ast.rs",
        "cfg_if::cfg_if! { if #[cfg(test)] { fn mock(s: &str) -> String { s.to_lowercase() } } else { fn fold(s: &str) -> String { s.to_lowercase() } } }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-types",
        "crates/bsl-types/src/cfg_if_expr.rs",
        "fn fold(s: &str) -> String { cfg_if::cfg_if! { if #[cfg(test)] { String::new() } else { s.to_lowercase() } } }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/cfg_guards.rs",
        "#[cfg(unix)] pub use std::fmt as platform_help;\n#[cfg(unix)] mod child {\n    #[cfg(debug_assertions)] use super::*;\n    #[cfg(debug_assertions)] pub fn run(_: platform_help::Error) {}\n}\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/cfg_if_branch_guard.rs",
        "#[cfg(unix)] use std::fmt as platform_help;\nfn f() -> std::fmt::Error { cfg_if::cfg_if! { if #[cfg(unix)] { platform_help::Error } else { std::fmt::Error } } }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/cfg_test_generic_comment.rs",
        "pub fn prod() { #[cfg(test)] foo::<A, B>(/* PR #42 */ x); }\n",
        &empty_ctx,
        &mut findings,
    );
    scan_snippet(
        "mcp-server",
        "crates/mcp-server/src/bad_process_platform.rs",
        "fn f() { let _ = bsl_platform::ProcessPlatform::instance(); }\n",
        &empty_ctx,
        &mut findings,
    );
    // Expression-only `include!` file (`ParsedSource::Expr`) must still be scanned for AST & G6.
    let expr_src = "\"ABC\".to_lowercase() /* PR #42 */";
    let expr_parsed = ParsedSource::Expr(Box::new(syn::parse_str::<syn::Expr>(expr_src).unwrap()));
    scan_parsed_source(
        "bsl-metadata",
        "crates/bsl-metadata/src/fold_expr.rs",
        expr_src,
        &expr_parsed,
        &empty_ctx,
        &mut findings,
    );

    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "crates/ide/src/bad.rs".into())),
        Some(&2),
        "must catch both `use bsl_types::testing::*` and `bsl_types::testing::InMemoryDb::new()`"
    );
    assert_eq!(
        findings.get(&(
            "g2_testing_in_prod".into(),
            "crates/bsl-platform/tools/html-parser/src/scraper_parser.rs".into()
        )),
        Some(&1),
        "unused forbidden testing import in nested crate must fire"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-platform/tools/html-parser/src/scraper_parser.rs".into()
        )),
        None,
        "html-parser is Runtime, not Domain"
    );
    assert_eq!(
        findings.get(&("g2_stdx_no_test_internals".into(), "crates/stdx/src/read_gate.rs".into())),
        Some(&1)
    );
    assert_eq!(
        findings.get(&("g3_no_db_downcast".into(), "crates/ide/src/bad.rs".into())),
        Some(&2)
    );
    assert_eq!(
        findings.get(&("g3_no_platform_singleton".into(), "crates/ide/src/bad.rs".into())),
        Some(&1)
    );
    assert_eq!(
        findings.get(&(
            "g3_no_platform_singleton".into(),
            "crates/mcp-server/src/bad_process_platform.rs".into()
        )),
        Some(&1)
    );
    assert_eq!(
        findings.get(&("g3_single_watcher".into(), "crates/ide/src/bad.rs".into())),
        Some(&2),
        "counts watcher constructors only, not `use notify::Watcher`"
    );
    assert_eq!(
        findings.get(&("g3_single_help_bootstrap".into(), "crates/ide/src/bad.rs".into())),
        Some(&2),
        "each aliased `platform_help` call counts independently of `use`"
    );
    assert_eq!(
        findings.get(&("g5_line_index_new_in_ide".into(), "crates/ide/src/bad.rs".into())),
        Some(&1),
        "#[cfg(test)] block and local String shadow ignored; outer alias still caught"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-platform/src/global_catalog.rs".into()
        )),
        Some(&1),
        "must descend into `matches!` macro arguments"
    );
    assert_eq!(
        findings.get(&("g4_no_debug_locale_dispatch".into(), "crates/bsl-types/src/bad.rs".into())),
        Some(&7),
        "positional `format!(\"{{}}: {{:?}}\", locale, err) == msg` must NOT fire; all 7 Debug-locale forms must fire"
    );
    assert_eq!(
        findings
            .get(&("g4_no_to_lowercase_in_domain".into(), "crates/bsl-types/src/bad.rs".into())),
        None,
        "stringify!(...) and #[cfg(test)] field initializers must not fire"
    );
    assert_eq!(
        findings.get(&("g4_lower_no_db".into(), "crates/hir-def/src/body/lower/probe.rs".into())),
        Some(&2),
        "chained `use salsa as sa; use sa::Database as Db;` and `TypeKernelDb` must both fire"
    );
    assert_eq!(
        findings.get(&(
            "g4_lower_platform_ratchet".into(),
            "crates/hir-def/src/body/lower/probe.rs".into()
        )),
        Some(&2),
        "both pattern paths in `matches!` must be counted"
    );
    assert_eq!(
        findings.get(&("g3_single_watcher".into(), "crates/ide/src/glob_watch.rs".into())),
        Some(&1),
        "`use notify::*; Watcher::new(...)` must fire"
    );
    assert_eq!(
        findings.get(&("g3_single_watcher".into(), "crates/mcp-server/src/event_glob.rs".into())),
        None,
        "`use notify::event::*; local::Watcher::new()` must not fire"
    );
    assert_eq!(
        findings.get(&("g4_lower_no_db".into(), "crates/hir-def/src/body/lower/anon.rs".into())),
        Some(&1),
        "anonymous `use base_db::SourceDatabase as _;` must not be overwritten by later `as _`"
    );
    assert_eq!(
        findings.get(&(
            "g4_lower_platform_ratchet".into(),
            "crates/hir-def/src/body/lower/shadow.rs".into()
        )),
        Some(&1),
        "inner `use std::fmt as bsl_platform` must not shadow outer `Category` import"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_debug_locale_dispatch".into(),
            "crates/ide/src/single_debug_locale.rs".into()
        )),
        Some(&1),
        "`.starts_with(\"En\") == true` must count as 1, not 2"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_debug_locale_dispatch".into(),
            "crates/ide/src/bytes_debug_locale.rs".into()
        )),
        Some(&1),
        "`format!(\"{{locale:?}}\").as_bytes() == b\"En\"` must fire"
    );
    assert_eq!(
        findings
            .get(&("g4_lower_no_db".into(), "crates/hir-def/src/body/lower/conditional.rs".into())),
        Some(&1),
        "conditional duplicate `use` aliases must preserve forbidden candidates"
    );
    assert_eq!(
        findings.get(&(
            "g3_no_db_downcast".into(),
            "crates/bsl-analyzer/src/aliased_downcast.rs".into()
        )),
        Some(&1),
        "downcast_ref::<Db>() through alias must fire"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-metadata/src/inner_cfg_test.rs".into()
        )),
        None,
        "file with `#![cfg(test)]` must be skipped"
    );
    assert_eq!(
        findings.get(&(
            "g4_lower_platform_ratchet".into(),
            "crates/hir-def/src/body/lower/conditional_crate.rs".into()
        )),
        Some(&1),
        "identity crate import `#[cfg(unix)] use bsl_platform;` must be preserved among cfg alternatives"
    );
    assert_eq!(
        findings.get(&("g3_single_help_bootstrap".into(), "crates/ide/src/super_alias.rs".into())),
        Some(&2),
        "`super::bootstrap` in child inline module must resolve via parent scope"
    );
    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "crates/ide/src/macro_def.rs".into())),
        Some(&1),
        "forbidden call inside `macro_rules!` transcriber must be caught"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-metadata/src/any_test.rs".into()
        )),
        None,
        "`#[cfg(any(test))]` must be treated as test-only"
    );
    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "crates/ide/src/cfg_param.rs".into())),
        None,
        "`#[cfg(test)]` parameter must be ignored"
    );
    assert_eq!(
        findings.get(&(
            "g3_single_help_bootstrap".into(),
            "crates/bsl-analyzer/src/bin/cli/mod.rs".into()
        )),
        None,
        "local `self::platform_help` submodule must not be misread as external `platform_help` crate"
    );
    assert_eq!(
        findings.get(&("g3_single_help_bootstrap".into(), "crates/ide/src/deep_super.rs".into())),
        Some(&2),
        "`super::bootstrap` via `use super::*;` and `super::super::bootstrap` must both resolve"
    );
    assert_eq!(
        findings.get(&("g5_line_index_new_in_ide".into(), "crates/ide/src/deep_super.rs".into())),
        Some(&1),
        "`super::super::Idx::new` must resolve through nested modules"
    );
    assert_eq!(
        findings.get(&(
            "g3_single_help_bootstrap".into(),
            "crates/ide/src/cfg_crate_reexport.rs".into()
        )),
        Some(&1),
        "unused forbidden `#[cfg]` re-export must not be cleared by non-firing sibling branch"
    );
    assert_eq!(
        findings.get(&("g5_line_index_new_in_ide".into(), "crates/ide/src/deep_glob.rs".into())),
        Some(&1),
        "`use super::super::*;` must inherit ancestor scope aliases"
    );
    assert_eq!(
        findings.get(&(
            "g4_lower_platform_ratchet".into(),
            "crates/hir-def/src/body/lower/cfg_prefix.rs".into()
        )),
        Some(&1),
        "leading `::` and cfg-gated shadowing must preserve forbidden crate import root"
    );
    assert_eq!(
        findings.get(&(
            "g3_single_help_bootstrap".into(),
            "crates/ide/src/local_not_test_alias.rs".into()
        )),
        None,
        "`#[cfg(not(test))]` local alias is unconditionally present in prod builds"
    );
    assert_eq!(
        findings.get(&("g2_testing_in_prod".into(), "crates/hir-ty/src/macro_reexport.rs".into())),
        Some(&1),
        "`pub use` inside parsed `macro_rules!` body must be collected and checked"
    );
    assert_eq!(
        findings.get(&(
            "g3_single_help_bootstrap".into(),
            "crates/bsl-analyzer/src/cfg_glob_probe.rs".into()
        )),
        Some(&1),
        "cfg-gated `use super::*` must not hide external crate path in complementary cfg branch"
    );
    assert_eq!(
        findings.get(&(
            "g3_single_help_bootstrap".into(),
            "crates/ide/src/complementary_super_glob.rs".into()
        )),
        None,
        "complementary `#[cfg(unix)] use super::*;` + `#[cfg(not(unix))] use std::io as platform_help;` covers all builds"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-types/src/cfg_if_ast.rs".into()
        )),
        Some(&1),
        "production branch of `cfg_if!` must be checked by AST gates while test branch is skipped"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-types/src/cfg_if_expr.rs".into()
        )),
        Some(&1),
        "expression/statement branch of `cfg_if!` must be checked by AST gates"
    );
    assert_eq!(
        findings.get(&("g3_single_help_bootstrap".into(), "crates/ide/src/cfg_guards.rs".into())),
        None,
        "jointly active nested `#[cfg]` atoms must satisfy intersected alias+glob guard"
    );
    assert_eq!(
        findings.get(&(
            "g3_single_help_bootstrap".into(),
            "crates/ide/src/cfg_if_branch_guard.rs".into()
        )),
        None,
        "`cfg_if!` branch predicate must be active while checking branch body"
    );
    assert_eq!(
        findings.get(&(
            "g6_process_ref_comments".into(),
            "crates/ide/src/cfg_test_generic_comment.rs".into()
        )),
        None,
        "comment inside `#[cfg(test)]` generic call expression must be excluded via syn spans"
    );
    assert_eq!(
        findings.get(&(
            "g4_no_to_lowercase_in_domain".into(),
            "crates/bsl-metadata/src/fold_expr.rs".into()
        )),
        Some(&1),
        "expression-only include! file must be scanned for G4"
    );
    assert_eq!(
        findings.get(&(
            "g6_process_ref_comments".into(),
            "crates/bsl-metadata/src/fold_expr.rs".into()
        )),
        Some(&1),
        "expression-only include! file must be scanned for G6"
    );
}

#[test]
fn g5_g6_detectors_handle_bilingual_tables_independent_consts_char_quotes_and_mod_paths() {
    let mut file_checks = BTreeSet::new();
    let dispatch_src = syn::parse_file(
        "fn f() { run(handlers::unused_parameters::check); handlers::from_lib::check(ctx); }",
    )
    .unwrap();
    collect_dispatched_handlers_syn(&dispatch_src, "check", &mut file_checks);

    let mut single_pass = BTreeSet::new();
    let sp_src = syn::parse_file(
        "fn f() { handlers::bad_sp::check_node(node, acc, ctx); #[cfg(test)] { let _ = handlers::test_only_sp::check_node; } }",
    )
    .unwrap();
    collect_dispatched_handlers_syn(&sp_src, "check_node", &mut single_pass);
    assert!(
        !single_pass.contains("test_only_sp"),
        "#[cfg(test)] block inside production fn must not register single_pass handler"
    );

    // Load authoritative vocabularies directly from `bsl-metadata` and `bsl-platform`.
    let collections = authoritative_mdo_collections();
    let event_handlers = authoritative_platform_event_handlers();

    let scan_ctx = ScanContext {
        file_check_handlers: &file_checks,
        single_pass_handlers: &single_pass,
        collections: &collections,
        event_handlers: &event_handlers,
    };
    let mut findings = GateFindings::new();
    scan_snippet(
        "ide-diagnostics",
        "crates/ide-diagnostics/src/handlers/unused_parameters/helper.rs",
        r#"
const QUOTE: char = '"';
// Tracked in PR2: and §4.E follow-up; algorithm Phase A is fine.
pub fn helper(ctx: &DiagnosticsContext) {
    let _ = ctx.method_docs(id);
    let _ = ctx.arg_diagnostics_of(owner);
}
pub fn check_body(ctx: &BodyContext) {
    let _ = ctx.method_cfg(id);
}
"#,
        &scan_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide-diagnostics",
        "crates/ide-diagnostics/src/handlers/bad_sp.rs",
        "pub fn check_node(n: &SyntaxNode) { for _ in n.descendants() {} }",
        &scan_ctx,
        &mut findings,
    );
    // Two independent const tables inside a `match` (one EN, one RU) must count as 2.
    scan_snippet(
        "bsl-search",
        "crates/bsl-search/src/two_tables.rs",
        r#"
pub fn f(b: bool) {
    match b {
        true => {
            const A: &[&str] = &["Catalogs", "Documents", "Enums", "Tasks"];
            let _ = A;
        }
        false => {
            const B: &[&str] = &["Справочники", "Документы", "Перечисления", "Задачи"];
            let _ = B;
        }
    }
}
"#,
        &scan_ctx,
        &mut findings,
    );

    // Verify each G6 table container independently so no missed path can hide behind
    // another path's double-count (including tuple-initialized impl/trait consts, nested
    // row-array alias tables, closure-backed static with array/vec!, match scrutinee,
    // macro_rules! inside const, local `let` inside match arm, and matches!).
    let event_cases: &[(&str, &str)] = &[
        (
            "crates/ide-diagnostics/src/handlers/g6_const.rs",
            r#"const EVENTS: &[&str] = &["передзаписью", "beforewrite", "призаписи", "onwrite"];"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_static_closure_array.rs",
            r#"static LAZY: fn() -> [&'static str; 4] = || ["передзаписью", "beforewrite", "призаписи", "onwrite"];"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_static_closure_vec.rs",
            r#"static LAZY: fn() -> Vec<&'static str> = || vec!["передзаписью", "beforewrite", "призаписи", "onwrite"];"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_impl_tuple_const.rs",
            r#"struct Rule; impl Rule { const EVENTS: (&str, &str, &str, &str) = ("ПередЗаписью", "BeforeWrite", "ПриЗаписи", "OnWrite"); }"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_trait_tuple_const.rs",
            r#"trait Hook { const EVENTS: (&str, &str, &str, &str) = ("ПриОткрытии", "OnOpen", "ПередЗакрытием", "BeforeClose"); }"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_local_vec.rs",
            r#"pub fn check(n: &str) -> bool { vec!["передзаписью", "beforewrite", "призаписи", "onwrite"].contains(&n) }"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_match_scrutinee.rs",
            r#"pub fn idx(n: &str) -> usize { match ["ПриОткрытии", "OnOpen", "ПередЗакрытием", "BeforeClose"].iter().position(|&s| s == n) { Some(i) => i, None => 4 } }"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_matches_macro.rs",
            r#"pub fn check(n: &str) -> bool { matches!(n, "передзаписью" | "beforewrite" | "призаписи" | "onwrite") }"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_const_macro_rules.rs",
            r#"const EVENTS: [&str; 4] = { macro_rules! names { () => { ["ПриОткрытии", "OnOpen", "ПередЗакрытием", "BeforeClose"] } } names!() };"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_managed_en.rs",
            r#"const EVENTS: &[&str] = &["OnCreateAtServer", "OnReadAtServer", "OnWriteAtServer", "BeforeWriteAtServer"];"#,
        ),
        (
            "crates/ide-diagnostics/src/handlers/g6_client_form_events.rs",
            r#"const CLIENT_EVENTS: &[&str] = &["OnClick", "OnChange", "BeforeRowChange", "OnStartEdit"];"#,
        ),
    ];
    for &(rel, src) in event_cases {
        scan_snippet("ide-diagnostics", rel, src, &scan_ctx, &mut findings);
        assert_eq!(
            findings.get(&("g6_duplicate_platform_event_handler_table".into(), rel.into())),
            Some(&1),
            "{rel} must report exactly 1 duplicate event handler table"
        );
    }

    // Form.xml generic UI control words (`Selection`, `Tuning`, `Clearing`, `Creating`) are NOT
    // module event handler names and must not false-positive.
    scan_snippet(
        "bsl-metadata",
        "crates/bsl-metadata/src/form_layout.rs",
        r#"const LAYOUT: &[&str] = &["Selection", "Tuning", "Clearing", "Creating"];"#,
        &scan_ctx,
        &mut findings,
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_platform_event_handler_table".into(),
            "crates/bsl-metadata/src/form_layout.rs".into()
        )),
        None,
        "Form.xml UI control words must not be conflated with module event handlers"
    );

    // Core collection-table shapes: Recalculations + NFD normalization, tuple scrutinee,
    // LazyLock static, match with guards/arms, and independent sub-threshold arrays inside `fn`.
    scan_snippet(
        "ide",
        "crates/ide/src/recalc_and_nfd.rs",
        r#"const DIRS: &[(&str, &str)] = &[("CalculationRegisters", "РегистрыРасчета"), ("Recalculations", "Перерасче\u{0308}ты")];"#,
        &scan_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/tuple_scrutinee.rs",
        r#"fn f() -> bool { match ("Catalogs", "Documents", "Reports", "Tasks") { _ => true } }"#,
        &scan_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/lazy_and_match.rs",
        r#"fn ru(s: &str) -> Option<&'static str> { match s { n if n.eq_ignore_ascii_case("Catalogs") => Some("Справочники"), n if n.eq_ignore_ascii_case("Documents") => Some("Документы"), _ => None } } static TABLE: std::sync::LazyLock<Vec<(&str, &str)>> = std::sync::LazyLock::new(|| { let mut v = Vec::new(); v.push(("Catalogs", "Справочники")); v.push(("Documents", "Документы")); v });"#,
        &scan_ctx,
        &mut findings,
    );
    scan_snippet(
        "ide",
        "crates/ide/src/independent_fn_arrays.rs",
        r#"fn fill(src: &mut Vec<&'static str>, dst: &mut Vec<&'static str>) -> usize { let total = { let a = ["Catalogs", "Documents"]; src.extend(a); let b = ["Reports", "Tasks"]; dst.extend(b); src.len() + dst.len() }; total }"#,
        &scan_ctx,
        &mut findings,
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/ide/src/recalc_and_nfd.rs".into()
        )),
        Some(&1),
        "`Recalculations` and NFD-decomposed Russian names must match authoritative NFC names"
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/ide/src/tuple_scrutinee.rs".into()
        )),
        Some(&1),
        "tuple table in match scrutinee must be caught"
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/ide/src/lazy_and_match.rs".into()
        )),
        Some(&2),
        "bilingual match (guard + arm) and LazyLock static must each report 1"
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/ide/src/independent_fn_arrays.rs".into()
        )),
        None,
        "independent sub-threshold arrays inside a function body must not merge"
    );

    scan_snippet(
        "vfs-notify",
        "crates/vfs-notify/src/aliases.rs",
        r#"const ALIASES: &[(&str, &[&str])] = &[("ExternalDataProcessors", &["ВнешниеОбработки"]), ("ExternalReports", &["ВнешниеОтчеты", "ВнешниеОтчёты", "ВнешниеОтче\u{0308}ты"])];"#,
        &scan_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-search",
        "crates/bsl-search/src/mdo_all_matches.rs",
        r#"pub fn supported(dir: &str) -> bool { matches!(dir, "WebServices" | "HTTPServices" | "CommonForms" | "CommonCommands") }"#,
        &scan_ctx,
        &mut findings,
    );
    scan_snippet(
        "bsl-platform",
        "crates/bsl-platform/src/event_handlers.rs",
        r#"const EVENTS: &[&str] = &["передзаписью", "beforewrite", "призаписи", "onwrite"];"#,
        &scan_ctx,
        &mut findings,
    );

    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/vfs-notify/src/aliases.rs".into()
        )),
        Some(&1),
        "nested row-array alias table must be counted as 1 table, not split into sub-threshold rows"
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/bsl-search/src/mdo_all_matches.rs".into()
        )),
        Some(&1),
        "matches! over mdo_collections::ALL names outside bsl-metadata must be caught"
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_platform_event_handler_table".into(),
            "crates/bsl-platform/src/event_handlers.rs".into()
        )),
        None,
        "authoritative platform event handler tables inside bsl-platform must be allowed"
    );

    assert_eq!(
        findings.get(&(
            "g5_per_method_query_in_file_check".into(),
            "crates/ide-diagnostics/src/handlers/unused_parameters/helper.rs".into()
        )),
        Some(&2)
    );
    assert_eq!(
        findings.get(&(
            "g6_process_ref_comments".into(),
            "crates/ide-diagnostics/src/handlers/unused_parameters/helper.rs".into()
        )),
        Some(&1),
        "comment after char quote literal '\"' must still be scanned"
    );
    assert_eq!(
        findings.get(&(
            "g5_descendants_in_single_pass".into(),
            "crates/ide-diagnostics/src/handlers/bad_sp.rs".into()
        )),
        Some(&1)
    );
    assert_eq!(
        findings.get(&(
            "g6_duplicate_mdo_collection_table".into(),
            "crates/bsl-search/src/two_tables.rs".into()
        )),
        Some(&2),
        "two independent inner const tables (EN + RU) inside match must count as 2"
    );

    // Module edge classification: splits prod vs test declarations (including inline `#[cfg(test)]`
    // mods, `#[cfg(test)]` `include!`, and `#![cfg(test)]` files) without touching sibling prod files.
    let parsed_mod = syn::parse_file(
        "mod prod_child;\n#[cfg(test)] mod rename;\n#[cfg(test)] mod tests { mod helper; include!(\"extra.rs\"); }\nmod inner { #[path = \"fixture.rs\"] mod fixture; }\n",
    )
    .unwrap();
    let edges = collect_module_edges(Path::new("crates/ide/src/hover.rs"), false, &parsed_mod);
    assert_eq!(
        edges.prod,
        vec![
            PathBuf::from("crates/ide/src/hover/prod_child.rs"),
            PathBuf::from("crates/ide/src/hover/inner/fixture.rs"),
        ],
        "must follow only non-test production child modules: {:?}",
        edges.prod
    );
    assert_eq!(
        edges.test,
        vec![
            PathBuf::from("crates/ide/src/hover/rename.rs"),
            PathBuf::from("crates/ide/src/hover/tests/helper.rs"),
            PathBuf::from("crates/ide/src/extra.rs"),
        ],
        "test-only modules and includes must be recorded under `test`: {:?}",
        edges.test
    );
    let inner_cfg_test = syn::parse_file("#![cfg(test)]\nmod sub;\n").unwrap();
    let inner_edges =
        collect_module_edges(Path::new("crates/ide/src/t.rs"), false, &inner_cfg_test);
    assert!(inner_edges.prod.is_empty());
    assert_eq!(inner_edges.test, vec![PathBuf::from("crates/ide/src/t/sub.rs")]);
}
