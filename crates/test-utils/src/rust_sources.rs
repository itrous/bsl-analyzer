//! Shared `syn`-backed production Rust source discovery and test-region span extraction.
//!
//! Single source of truth for both `read_gate` and architectural gates (`arch_gate`):
//! - discovers production `.rs` files per package (combining `src/` walk with Cargo target
//!   roots, `#[path = "..."]`, `include!`, and macro-declared modules, while excluding files
//!   reachable only through `#[cfg(test)]` / `#![cfg(test)]`);
//! - extracts exact `#[cfg(test)]` / `#[test]` / `#[tokio::test]` byte ranges directly from
//!   `syn` + `proc_macro2::Span::byte_range()` so AST checks and comment scans agree 100%.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use syn::parse::discouraged::Speculative;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::production_source::comments_with_offsets;

/// Parsed production Rust source (full module file or expression-only `include!`).
pub enum ParsedSource {
    File(syn::File),
    Expr(Box<syn::Expr>),
}

/// Whether `attrs` marks a test-only item, statement, expression, field, parameter, or file
/// (`#[test]`, `#[tokio::test(...)]`, `#[cfg(test)]`, `#[cfg(feature = "test-support")]`,
/// `#[cfg(any(test, feature = "test-support"))]`, `#[cfg(all(..., test, ...))]`,
/// `#[cfg(any(test))]`).
///
/// `feature = "test-support"` is enforced to be dev-only by `arch_gate` (`g2_testing_in_prod`).
pub fn is_test_only_attrs(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let segs: Vec<String> = attr.path().segments.iter().map(|s| s.ident.to_string()).collect();
        let path_str = segs.join("::");
        if matches!(
            path_str.as_str(),
            "test" | "core::prelude::v1::test" | "std::prelude::v1::test" | "tokio::test"
        ) {
            return true;
        }
        attr.path().is_ident("cfg")
            && attr.parse_args::<syn::Meta>().is_ok_and(|meta| cfg_requires_test(&meta))
    })
}

fn cfg_requires_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::NameValue(nv) if nv.path.is_ident("feature") => matches!(
            &nv.value,
            syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. })
                if s.value() == "test-support"
        ),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| nested.iter().any(cfg_requires_test)),
        syn::Meta::List(list) if list.path.is_ident("any") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| !nested.is_empty() && nested.iter().all(cfg_requires_test)),
        _ => false,
    }
}

pub fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::ExternCrate(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::ForeignMod(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::TraitAlias(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

pub fn impl_item_attrs(item: &syn::ImplItem) -> &[syn::Attribute] {
    match item {
        syn::ImplItem::Const(i) => &i.attrs,
        syn::ImplItem::Fn(i) => &i.attrs,
        syn::ImplItem::Type(i) => &i.attrs,
        syn::ImplItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

pub fn trait_item_attrs(item: &syn::TraitItem) -> &[syn::Attribute] {
    match item {
        syn::TraitItem::Const(i) => &i.attrs,
        syn::TraitItem::Fn(i) => &i.attrs,
        syn::TraitItem::Type(i) => &i.attrs,
        syn::TraitItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

pub fn expr_attrs(expr: &syn::Expr) -> &[syn::Attribute] {
    match expr {
        syn::Expr::Array(e) => &e.attrs,
        syn::Expr::Assign(e) => &e.attrs,
        syn::Expr::Async(e) => &e.attrs,
        syn::Expr::Await(e) => &e.attrs,
        syn::Expr::Binary(e) => &e.attrs,
        syn::Expr::Block(e) => &e.attrs,
        syn::Expr::Break(e) => &e.attrs,
        syn::Expr::Call(e) => &e.attrs,
        syn::Expr::Cast(e) => &e.attrs,
        syn::Expr::Closure(e) => &e.attrs,
        syn::Expr::Const(e) => &e.attrs,
        syn::Expr::Continue(e) => &e.attrs,
        syn::Expr::Field(e) => &e.attrs,
        syn::Expr::ForLoop(e) => &e.attrs,
        syn::Expr::Group(e) => &e.attrs,
        syn::Expr::If(e) => &e.attrs,
        syn::Expr::Index(e) => &e.attrs,
        syn::Expr::Infer(e) => &e.attrs,
        syn::Expr::Let(e) => &e.attrs,
        syn::Expr::Lit(e) => &e.attrs,
        syn::Expr::Loop(e) => &e.attrs,
        syn::Expr::Macro(e) => &e.attrs,
        syn::Expr::Match(e) => &e.attrs,
        syn::Expr::MethodCall(e) => &e.attrs,
        syn::Expr::Paren(e) => &e.attrs,
        syn::Expr::Path(e) => &e.attrs,
        syn::Expr::Range(e) => &e.attrs,
        syn::Expr::RawAddr(e) => &e.attrs,
        syn::Expr::Reference(e) => &e.attrs,
        syn::Expr::Repeat(e) => &e.attrs,
        syn::Expr::Return(e) => &e.attrs,
        syn::Expr::Struct(e) => &e.attrs,
        syn::Expr::Try(e) => &e.attrs,
        syn::Expr::TryBlock(e) => &e.attrs,
        syn::Expr::Tuple(e) => &e.attrs,
        syn::Expr::Unary(e) => &e.attrs,
        syn::Expr::Unsafe(e) => &e.attrs,
        syn::Expr::While(e) => &e.attrs,
        syn::Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

pub fn stmt_attrs(stmt: &syn::Stmt) -> &[syn::Attribute] {
    match stmt {
        syn::Stmt::Local(l) => &l.attrs,
        syn::Stmt::Macro(m) => &m.attrs,
        syn::Stmt::Item(i) => item_attrs(i),
        syn::Stmt::Expr(e, _) => expr_attrs(e),
    }
}

pub fn normalize_rel_path(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match out.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    out.pop();
                }
                Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
                _ => out.push(c),
            },
            other => out.push(other),
        }
    }
    out
}

/// Macro names whose argument tokens are treated as opaque data (stringified, env/file
/// metadata, compile-time checks) rather than executable Rust items or expressions.
pub fn is_opaque_macro_ident(name: &str) -> bool {
    matches!(
        name,
        "stringify"
            | "include_str"
            | "include_bytes"
            | "env"
            | "option_env"
            | "concat"
            | "module_path"
            | "file"
            | "line"
            | "column"
            | "compile_error"
            | "cfg"
    )
}

/// Canonical non-trivial production `#[cfg(...)]` predicate key for `attrs`, ignoring
/// `#[cfg(not(test))]` (always true in production builds). Returns `None` if unconditionally
/// active in production.
pub fn prod_cfg_key(attrs: &[syn::Attribute]) -> Option<String> {
    let mut parts = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("cfg") {
            continue;
        }
        if let Ok(meta) = attr.parse_args::<syn::Meta>() {
            if cfg_always_true_in_prod(&meta) {
                continue;
            }
        }
        if let syn::Meta::List(list) = &attr.meta {
            let compact: String =
                list.tokens.to_string().chars().filter(|c| !c.is_whitespace()).collect();
            if !compact.is_empty() {
                parts.push(compact);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        parts.sort();
        parts.dedup();
        Some(parts.join("&&"))
    }
}
fn path_attr_value(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta {
            if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) = &nv.value {
                return Some(s.value());
            }
        }
    }
    None
}

/// Byte ranges in `source` covered by every test-only AST node (including all of its outer
/// attributes and preceding `///` doc comments, because `syn` parses `///` as `#[doc = "..."]`).
pub fn collect_test_byte_ranges(parsed: &ParsedSource) -> Vec<Range<usize>> {
    struct SpanCollector {
        ranges: Vec<Range<usize>>,
    }
    impl SpanCollector {
        fn record_node(&mut self, attrs: &[syn::Attribute], node_span: proc_macro2::Span) {
            let mut range = node_span.byte_range();
            for attr in attrs {
                let ar = attr.span().byte_range();
                range.start = range.start.min(ar.start);
                range.end = range.end.max(ar.end);
            }
            self.ranges.push(range);
        }

        fn visit_macro_body(&mut self, body: &ParsedMacroBody) {
            match body {
                ParsedMacroBody::Items(file) => {
                    for inner in &file.items {
                        self.visit_item(inner);
                    }
                }
                ParsedMacroBody::Stmts(stmts) => {
                    for stmt in stmts {
                        self.visit_stmt(stmt);
                    }
                }
                ParsedMacroBody::Exprs(exprs) => {
                    for expr in exprs {
                        self.visit_expr(expr);
                    }
                }
                _ => {}
            }
        }
    }
    impl<'ast> Visit<'ast> for SpanCollector {
        fn visit_item(&mut self, item: &'ast syn::Item) {
            let attrs = item_attrs(item);
            if is_test_only_attrs(attrs) {
                self.record_node(attrs, item.span());
                return;
            }
            visit::visit_item(self, item);
        }
        fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
            if is_test_only_attrs(&item.attrs) {
                self.record_node(&item.attrs, item.span());
                return;
            }
            if item.ident.is_some() {
                for body in parse_macro_rules_bodies(&item.mac) {
                    self.visit_macro_body(&body);
                }
                return;
            }
            self.visit_macro(&item.mac);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let last_name = mac.path.segments.last().map(|s| s.ident.to_string());
            if last_name.as_deref().is_some_and(is_opaque_macro_ident) {
                return;
            }
            if last_name.as_deref() == Some("cfg_if") {
                for branch in parse_cfg_if_branches(mac) {
                    if branch.is_test {
                        self.record_node(&[], branch.brace_span);
                    } else {
                        self.visit_macro_body(&branch.body);
                    }
                }
                return;
            }
            if let Ok(file) = mac.parse_body::<syn::File>() {
                for inner in &file.items {
                    self.visit_item(inner);
                }
                return;
            }
            visit::visit_macro(self, mac);
        }
        fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
            let attrs = impl_item_attrs(item);
            if is_test_only_attrs(attrs) {
                self.record_node(attrs, item.span());
                return;
            }
            visit::visit_impl_item(self, item);
        }
        fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
            let attrs = trait_item_attrs(item);
            if is_test_only_attrs(attrs) {
                self.record_node(attrs, item.span());
                return;
            }
            visit::visit_trait_item(self, item);
        }
        fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
            let attrs = stmt_attrs(stmt);
            if is_test_only_attrs(attrs) {
                self.record_node(attrs, stmt.span());
                return;
            }
            visit::visit_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'ast syn::Expr) {
            let attrs = expr_attrs(expr);
            if is_test_only_attrs(attrs) {
                self.record_node(attrs, expr.span());
                return;
            }
            visit::visit_expr(self, expr);
        }
        fn visit_arm(&mut self, arm: &'ast syn::Arm) {
            if is_test_only_attrs(&arm.attrs) {
                self.record_node(&arm.attrs, arm.span());
                return;
            }
            visit::visit_arm(self, arm);
        }
        fn visit_field(&mut self, field: &'ast syn::Field) {
            if is_test_only_attrs(&field.attrs) {
                self.record_node(&field.attrs, field.span());
                return;
            }
            visit::visit_field(self, field);
        }
        fn visit_variant(&mut self, variant: &'ast syn::Variant) {
            if is_test_only_attrs(&variant.attrs) {
                self.record_node(&variant.attrs, variant.span());
                return;
            }
            visit::visit_variant(self, variant);
        }
        fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
            if is_test_only_attrs(&fv.attrs) {
                self.record_node(&fv.attrs, fv.span());
                return;
            }
            visit::visit_field_value(self, fv);
        }
        fn visit_field_pat(&mut self, fp: &'ast syn::FieldPat) {
            if is_test_only_attrs(&fp.attrs) {
                self.record_node(&fp.attrs, fp.span());
                return;
            }
            visit::visit_field_pat(self, fp);
        }
        fn visit_pat_type(&mut self, pt: &'ast syn::PatType) {
            if is_test_only_attrs(&pt.attrs) {
                self.record_node(&pt.attrs, pt.span());
                return;
            }
            visit::visit_pat_type(self, pt);
        }
        fn visit_receiver(&mut self, r: &'ast syn::Receiver) {
            if is_test_only_attrs(&r.attrs) {
                self.record_node(&r.attrs, r.span());
                return;
            }
            visit::visit_receiver(self, r);
        }
        fn visit_bare_fn_arg(&mut self, arg: &'ast syn::BareFnArg) {
            if is_test_only_attrs(&arg.attrs) {
                self.record_node(&arg.attrs, arg.span());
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
                self.record_node(attrs, param.span());
                return;
            }
            visit::visit_generic_param(self, param);
        }
    }

    let mut collector = SpanCollector { ranges: Vec::new() };
    match parsed {
        ParsedSource::File(file) => {
            if is_test_only_attrs(&file.attrs) {
                collector.ranges.push(0..usize::MAX);
                return collector.ranges;
            }
            collector.visit_file(file);
        }
        ParsedSource::Expr(expr) => collector.visit_expr(expr),
    }
    collector.ranges
}

fn syn_file_prefix_len(source: &str, file: &syn::File) -> usize {
    let bom_len = if source.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    // `syn::parse_file` strips a leading UTF-8 BOM and `file.shebang` (keeping the trailing `\n`
    // in the slice passed to `proc-macro2`), so `Span` byte offsets start at `bom_len + shebang.len()`.
    bom_len + file.shebang.as_ref().map_or(0, String::len)
}

/// All `//` and `/* ... */` comments in `source` that lie outside every `syn`-identified
/// test-only AST node (so comment gates and AST gates use the exact same test boundaries).
pub fn production_comments_syn<'a>(source: &'a str, parsed: &ParsedSource) -> Vec<&'a str> {
    let test_ranges = collect_test_byte_ranges(parsed);
    if test_ranges.iter().any(|r| r.start == 0 && r.end == usize::MAX) {
        return Vec::new();
    }
    let base = match parsed {
        ParsedSource::File(file) => syn_file_prefix_len(source, file),
        ParsedSource::Expr(_) => 0,
    };
    comments_with_offsets(&source[base..])
        .into_iter()
        .filter(|(offset, _)| !test_ranges.iter().any(|r| r.contains(offset)))
        .map(|(_, text)| text)
        .collect()
}

/// Parsed Rust items/expressions/statements extracted from a macro body or `macro_rules!`
/// transcriber arm (shared between module-edge discovery and architectural AST checks).
pub enum ParsedMacroBody {
    Matches { scrutinee: Box<syn::Expr>, pat: Box<syn::Pat>, guard: Option<Box<syn::Expr>> },
    Exprs(Vec<syn::Expr>),
    Items(syn::File),
    Stmts(Vec<syn::Stmt>),
    Opaque,
}

/// Extract parseable Rust expressions/items/statements from `macro_rules! name { (...) => { ... }; }`
/// transcriber arms.
pub fn parse_macro_rules_bodies(mac: &syn::Macro) -> Vec<ParsedMacroBody> {
    mac.parse_body_with(|input: syn::parse::ParseStream<'_>| {
        let mut out = Vec::new();
        while !input.is_empty() {
            let _ = input.step(|cursor| match cursor.token_tree() {
                Some((_, next)) => Ok(((), next)),
                None => Err(cursor.error("eof")),
            });
            if !input.peek(syn::Token![=>]) {
                continue;
            }
            let _: syn::Token![=>] = input.parse()?;
            let content;
            if input.peek(syn::token::Brace) {
                let _ = syn::braced!(content in input);
            } else if input.peek(syn::token::Paren) {
                let _ = syn::parenthesized!(content in input);
            } else if input.peek(syn::token::Bracket) {
                let _ = syn::bracketed!(content in input);
            } else {
                break;
            }
            let fork_expr = content.fork();
            if let Ok(expr) = fork_expr.parse::<syn::Expr>() {
                if fork_expr.is_empty() {
                    out.push(ParsedMacroBody::Exprs(vec![expr]));
                } else if let Ok(file) = content.fork().parse::<syn::File>() {
                    if !file.items.is_empty() {
                        out.push(ParsedMacroBody::Items(file));
                    }
                } else if let Ok(stmts) = content.fork().call(syn::Block::parse_within) {
                    if !stmts.is_empty() {
                        out.push(ParsedMacroBody::Stmts(stmts));
                    }
                }
            } else if let Ok(file) = content.fork().parse::<syn::File>() {
                if !file.items.is_empty() {
                    out.push(ParsedMacroBody::Items(file));
                }
            } else if let Ok(stmts) = content.fork().call(syn::Block::parse_within) {
                if !stmts.is_empty() {
                    out.push(ParsedMacroBody::Stmts(stmts));
                }
            }
            while !content.is_empty() {
                let _ = content.step(|c| match c.token_tree() {
                    Some((_, next)) => Ok(((), next)),
                    None => Err(c.error("eof")),
                });
            }
            let _ = input.parse::<Option<syn::Token![;]>>();
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// Module edges declared inside one `.rs` file, split into production and test-only targets.
pub struct ModuleEdges {
    pub prod: Vec<PathBuf>,
    pub test: Vec<PathBuf>,
}

/// Whether `meta` is guaranteed true in every non-test build (`not(test)`, `not(any(test))`,
/// `any(..., not(test), ...)`), which implies any subsequent `else` branch in `cfg_if!` is
/// reachable only under `cfg(test)`.
pub fn cfg_always_true_in_prod(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::List(list) if list.path.is_ident("not") => {
            list.parse_args::<syn::Meta>().is_ok_and(|inner| cfg_requires_test(&inner))
        }
        syn::Meta::List(list) if list.path.is_ident("any") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| nested.iter().any(cfg_always_true_in_prod)),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|nested| !nested.is_empty() && nested.iter().all(cfg_always_true_in_prod)),
        _ => false,
    }
}

fn attrs_always_true_in_prod(attrs: &[syn::Attribute]) -> bool {
    let mut saw_cfg = false;
    for attr in attrs {
        if !attr.path().is_ident("cfg") {
            continue;
        }
        saw_cfg = true;
        if !attr.parse_args::<syn::Meta>().is_ok_and(|m| cfg_always_true_in_prod(&m)) {
            return false;
        }
    }
    saw_cfg
}

/// One parsed branch of `cfg_if::cfg_if! { if #[cfg(...)] { ... } else { ... } }`.
pub struct CfgIfBranch {
    pub is_test: bool,
    pub cfg_key: Option<String>,
    pub brace_span: proc_macro2::Span,
    pub body: ParsedMacroBody,
}

/// Parse `cfg_if! { if #[cfg(A)] { ... } else if #[cfg(B)] { ... } else { ... } }` branches,
/// supporting item, statement, and expression bodies, preserving each branch's production
/// `#[cfg(...)]` key, propagating exhaustive `#[cfg(not(test))]` guards into subsequent `else`
/// branches, and recording the enclosing `{ ... }` span.
pub fn parse_cfg_if_branches(mac: &syn::Macro) -> Vec<CfgIfBranch> {
    mac.parse_body_with(|input: syn::parse::ParseStream<'_>| {
        let mut out = Vec::new();
        let mut prior_covers_all_prod = false;
        while !input.is_empty() {
            let mut branch_is_test = prior_covers_all_prod;
            let mut branch_covers_all_prod = false;
            let mut cfg_key = None;
            if input.peek(syn::Token![else]) {
                let _: syn::Token![else] = input.parse()?;
            }
            if input.peek(syn::Token![if]) {
                let _: syn::Token![if] = input.parse()?;
                let attrs = input.call(syn::Attribute::parse_outer)?;
                if is_test_only_attrs(&attrs) {
                    branch_is_test = true;
                }
                if attrs_always_true_in_prod(&attrs) {
                    branch_covers_all_prod = true;
                }
                cfg_key = prod_cfg_key(&attrs);
            }
            let content;
            let brace_token = syn::braced!(content in input);
            let brace_span = brace_token.span.join();
            let fork_file = content.fork();
            let body = if let Ok(file) = fork_file.parse::<syn::File>() {
                content.advance_to(&fork_file);
                ParsedMacroBody::Items(file)
            } else {
                let fork_stmts = content.fork();
                if let Ok(stmts) = fork_stmts.call(syn::Block::parse_within) {
                    content.advance_to(&fork_stmts);
                    ParsedMacroBody::Stmts(stmts)
                } else {
                    let fork_expr = content.fork();
                    if let Ok(expr) = fork_expr.parse::<syn::Expr>() {
                        content.advance_to(&fork_expr);
                        ParsedMacroBody::Exprs(vec![expr])
                    } else {
                        while !content.is_empty() {
                            let _ = content.step(|c| match c.token_tree() {
                                Some((_, next)) => Ok(((), next)),
                                None => Err(c.error("eof")),
                            });
                        }
                        ParsedMacroBody::Opaque
                    }
                }
            };
            out.push(CfgIfBranch { is_test: branch_is_test, cfg_key, brace_span, body });
            if branch_covers_all_prod {
                prior_covers_all_prod = true;
            }
        }
        Ok(out)
    })
    .unwrap_or_default()
}

pub fn collect_module_edges(
    file_path: &Path,
    is_target_root: bool,
    syntax: &syn::File,
) -> ModuleEdges {
    collect_module_edges_inner(file_path, is_target_root, |c| c.visit_file(syntax), &syntax.attrs)
}

pub fn collect_module_edges_parsed(
    file_path: &Path,
    is_target_root: bool,
    parsed: &ParsedSource,
) -> ModuleEdges {
    match parsed {
        ParsedSource::File(file) => collect_module_edges(file_path, is_target_root, file),
        ParsedSource::Expr(expr) => {
            collect_module_edges_inner(file_path, is_target_root, |c| c.visit_expr(expr), &[])
        }
    }
}

struct EdgeCollector<'a> {
    file_path: &'a Path,
    is_mod_root: bool,
    in_test: bool,
    inline_mods: Vec<String>,
    out: ModuleEdges,
}

impl EdgeCollector<'_> {
    fn current_base(&self) -> PathBuf {
        let dir = self.file_path.parent().unwrap();
        let mut base = if self.is_mod_root {
            dir.to_path_buf()
        } else {
            dir.join(self.file_path.file_stem().unwrap())
        };
        for m in &self.inline_mods {
            base = base.join(m);
        }
        base
    }

    fn push_path(&mut self, path: PathBuf, is_test: bool) {
        if is_test {
            self.out.test.push(path);
        } else {
            self.out.prod.push(path);
        }
    }

    fn push_mod_ident(&mut self, name: &str, is_test: bool) {
        let base = self.current_base();
        let file_cand = normalize_rel_path(base.join(format!("{name}.rs")));
        let mod_cand = normalize_rel_path(base.join(name).join("mod.rs"));
        if file_cand.is_file() {
            self.push_path(file_cand, is_test);
        } else if mod_cand.is_file() {
            self.push_path(mod_cand, is_test);
        } else {
            self.push_path(file_cand, is_test);
        }
    }
}

impl<'ast> Visit<'ast> for EdgeCollector<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let prev = self.in_test;
        if is_test_only_attrs(item_attrs(item)) {
            self.in_test = true;
        }
        visit::visit_item(self, item);
        self.in_test = prev;
    }
    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let prev = self.in_test;
        if is_test_only_attrs(impl_item_attrs(item)) {
            self.in_test = true;
        }
        visit::visit_impl_item(self, item);
        self.in_test = prev;
    }
    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let prev = self.in_test;
        if is_test_only_attrs(trait_item_attrs(item)) {
            self.in_test = true;
        }
        visit::visit_trait_item(self, item);
        self.in_test = prev;
    }
    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        let prev = self.in_test;
        if is_test_only_attrs(stmt_attrs(stmt)) {
            self.in_test = true;
        }
        visit::visit_stmt(self, stmt);
        self.in_test = prev;
    }
    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        let prev = self.in_test;
        if is_test_only_attrs(expr_attrs(expr)) {
            self.in_test = true;
        }
        visit::visit_expr(self, expr);
        self.in_test = prev;
    }
    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let prev = self.in_test;
        if is_test_only_attrs(&arm.attrs) {
            self.in_test = true;
        }
        visit::visit_arm(self, arm);
        self.in_test = prev;
    }
    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        let prev = self.in_test;
        if is_test_only_attrs(&fv.attrs) {
            self.in_test = true;
        }
        visit::visit_field_value(self, fv);
        self.in_test = prev;
    }
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        let is_test = self.in_test || is_test_only_attrs(&item.attrs);
        let dir = self.file_path.parent().unwrap();
        if item.content.is_none() {
            if let Some(explicit) = path_attr_value(&item.attrs) {
                let mut base = if !self.inline_mods.is_empty() && !self.is_mod_root {
                    dir.join(self.file_path.file_stem().unwrap())
                } else {
                    dir.to_path_buf()
                };
                for m in &self.inline_mods {
                    base = base.join(m);
                }
                self.push_path(normalize_rel_path(base.join(&explicit)), is_test);
            } else {
                self.push_mod_ident(&item.ident.to_string(), is_test);
            }
            return;
        }
        let prev = self.in_test;
        self.in_test = is_test;
        self.inline_mods.push(item.ident.to_string());
        visit::visit_item_mod(self, item);
        self.inline_mods.pop();
        self.in_test = prev;
    }
    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        let prev = self.in_test;
        if is_test_only_attrs(&item.attrs) {
            self.in_test = true;
        }
        if item.ident.is_some() {
            // shortcut: module declarations hidden inside user-defined macro_rules! bodies are
            // not expanded statically; upgrade to rustc expansion if the workspace adopts them.
            self.in_test = prev;
            return;
        }
        visit::visit_item_macro(self, item);
        self.in_test = prev;
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let last_name = mac.path.segments.last().map(|s| s.ident.to_string());
        if last_name.as_deref().is_some_and(is_opaque_macro_ident) {
            return;
        }
        if last_name.as_deref() == Some("cfg_if") {
            for branch in parse_cfg_if_branches(mac) {
                let saved = self.in_test;
                if branch.is_test {
                    self.in_test = true;
                }
                match branch.body {
                    ParsedMacroBody::Items(file) => {
                        for inner in &file.items {
                            self.visit_item(inner);
                        }
                    }
                    ParsedMacroBody::Stmts(stmts) => {
                        for stmt in &stmts {
                            self.visit_stmt(stmt);
                        }
                    }
                    ParsedMacroBody::Exprs(exprs) => {
                        for expr in &exprs {
                            self.visit_expr(expr);
                        }
                    }
                    _ => {}
                }
                self.in_test = saved;
            }
            return;
        }
        if last_name.as_deref() == Some("include") {
            if let Ok(lit) = mac.parse_body::<syn::LitStr>() {
                let dir = self.file_path.parent().unwrap();
                let target = normalize_rel_path(dir.join(lit.value()));
                if target.extension().is_some_and(|ext| ext == "rs") {
                    self.push_path(target, self.in_test);
                }
            }
        } else if let Ok(file) = mac.parse_body::<syn::File>() {
            for inner in &file.items {
                self.visit_item(inner);
            }
        }
        visit::visit_macro(self, mac);
    }
}

fn collect_module_edges_inner(
    file_path: &Path,
    is_target_root: bool,
    visit_root: impl FnOnce(&mut EdgeCollector<'_>),
    file_attrs: &[syn::Attribute],
) -> ModuleEdges {
    let is_mod_root = is_target_root
        || file_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| matches!(n, "lib.rs" | "main.rs" | "mod.rs"));
    let mut c = EdgeCollector {
        file_path,
        is_mod_root,
        in_test: is_test_only_attrs(file_attrs),
        inline_mods: Vec::new(),
        out: ModuleEdges { prod: Vec::new(), test: Vec::new() },
    };
    visit_root(&mut c);
    c.out
}

fn is_skipped_under(path: &Path, src_dir: Option<&Path>, skip_dirs: &[&str]) -> bool {
    if skip_dirs.is_empty() {
        return false;
    }
    let Some(base) = src_dir else {
        return false;
    };
    let Ok(rel) = path.strip_prefix(base) else {
        return false;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    skip_dirs.iter().any(|skip| {
        rel_str == *skip || rel_str.strip_prefix(skip).is_some_and(|r| r.starts_with('/'))
    })
}

fn parse_cached(
    path: &Path,
    must_parse: bool,
    cache: &mut BTreeMap<PathBuf, (String, ParsedSource)>,
) -> bool {
    if cache.contains_key(path) {
        return true;
    }
    let source = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if must_parse => {
            panic!("failed to read production Rust source {}: {err}", path.display());
        }
        Err(_) => return false,
    };
    if let Ok(file) = syn::parse_file(&source) {
        cache.insert(path.to_path_buf(), (source, ParsedSource::File(file)));
        return true;
    }
    if let Ok(expr) = syn::parse_str::<syn::Expr>(&source) {
        cache.insert(path.to_path_buf(), (source, ParsedSource::Expr(Box::new(expr))));
        return true;
    }
    if must_parse {
        panic!("failed to parse production Rust source {}", path.display());
    }
    false
}

/// Discover production `.rs` files for one workspace package (combining `src_dir` walk and
/// Cargo `target_roots`, following production module / `#[path]` / `include!` / `cfg_if!` edges,
/// pruning `skip_dirs` relative to `src_dir` before mandatory parsing, and excluding files that
/// carry `#![cfg(test)]` or are reachable only through `#[cfg(test)]`).
pub fn production_files_for_package(
    src_dir: Option<&Path>,
    target_roots: &[PathBuf],
    skip_dirs: &[&str],
    cache: &mut BTreeMap<PathBuf, (String, ParsedSource)>,
) -> Vec<PathBuf> {
    let norm_src = src_dir.map(|d| normalize_rel_path(d.to_path_buf()));
    let mut all_rs: BTreeSet<PathBuf> = BTreeSet::new();
    if let Some(dir) = norm_src.as_deref().filter(|d| d.is_dir()) {
        for e in walkdir::WalkDir::new(dir).into_iter().flatten() {
            if e.file_type().is_file() && e.path().extension().is_some_and(|ext| ext == "rs") {
                let norm = normalize_rel_path(e.path().to_path_buf());
                if !is_skipped_under(&norm, norm_src.as_deref(), skip_dirs) {
                    all_rs.insert(norm);
                }
            }
        }
    }
    let roots: BTreeSet<PathBuf> = target_roots
        .iter()
        .cloned()
        .map(normalize_rel_path)
        .filter(|p| !is_skipped_under(p, norm_src.as_deref(), skip_dirs))
        .collect();
    all_rs.extend(roots.iter().cloned());

    let mut prod_reachable: BTreeSet<PathBuf> = BTreeSet::new();
    let mut prod_queue: VecDeque<PathBuf> = roots.iter().cloned().collect();
    let mut edges_by_path: BTreeMap<PathBuf, ModuleEdges> = BTreeMap::new();
    while let Some(path) = prod_queue.pop_front() {
        if is_skipped_under(&path, norm_src.as_deref(), skip_dirs)
            || !path.is_file()
            || !parse_cached(&path, true, cache)
        {
            continue;
        }
        let (_, parsed) = cache.get(&path).unwrap();
        if matches!(parsed, ParsedSource::File(f) if is_test_only_attrs(&f.attrs)) {
            continue;
        }
        if !prod_reachable.insert(path.clone()) {
            continue;
        }
        let edges = collect_module_edges_parsed(&path, roots.contains(&path), parsed);
        for child in &edges.prod {
            if !prod_reachable.contains(child)
                && !is_skipped_under(child, norm_src.as_deref(), skip_dirs)
            {
                prod_queue.push_back(child.clone());
            }
        }
        edges_by_path.insert(path, edges);
    }

    for path in &all_rs {
        if edges_by_path.contains_key(path) || !parse_cached(path, false, cache) {
            continue;
        }
        if let Some((_, parsed)) = cache.get(path) {
            let edges = collect_module_edges_parsed(path, roots.contains(path), parsed);
            edges_by_path.insert(path.clone(), edges);
        }
    }

    let mut test_only: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_queue: VecDeque<PathBuf> = VecDeque::new();
    for (path, edges) in &edges_by_path {
        if cache.get(path).is_some_and(
            |(_, p)| matches!(p, ParsedSource::File(f) if is_test_only_attrs(&f.attrs)),
        ) && test_only.insert(path.clone())
        {
            test_queue.push_back(path.clone());
        }
        for child in &edges.test {
            if !prod_reachable.contains(child) && test_only.insert(child.clone()) {
                test_queue.push_back(child.clone());
            }
        }
    }
    while let Some(path) = test_queue.pop_front() {
        if let Some(edges) = edges_by_path.get(&path) {
            for child in edges.prod.iter().chain(&edges.test) {
                if !prod_reachable.contains(child) && test_only.insert(child.clone()) {
                    test_queue.push_back(child.clone());
                }
            }
        }
    }

    let mut out: BTreeSet<PathBuf> = all_rs;
    out.extend(prod_reachable);
    out.into_iter()
        .filter(|path| {
            !test_only.contains(path) && !is_skipped_under(path, norm_src.as_deref(), skip_dirs)
        })
        .inspect(|path| {
            assert!(
                parse_cached(path, true, cache),
                "production source file {} could not be read or parsed",
                path.display()
            );
        })
        .collect()
}

/// Convenience wrapper for callers that scan a single `src/` directory without `cargo metadata`.
pub fn production_files_in_dir(src_dir: &Path, skip_dirs: &[&str]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for name in ["lib.rs", "main.rs"] {
        let candidate = src_dir.join(name);
        if candidate.is_file() {
            roots.push(candidate);
        }
    }
    let mut cache = BTreeMap::new();
    production_files_for_package(Some(src_dir), &roots, skip_dirs, &mut cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prod_comments(src: &str) -> Vec<&str> {
        let parsed = ParsedSource::File(syn::parse_file(src).unwrap());
        production_comments_syn(src, &parsed)
    }

    #[test]
    fn syn_comments_exclude_every_cfg_test_form_and_keep_following_production() {
        assert!(prod_comments("/// Regression guard for PR #42.\n#[cfg(test)]\nmod tests {}\n")
            .is_empty());
        assert!(prod_comments("#[cfg(test /* c */)]\nmod tests {\n    // Slice 1\n}\n").is_empty());
        assert!(prod_comments("#[cfg(any(test))]\nmod t { // PR #42\n}\n").is_empty());
        assert!(prod_comments(
            "fn prod() {\n    #[cfg(test)]\n    foo::<A, B>(/* PR #42 */ x);\n}\n"
        )
        .is_empty());
        assert!(prod_comments(
            "enum E { A { x: u8 }, B } fn f(v: E) -> u8 { match v { #[cfg(test)] E::A { x } => { /* PR #42 */ x }, _ => 0 } }"
        )
        .is_empty());
        assert_eq!(
            prod_comments(
                "fn f(ready: bool) { #[cfg(test)] debug_assert! { ready } if ready { /* PR #42 */ std::thread::sleep(std::time::Duration::ZERO); } }"
            ),
            vec!["/* PR #42 */"]
        );
        assert_eq!(
            prod_comments("const QUOTE: char = '\"';\nconst CYR: char = 'Я';\n// PR #42\n"),
            vec!["// PR #42"]
        );
        assert!(prod_comments(
            "macro_rules! add_tests { () => { #[cfg(test)] mod tests { /* PR #42 */ } }; } add_tests!();"
        )
        .is_empty());
        assert!(prod_comments(
            "cfg_if::cfg_if! { if #[cfg(test)] { /* PR #42 */ fn helper() {} } else { fn real() {} } }"
        )
        .is_empty());
        assert!(prod_comments("#!/usr/bin/env rust-script\n#[cfg(test)] mod t { /* PR #42 */ }\n")
            .is_empty());
        assert_eq!(
            prod_comments("#!/usr/bin/env rust-script\n#[cfg(test)] mod t {}// PR #42\n"),
            vec!["// PR #42"]
        );
        assert!(prod_comments("\u{feff}#[cfg(test)] mod t { /* PR #42 */ }\n").is_empty());
        assert!(prod_comments(
            "pub fn f() { cfg_if::cfg_if! { if #[cfg(test)] { fn t() { /* PR #42 */ } } else { fn real() {} } } }"
        )
        .is_empty());
    }

    #[test]
    fn cfg_if_not_test_else_and_leading_dotdot_normalization() {
        let f = syn::parse_file(
            "cfg_if::cfg_if! { if #[cfg(not(test))] { mod real; } else { mod mock; } }",
        )
        .unwrap();
        let edges = collect_module_edges(Path::new("src/lib.rs"), true, &f);
        assert_eq!(edges.prod, vec![PathBuf::from("src/real.rs")]);
        assert_eq!(edges.test, vec![PathBuf::from("src/mock.rs")]);

        assert_eq!(
            normalize_rel_path(PathBuf::from("../sibling/src")),
            PathBuf::from("../sibling/src")
        );
        assert_eq!(normalize_rel_path(PathBuf::from("../../a/../b")), PathBuf::from("../../b"));
    }

    #[test]
    #[should_panic(expected = "failed to read production Rust source")]
    fn unreadable_external_include_fails_loudly() {
        let d = stdx::test_temp::unique_dir("rust_sources_unreadable_ext");
        let src = d.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("lib.rs"), "include!(\"../shared.rs\");\n").unwrap();
        fs::write(d.join("shared.rs"), [0xff]).unwrap();
        let _ = production_files_in_dir(&src, &[]);
    }

    #[test]
    fn cfg_if_test_branch_and_stringify_do_not_leak_test_modules() {
        let tmp = stdx::test_temp::unique_dir("rust_sources_cfg_if_and_stringify");
        fs::write(
            tmp.join("lib.rs"),
            "#[cfg(test)] mod fixtures;\npub const EX: &str = stringify!(mod fixtures;);\ncfg_if::cfg_if! { if #[cfg(test)] { mod helper; } else { mod prod_helper; } }\n",
        )
        .unwrap();
        fs::write(tmp.join("fixtures.rs"), "pub fn f() {}\n").unwrap();
        fs::write(tmp.join("helper.rs"), "pub fn h() {}\n").unwrap();
        fs::write(tmp.join("prod_helper.rs"), "pub fn p() {}\n").unwrap();

        let files = production_files_in_dir(&tmp, &[]);
        let _ = fs::remove_dir_all(&tmp);
        assert!(!files.iter().any(|p| p.file_name().is_some_and(|n| n == "fixtures.rs")));
        assert!(!files.iter().any(|p| p.file_name().is_some_and(|n| n == "helper.rs")));
        assert!(files.iter().any(|p| p.file_name().is_some_and(|n| n == "prod_helper.rs")));
    }

    #[test]
    fn test_support_feature_cfg_is_test_only_while_other_features_stay_prod() {
        let tmp = stdx::test_temp::unique_dir("rust_sources_test_support_feature");
        fs::write(
            tmp.join("lib.rs"),
            "#[cfg(any(test, feature = \"test-support\"))]\npub mod testing;\n#[cfg(any(test, feature = \"other\"))]\npub mod prod_opt;\n",
        )
        .unwrap();
        fs::write(tmp.join("testing.rs"), "pub fn t() {}\n").unwrap();
        fs::write(tmp.join("prod_opt.rs"), "pub fn p() {}\n").unwrap();

        let files = production_files_in_dir(&tmp, &[]);
        let _ = fs::remove_dir_all(&tmp);
        assert!(!files.iter().any(|p| p.file_name().is_some_and(|n| n == "testing.rs")));
        assert!(files.iter().any(|p| p.file_name().is_some_and(|n| n == "prod_opt.rs")));
    }

    #[test]
    fn nested_include_inside_expression_source_is_discovered() {
        let d = stdx::test_temp::unique_dir("rust_sources_nested_expr");
        let src = d.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("lib.rs"), "pub fn f() -> String { include!(\"wrapper.rs\") }\n")
            .unwrap();
        fs::write(src.join("wrapper.rs"), "{ include!(\"../shared.rs\") }\n").unwrap();
        fs::write(d.join("shared.rs"), "\"ABC\".to_lowercase()\n").unwrap();

        let files = production_files_in_dir(&src, &[]);
        let _ = fs::remove_dir_all(&d);
        assert!(
            files.contains(&normalize_rel_path(d.join("shared.rs"))),
            "nested include! from expression source must be discovered: {files:?}"
        );
    }
}
