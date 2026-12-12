//! Public projection of proven metadata uses and their source declaration identity.

use crate::Builders;
use bsl_metadata::Uuid;
use syntax::{TextRange, TextSize};
use vfs::FileId;

pub use hir_ty::metadata_symbol::{MetadataPathResolution, MetadataSymbolPath};

/// Identity within the current workspace session; it is not a restart-stable journal key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MetadataSymbolIdentity {
    pub declaration_file: FileId,
    pub owner_uuid: Uuid,
    pub declaration_uuid: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataIdentityError {
    NoVisibleSource,
    MissingDeclaration,
    UnreadSource,
    AmbiguousDeclaration,
    UnprovedAdoption,
    UnprovedExternalOwner,
}

/// Source adapters bind semantic paths to UUID declarations in the visible root chain.
pub trait MetadataIdentityResolver {
    fn metadata_identity(
        &self,
        file_id: FileId,
        path: &MetadataSymbolPath,
    ) -> Result<MetadataSymbolIdentity, MetadataIdentityError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataUse {
    pub identity: MetadataSymbolIdentity,
    pub path: MetadataSymbolPath,
    pub range: TextRange,
}

pub fn is_query_receiver_at<DB: hir_ty::db::HirDatabase + base_db::RootQueryDb>(
    db: &DB,
    file_id: FileId,
    receiver: &syntax::SyntaxNode,
) -> bool {
    if let Some(name) = syntax::ast_utils::new_expr_type_name_token(receiver) {
        return hir_ty::metadata_symbol::is_query_constructor_name(name.text())
            && expression_is_lowered(db, file_id, receiver);
    }
    hir_ty::metadata_symbol::is_query_receiver_type(
        db,
        crate::Semantics::new(db).type_of_expr(file_id, receiver),
    )
}

fn expression_is_lowered<DB: hir_ty::db::HirDatabase>(
    db: &DB,
    file_id: FileId,
    node: &syntax::SyntaxNode,
) -> bool {
    let bodies = db.module_bodies_ref(crate::ModuleId::new(file_id));
    let range = node.text_range();
    bodies.module_code_result().is_some_and(|body| body.source_map().expr_at_range(range).is_some())
        || bodies
            .method_bodies()
            .any(|(_, _, source_map)| source_map.expr_at_range(range).is_some())
}

pub fn metadata_receiver_has_members<DB: hir_ty::db::HirDatabase + base_db::RootQueryDb>(
    db: &DB,
    file_id: FileId,
    receiver: &syntax::SyntaxNode,
) -> bool {
    hir_ty::metadata_symbol::metadata_receiver_has_members(
        db,
        crate::Semantics::new(db).type_of_expr(file_id, receiver),
    )
}

pub fn metadata_reference_names<DB: hir_ty::db::HirDatabase>(
    db: &DB,
    file_id: FileId,
    path: &MetadataSymbolPath,
) -> Vec<crate::Name> {
    hir_ty::metadata_symbol::metadata_reference_names(
        &hir_ty::DbObjectResolver::new(db, file_id),
        path,
    )
}

/// Resolve only member names: ordinary symbols retain their existing references/rename path.
pub fn metadata_use_at<DB>(
    db: &DB,
    file_id: FileId,
    offset: TextSize,
) -> Result<Option<MetadataUse>, MetadataIdentityError>
where
    DB: hir_ty::db::HirDatabase + base_db::RootQueryDb + MetadataIdentityResolver,
{
    let parse = db.parse(file_id);
    let Some(token) = parse.syntax_node().token_at_offset(offset).right_biased() else {
        return Ok(None);
    };
    if !matches!(
        crate::classify_token(&token),
        crate::NameClass::FieldName { is_call: false, .. }
            | crate::NameClass::FreeName { is_call: false, .. }
    ) {
        return Ok(None);
    }
    crate::FileSymbolCtx::new(db, file_id).without_binding_types().metadata_use_at(offset)
}

impl<'db, DB> crate::FileSymbolCtx<'db, DB>
where
    DB: hir_ty::db::HirDatabase + base_db::RootQueryDb + MetadataIdentityResolver,
{
    /// Resolve one metadata occurrence using this file's shared scope and narrowing caches.
    pub fn metadata_use_at(
        &self,
        offset: TextSize,
    ) -> Result<Option<MetadataUse>, MetadataIdentityError> {
        let db = self.db();
        let file_id = self.file_id();
        let parse = db.parse(file_id);
        let root = parse.syntax_node();
        let Some(token) = root
            .token_at_offset(offset)
            .right_biased()
            .filter(|token| token.kind().is_name_token())
        else {
            return Ok(None);
        };
        match crate::classify_token(&token) {
            crate::NameClass::FieldName { receiver, token, is_call: false } => self
                .metadata_member_use(
                    &receiver,
                    &crate::Name::new(token.text()),
                    token.text_range(),
                ),
            crate::NameClass::FreeName { token, is_call: false } => {
                if self.symbol_for_token(&token).is_some_and(|symbol| {
                    !matches!(symbol.key, crate::SemanticSymbolKey::ImplicitLocal { .. })
                }) {
                    return Ok(None);
                }
                project_resolution(
                    db,
                    file_id,
                    hir_ty::metadata_symbol::metadata_path_for_implicit_field(
                        db,
                        file_id,
                        &crate::Name::new(token.text()),
                    ),
                    token.text_range(),
                )
            }
            _ => Ok(None),
        }
    }

    /// Resolve a receiver member while reusing the enclosing body's semantic state.
    pub fn metadata_member_use(
        &self,
        receiver: &syntax::SyntaxNode,
        name: &crate::Name,
        range: TextRange,
    ) -> Result<Option<MetadataUse>, MetadataIdentityError> {
        let db = self.db();
        let file_id = self.file_id();
        let resolver = hir_ty::DbObjectResolver::new(db, file_id);
        let collection_type = |node: &syntax::SyntaxNode| {
            node.first_token()
                .filter(|_| node.kind() == syntax::SyntaxKind::IDENT)
                .filter(|token| bsl_metadata::MdoType::is_plural_form(token.text()))
                .and_then(|token| self.resolve_name_to_definition(&token))
                .and_then(|definition| match definition {
                    crate::Definition::MdoCollectionType(kind)
                        if kind.manager_type_prefix().is_some() =>
                    {
                        Some(db.manager_collection(kind))
                    }
                    _ => None,
                })
        };
        let direct_type = collection_type(receiver).or_else(|| {
            if receiver.kind() != syntax::SyntaxKind::FIELD_EXPR {
                return None;
            }
            let base = receiver.first_child()?;
            let base_type = collection_type(&base)?;
            let field = syntax::ast_utils::field_tail_name_token(receiver)?;
            let field = crate::Name::new(field.text());
            // These are the same field projections as inference. A proven direct
            // collection does not require typing every statement in its method.
            hir_ty::lookup_field(db, &resolver, base_type, &field).map(|info| info.ty).or_else(
                || {
                    hir_ty::lookup_manager_field(db, &resolver, base_type, &field)
                        .map(|info| info.ty)
                },
            )
        });
        let receiver_type = direct_type
            .filter(|_| self.contains_expression(receiver))
            .unwrap_or_else(|| self.type_of_expr(receiver));
        project_resolution(
            db,
            file_id,
            hir_ty::metadata_symbol::metadata_path_for_receiver(db, &resolver, receiver_type, name),
            range,
        )
    }
}

/// Resolve one metadata member; repeated file lookups can share a [`crate::FileSymbolCtx`].
pub fn metadata_member_use<DB>(
    db: &DB,
    file_id: FileId,
    receiver: &syntax::SyntaxNode,
    name: &crate::Name,
    range: TextRange,
) -> Result<Option<MetadataUse>, MetadataIdentityError>
where
    DB: hir_ty::db::HirDatabase + base_db::RootQueryDb + MetadataIdentityResolver,
{
    crate::FileSymbolCtx::new(db, file_id).metadata_member_use(receiver, name, range)
}

fn project_resolution<DB: MetadataIdentityResolver>(
    db: &DB,
    file_id: FileId,
    resolution: MetadataPathResolution,
    range: TextRange,
) -> Result<Option<MetadataUse>, MetadataIdentityError> {
    match resolution {
        MetadataPathResolution::Resolved(path) => {
            let identity = db.metadata_identity(file_id, &path)?;
            Ok(Some(MetadataUse { identity, path, range }))
        }
        MetadataPathResolution::NonMetadata => Ok(None),
        MetadataPathResolution::Ambiguous => Err(MetadataIdentityError::AmbiguousDeclaration),
        MetadataPathResolution::Unresolved => Err(MetadataIdentityError::MissingDeclaration),
    }
}

/// Resolve a qualified metadata address through the normal type and field facts.
pub fn metadata_path_for_address<DB: hir_ty::db::HirDatabase>(
    db: &DB,
    file_id: FileId,
    address: &str,
) -> MetadataPathResolution {
    hir_ty::metadata_symbol::metadata_path_for_address(
        db,
        &hir_ty::DbObjectResolver::new(db, file_id),
        address,
    )
}

pub fn metadata_paths_for_form_binding<DB: hir_ty::db::HirDatabase>(
    db: &DB,
    file_id: FileId,
    attribute: &bsl_metadata::FormAttribute,
    members: &[crate::Name],
) -> Vec<MetadataPathResolution> {
    hir_ty::metadata_symbol::metadata_paths_for_form_binding(
        db,
        &hir_ty::DbObjectResolver::new(db, file_id),
        attribute,
        members,
    )
}

pub fn metadata_paths_for_sdbl_value<DB: hir_ty::db::HirDatabase>(
    db: &DB,
    file_id: FileId,
    value: &sdbl_hir::SdblType,
    members: &[crate::Name],
) -> Vec<MetadataPathResolution> {
    hir_ty::metadata_symbol::metadata_paths_for_sdbl_value(
        db,
        &hir_ty::DbObjectResolver::new(db, file_id),
        value,
        members,
    )
}
