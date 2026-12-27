//! Deterministic platform string-call metadata references (`Тип`, `ОписаниеТипов`,
//! `ПредопределенноеЗначение`, `ОткрытьФорму`, `ПолучитьФорму`, `ПерейтиПоНавигационнойСсылке`).
//!
//! Arbitrary string literals (e.g. `Правило.ИмяОбъекта = "РегистрСведений.Цены"`) are
//! deliberately ignored; only literals passed directly to the closed set of platform
//! entry points in [`hir::MetadataPathFunction`] are parsed, and calls shadowed by a
//! module method or a visible global export are skipped.

use std::cell::OnceCell;

use bsl_metadata::declaration_identity::DeclarationSegment;
use hir::metadata_symbol::{MetadataIdentityResolver, MetadataSymbolPath, MetadataUse};
use hir::{DefDatabase, MetadataPathFunction, ModuleId, Name};
use ide_db::RootDatabaseImpl;
use rustc_hash::FxHashSet;
use syntax::{SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize};
use vfs::FileId;

use super::{
    issue, push_edit, MetadataFileSearch, MetadataPreviewError, MetadataPreviewIssueKind,
    MetadataReferenceLanguage, MetadataRenamePreview,
};

struct ShadowedCallNames {
    names: OnceCell<FxHashSet<String>>,
}

impl ShadowedCallNames {
    fn new() -> Self {
        Self { names: OnceCell::new() }
    }

    fn is_shadowed(&self, db: &RootDatabaseImpl, file_id: FileId, callee: &str) -> bool {
        let set = self.names.get_or_init(|| {
            let mut shadowed = FxHashSet::default();
            let mut add_interface = |target_file: FileId| {
                let interface = db.module_interface_ref(ModuleId::new(target_file));
                for method in interface.methods() {
                    if !method.preproc_contradiction {
                        shadowed.insert(stdx::case::fold_lower_per_char(method.name.as_str()));
                    }
                }
            };
            add_interface(file_id);
            if let Some(weaving) = ide_db::weaving_target(db, file_id) {
                add_interface(weaving.base_file(db));
            }
            let resolver = hir::Resolver::with_workspace_scope(ModuleId::new(file_id));
            for exports in
                [resolver.global_common_module_exports(db), resolver.application_module_exports(db)]
            {
                for entry in exports.entries {
                    if matches!(entry.definition, hir::GlobalExportDefinition::Method(_)) {
                        shadowed.insert(stdx::case::fold_lower_per_char(entry.name.as_str()));
                    }
                }
                for torn in exports.torn_exports {
                    shadowed.insert(stdx::case::fold_lower_per_char(torn.as_str()));
                }
            }
            shadowed
        });
        set.contains(&stdx::case::fold_lower_per_char(callee))
    }
}

pub(super) fn string_call_references(
    db: &RootDatabaseImpl,
    file_id: FileId,
    root: &SyntaxNode,
    text: &str,
    search: &MetadataFileSearch<'_>,
    result: &mut MetadataRenamePreview,
) {
    let shadowed = ShadowedCallNames::new();
    visit_string_call_args(db, file_id, root, &shadowed, |function, token| {
        emit_string_refs(db, file_id, text, function, &token, search, result);
    });
}

/// Resolve a cursor position inside a deterministic platform string-call argument back to
/// its [`MetadataUse`], mirroring [`string_call_references`] for positional `references`/`rename`.
pub(super) fn metadata_target_in_string_calls(
    db: &RootDatabaseImpl,
    file_id: FileId,
    root: &SyntaxNode,
    offset: TextSize,
) -> Result<Option<MetadataUse>, MetadataPreviewError> {
    let shadowed = ShadowedCallNames::new();
    let mut found: Result<Option<MetadataUse>, MetadataPreviewError> = Ok(None);
    visit_string_call_args(db, file_id, root, &shadowed, |function, token| {
        if found.is_err() || matches!(found, Ok(Some(_))) {
            return;
        }
        let tok_range = token.text_range();
        if !(tok_range.start() <= offset && offset <= tok_range.end()) {
            return;
        }
        let raw = token.text();
        let Some(content) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
            return;
        };
        if content.contains('"') {
            return;
        }
        let base = tok_range.start() + TextSize::from(1);
        for parsed in hir::parse_metadata_path_refs(function, content) {
            if let Some((member_kind, member_name, member_span)) = parsed.member {
                let member_range = TextRange::new(
                    base + TextSize::from(member_span.start as u32),
                    base + TextSize::from(member_span.end as u32),
                );
                if member_range.start() <= offset && offset <= member_range.end() {
                    let path = MetadataSymbolPath {
                        owner_kind: parsed.kind,
                        owner_name: Name::new(&parsed.owner_name),
                        members: vec![DeclarationSegment {
                            kind: member_kind.into(),
                            name: member_name,
                        }],
                    };
                    match db.metadata_identity(file_id, &path) {
                        Ok(identity) => {
                            found = Ok(Some(MetadataUse { identity, path, range: member_range }));
                            return;
                        }
                        Err(err) => {
                            found = Err(MetadataPreviewError::Identity(err));
                            return;
                        }
                    }
                }
            }
            let owner_range = TextRange::new(
                base + TextSize::from(parsed.owner_span.start as u32),
                base + TextSize::from(parsed.owner_span.end as u32),
            );
            if owner_range.start() <= offset && offset <= owner_range.end() {
                let path = MetadataSymbolPath {
                    owner_kind: parsed.kind,
                    owner_name: Name::new(&parsed.owner_name),
                    members: Vec::new(),
                };
                match db.metadata_identity(file_id, &path) {
                    Ok(identity) => {
                        found = Ok(Some(MetadataUse { identity, path, range: owner_range }));
                        return;
                    }
                    Err(err) => {
                        found = Err(MetadataPreviewError::Identity(err));
                        return;
                    }
                }
            }
        }
    });
    found
}

fn visit_string_call_args(
    db: &RootDatabaseImpl,
    file_id: FileId,
    root: &SyntaxNode,
    shadowed: &ShadowedCallNames,
    mut on_arg: impl FnMut(MetadataPathFunction, SyntaxToken),
) {
    for node in root.descendants() {
        match node.kind() {
            SyntaxKind::CALL_EXPR => {
                let Some(callee_name) = bare_call_callee(&node) else {
                    continue;
                };
                let Some(function) = MetadataPathFunction::of(&callee_name) else {
                    continue;
                };
                if shadowed.is_shadowed(db, file_id, &callee_name) {
                    continue;
                }
                let Some(arg_list) = node.children().find(|c| c.kind() == SyntaxKind::ARG_LIST)
                else {
                    continue;
                };
                let Some(first_arg) = arg_list.children().next() else {
                    continue;
                };
                if let Some(token) = single_string_literal(&first_arg) {
                    on_arg(function, token);
                }
            }
            SyntaxKind::NEW_EXPR => {
                if !is_type_description_new_expr(&node) {
                    continue;
                }
                let Some(arg_list) = node.children().find(|c| c.kind() == SyntaxKind::ARG_LIST)
                else {
                    continue;
                };
                // `Новый ОписаниеТипов(Типы, ДобавляемыеТипы, ВычитаемыеТипы, ...)` — the
                // first three parameters accept comma-separated type name lists.
                for arg in arg_list.children().take(3) {
                    if let Some(token) = single_string_literal(&arg) {
                        on_arg(MetadataPathFunction::TypeDescription, token);
                    }
                }
            }
            _ => {}
        }
    }
}

fn bare_call_callee(call: &SyntaxNode) -> Option<String> {
    let first = call.children().next()?;
    let callee = if first.kind() == SyntaxKind::EXPR {
        first.children().next().unwrap_or(first)
    } else {
        first
    };
    if callee.kind() == SyntaxKind::IDENT {
        return Some(callee.text().to_string());
    }
    if callee.kind() == SyntaxKind::ARG_LIST {
        // Bare `IDENT(args)` where `IDENT` is a direct token on `CALL_EXPR` rather than a child node.
        let mut tokens = call
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .filter(|tok| !tok.kind().is_trivia());
        let tok = tokens.next()?;
        if tok.kind() == SyntaxKind::IDENT {
            return Some(tok.text().to_string());
        }
    }
    None
}

fn is_type_description_new_expr(node: &SyntaxNode) -> bool {
    node.children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == SyntaxKind::IDENT)
        .is_some_and(|tok| {
            stdx::case::eq_ignore_case(tok.text(), "ОписаниеТипов")
                || stdx::case::eq_ignore_case(tok.text(), "TypeDescription")
        })
}

fn single_string_literal(node: &SyntaxNode) -> Option<SyntaxToken> {
    let mut tokens = node
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|tok| !tok.kind().is_trivia());
    let first = tokens.next()?;
    if first.kind() != SyntaxKind::STRING || tokens.next().is_some() {
        return None;
    }
    Some(first)
}

fn emit_string_refs(
    db: &RootDatabaseImpl,
    file_id: FileId,
    text: &str,
    function: MetadataPathFunction,
    token: &SyntaxToken,
    search: &MetadataFileSearch<'_>,
    result: &mut MetadataRenamePreview,
) {
    let raw = token.text();
    let Some(content) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return;
    };
    // Escaped quotes `""` shift byte offsets relative to the parsed text; metadata names
    // cannot contain quotes anyway.
    if content.contains('"') {
        return;
    }
    let base = token.text_range().start() + TextSize::from(1);
    for parsed in hir::parse_metadata_path_refs(function, content) {
        if parsed.kind != result.path.owner_kind {
            continue;
        }
        if result.path.members.is_empty() {
            if !search
                .names
                .iter()
                .any(|name| stdx::case::eq_ignore_case(&parsed.owner_name, name.as_str()))
            {
                continue;
            }
            let path = MetadataSymbolPath {
                owner_kind: parsed.kind,
                owner_name: Name::new(&parsed.owner_name),
                members: Vec::new(),
            };
            let range = TextRange::new(
                base + TextSize::from(parsed.owner_span.start as u32),
                base + TextSize::from(parsed.owner_span.end as u32),
            );
            record_if_matching(db, file_id, text, &path, range, search.new_name, result);
        } else if let Some((member_kind, member_name, member_span)) = parsed.member {
            // Only probe member identity when both the member kind (`Form` / `EnumValue`) and
            // owner name match the searched target, so an unrelated `ОткрытьФорму("...Форма.Caption")`
            // never injects `MissingDeclaration` into an attribute rename.
            let [target_member] = result.path.members.as_slice() else {
                continue;
            };
            if target_member.kind != member_kind
                || !stdx::case::eq_ignore_case(&parsed.owner_name, result.path.owner_name.as_str())
                || !search
                    .names
                    .iter()
                    .any(|name| stdx::case::eq_ignore_case(&member_name, name.as_str()))
            {
                continue;
            }
            let path = MetadataSymbolPath {
                owner_kind: parsed.kind,
                owner_name: Name::new(&parsed.owner_name),
                members: vec![DeclarationSegment { kind: member_kind.into(), name: member_name }],
            };
            let range = TextRange::new(
                base + TextSize::from(member_span.start as u32),
                base + TextSize::from(member_span.end as u32),
            );
            record_if_matching(db, file_id, text, &path, range, search.new_name, result);
        }
    }
}

fn record_if_matching(
    db: &RootDatabaseImpl,
    file_id: FileId,
    text: &str,
    path: &MetadataSymbolPath,
    range: TextRange,
    new_name: &str,
    result: &mut MetadataRenamePreview,
) {
    match db.metadata_identity(file_id, path) {
        Ok(identity) if identity == result.target => {
            push_edit(result, file_id, range, text, new_name, MetadataReferenceLanguage::Bsl);
        }
        Err(error) => issue(
            result,
            file_id,
            Some(range),
            MetadataPreviewIssueKind::UnresolvedReference(error),
        ),
        _ => {}
    }
}
