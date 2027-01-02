use hir_def::{DefWithBodyId, Name};
use hir_ty::db::HirDatabase;
use stdx::case::CaseExt;
use syntax::{ast::AstNode, SyntaxKind};

use super::{FieldRootShadow, FileSymbolCtx};
use crate::Definition;

impl<'db, DB: HirDatabase + base_db::RootQueryDb> FileSymbolCtx<'db, DB> {
    pub(super) fn module_item_scopes(&self) -> &hir_def::ModuleItemScopes {
        self.module_item_scopes.get_or_init(|| {
            let parse = self.db().parse(self.file_id);
            hir_def::ModuleItemScopes::collect(&parse.syntax_node())
        })
    }

    /// Fast path for calls on an unshadowed common module (`ОбщегоНазначения.Метод(...)`):
    /// avoids full-method type inference and narrowing when the receiver is provably a
    /// live, unshadowed workspace common module.
    pub(super) fn try_resolve_unshadowed_common_module_call(
        &self,
        receiver: &syntax::SyntaxNode,
        token: &syntax::SyntaxToken,
    ) -> Option<Definition> {
        if receiver.kind() != SyntaxKind::IDENT || !token.kind().is_name_token() {
            return None;
        }
        let receiver_token = receiver.first_token()?;
        if !receiver_token.kind().is_name_token() {
            return None;
        }
        let receiver_text = receiver_token.text();
        let receiver_lower = receiver_text.fold_lower();
        if hir_ty::infer::is_self_name(&receiver_lower) {
            return None;
        }
        let receiver_name = Name::new(receiver_text);
        let resolver = hir_def::resolver::Resolver::with_workspace_scope(self.module_id);
        if !resolver.user_common_module_exists(self.db(), &receiver_name) {
            return None;
        }
        let platform = self.db().platform_data();
        if platform.get_global_function(receiver_text).is_some()
            || platform.get_global_property(receiver_text).is_some()
            || self.db().platform_global_catalog().lookup(receiver_text).is_some()
            || hir_ty::builtin::builtin_functions().get(receiver_text).is_some()
        {
            return None;
        }
        let owner = match self.enclosing_method(&receiver_token) {
            Some((_, lid)) => DefWithBodyId::Method(lid),
            None => DefWithBodyId::ModuleCode,
        };
        let has_form_context = hir_ty::owner_has_form_context(self.db(), self.file_id, owner);
        if !hir_ty::nonlocal_common_module_receiver(
            self.db(),
            &resolver,
            &receiver_name,
            has_form_context,
        ) {
            return None;
        }
        if self.field_expr_root_shadow(token, false) != FieldRootShadow::LiveUnshadowed
            || self.field_expr_root_shadow(token, true) != FieldRootShadow::LiveUnshadowed
        {
            return None;
        }
        let method_name = Name::new(token.text());
        let resolution =
            resolver.resolve_qualified_method(self.db(), &receiver_name, &method_name).ok()?;
        (resolution.is_export || resolution.method_id.module == self.module_id)
            .then_some(Definition::Method(resolution.method_id))
    }

    pub(super) fn is_field_expr_root_shadowed(&self, token: &syntax::SyntaxToken) -> bool {
        self.field_expr_root_shadow(token, false) == FieldRootShadow::ShadowedOrDead
    }

    pub(super) fn field_expr_root_shadow(
        &self,
        token: &syntax::SyntaxToken,
        restrict_to_owner_env: bool,
    ) -> FieldRootShadow {
        let Some(root) = field_expr_root_name_token(token) else {
            return FieldRootShadow::NoExpr;
        };
        let Some((owner_id, body, source_map)) =
            self.body_with_inserted_code(&root).or_else(|| self.body_for_token(&root))
        else {
            return FieldRootShadow::NoExpr;
        };
        let Some(expr_id) = source_map.expr_at_range(root.text_range()) else {
            return FieldRootShadow::NoExpr;
        };
        let owner = match owner_id {
            DefWithBodyId::Method(lid) => Some(lid),
            DefWithBodyId::ModuleCode => None,
        };
        let mut cache = self.shadowed_field_bases.borrow_mut();
        let owner_modes = restrict_to_owner_env.then(|| {
            let (possible, st, sf) =
                hir_ty::owner_possible_env_modes(self.db(), self.file_id, owner_id);
            (st, sf, possible.is_none())
        });
        let effective_key = if let Some((st, sf, allow_mobile)) = owner_modes {
            let owner_dead = st.is_empty() && sf.is_empty() && !allow_mobile;
            let has_preproc =
                body.stmts_iter().any(|(_, s)| matches!(s, hir_def::hir::Stmt::PreprocIf { .. }));
            (owner, owner_dead || has_preproc)
        } else {
            (owner, false)
        };
        let shadowed = cache
            .entry(effective_key)
            .or_insert_with(|| {
                let meta = self.db().module_metadata(self.module_id);
                let tree = self.db().item_tree(self.file_id);
                hir_def::shadowed_field_bases(
                    body,
                    self.module_item_scopes(),
                    &tree,
                    owner,
                    Some(meta.as_ref()),
                    effective_key.1.then_some(owner_modes).flatten(),
                )
            })
            .contains(&expr_id);
        if shadowed {
            FieldRootShadow::ShadowedOrDead
        } else {
            FieldRootShadow::LiveUnshadowed
        }
    }

    /// The body of a method that inserts code. The method's own lowering has no expression
    /// for a name in the insertion, and misses the locals assigned there.
    pub(super) fn body_with_inserted_code(
        &self,
        token: &syntax::SyntaxToken,
    ) -> Option<(DefWithBodyId, &hir_def::Body, hir_def::body::SourceMapAt<'_>)> {
        let code = self
            .inserted_code
            .get_or_init(|| hir_def::inserted_code(self.db(), self.file_id))
            .as_ref()?;
        let (_, key) = self.enclosing_method(token)?;
        let lowered = code.bodies.lower_result(key)?;
        Some((DefWithBodyId::Method(key), lowered.body(), lowered.source_map()))
    }
}

fn field_expr_root_name_token(token: &syntax::SyntaxToken) -> Option<syntax::SyntaxToken> {
    for ancestor in token.parent()?.ancestors() {
        if let Some(field_expr) = syntax::ast::FieldExpr::cast(ancestor.clone()) {
            let mut cur = field_expr.syntax().children().next()?;
            while cur.kind() == SyntaxKind::FIELD_EXPR {
                cur = cur.children().next()?;
            }
            return matches!(cur.kind(), SyntaxKind::IDENT | SyntaxKind::EXPR)
                .then(|| {
                    cur.children_with_tokens()
                        .filter_map(|it| it.into_token())
                        .find(|it| it.kind().is_name_token())
                })
                .flatten();
        }
        if matches!(
            ancestor.kind(),
            SyntaxKind::STMT_LIST
                | SyntaxKind::SOURCE_FILE
                | SyntaxKind::PROCEDURE_DEF
                | SyntaxKind::FUNCTION_DEF
        ) {
            break;
        }
    }
    None
}
