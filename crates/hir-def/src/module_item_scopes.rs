use crate::{MethodOffset, ModuleVarDecl};

/// Top-level module `Перем` declarations and `#Если` scopes of module variables
/// and methods, collected by a lightweight syntax walk without lowering any bodies.
pub struct ModuleItemScopes {
    pub(crate) vars: Vec<ModuleVarDecl>,
    pub(crate) var_scopes:
        rustc_hash::FxHashMap<intern::NormName, crate::common_module_ref::EnvScope>,
    pub(crate) method_scopes:
        rustc_hash::FxHashMap<MethodOffset, crate::common_module_ref::EnvScope>,
}

impl ModuleItemScopes {
    pub fn collect(root: &syntax::SyntaxNode) -> Self {
        collect_module_vars_and_method_scopes(root)
    }

    pub(crate) fn method_env_scope(
        &self,
        base: MethodOffset,
    ) -> crate::common_module_ref::EnvScope {
        self.method_scopes.get(&base).copied().unwrap_or(crate::common_module_ref::EnvScope::all())
    }
}

/// Every module-level `Перем` of the file in source order, together with the enclosing
/// `#Если` environment scope of each `Перем` and of any method wrapped in a module-level
/// `#Если`. Both builders of `ModuleBodies` share this walk.
pub(crate) fn collect_module_vars_and_method_scopes(root: &syntax::SyntaxNode) -> ModuleItemScopes {
    let mut out = ModuleItemScopes {
        vars: Vec::new(),
        var_scopes: rustc_hash::FxHashMap::default(),
        method_scopes: rustc_hash::FxHashMap::default(),
    };
    walk_module_children(root, crate::common_module_ref::EnvScope::all(), &mut out);
    out
}

fn record_module_var_scope(
    var_scopes: &mut rustc_hash::FxHashMap<intern::NormName, crate::common_module_ref::EnvScope>,
    key: intern::NormName,
    scope: crate::common_module_ref::EnvScope,
) {
    var_scopes.entry(key).and_modify(|existing| *existing = existing.union(scope)).or_insert(scope);
}

fn walk_module_children(
    node: &syntax::SyntaxNode,
    scope: crate::common_module_ref::EnvScope,
    out: &mut ModuleItemScopes,
) {
    for child in node.children() {
        walk_module_item(&child, scope, out);
    }
}

fn walk_module_item(
    node: &syntax::SyntaxNode,
    scope: crate::common_module_ref::EnvScope,
    out: &mut ModuleItemScopes,
) {
    use syntax::SyntaxKind;

    match node.kind() {
        SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF => {
            if scope != crate::common_module_ref::EnvScope::all() {
                out.method_scopes.insert(MethodOffset::new(node.text_range().start()), scope);
            }
        }
        SyntaxKind::VAR_DEF => {
            let start = out.vars.len();
            collect_module_vars(node, &mut out.vars);
            for var in &out.vars[start..] {
                record_module_var_scope(
                    &mut out.var_scopes,
                    intern::NormName::intern(&var.name),
                    scope,
                );
            }
        }
        SyntaxKind::PRE_IF_DIR => {
            let mut rem = scope;
            let cond = crate::body::lower::preproc::parse_header_condition(node);
            let then_scope = rem.take_branch(&cond);
            for sub in node.children() {
                match sub.kind() {
                    SyntaxKind::PRE_EXPR => {}
                    SyntaxKind::PRE_ELSIF_CLAUSE => {
                        let elsif_cond = crate::body::lower::preproc::parse_header_condition(&sub);
                        let elsif_scope = rem.take_branch(&elsif_cond);
                        walk_module_children(&sub, elsif_scope, out);
                    }
                    SyntaxKind::PRE_ELSE_CLAUSE => {
                        walk_module_children(&sub, rem, out);
                    }
                    _ => walk_module_item(&sub, then_scope, out),
                }
            }
        }
        _ => walk_module_children(node, scope, out),
    }
}

fn collect_module_vars(var_def: &syntax::SyntaxNode, vars: &mut Vec<ModuleVarDecl>) {
    use syntax::ast::AstNode;

    let Some(var_def) = syntax::ast::VarDef::cast(var_def.clone()) else {
        return;
    };
    // `Экспорт` exports only the name it follows (`Перем А Экспорт, Б;`).
    for (token, is_export) in var_def.names_with_export() {
        vars.push(ModuleVarDecl {
            name: token.text().to_string(),
            range: token.text_range(),
            is_export,
        });
    }
}
