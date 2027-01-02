//! An extension module with the code of its `#Вставка` blocks read as code.
//!
//! The module's own parse keeps an insertion as raw tokens, and the
//! [effective module](crate::effective_module) reads it spliced into the base module, for
//! diagnostics. The call graph and the references need it under the extension method's own
//! key and positions, and the base module has no say in what an insertion calls: depending
//! on its text would make an edit of the base stale the extension's edges. So the
//! directives are blanked where they stand, and every offset of the module stays valid.

use std::sync::Arc;

use base_db::FileIdInput;
use syntax::{Parse, SyntaxNode};
use vfs::FileId;

use crate::{
    call_graph::{extract_call_summary_with_cancellation, CallerId, ModuleCallSummary},
    extension_merge::blank_directives,
    item_tree::{AnnotationKind, ItemTree},
    method_body::lower_detached_method,
    method_syntax::detach,
    symbol_tree::method_node_at,
    DefDatabase, MethodOffset, ModuleBodies, ModuleId, ModuleItemScopes, ModuleMetadata,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertedCode {
    /// The whole module, at the offsets of its own text.
    pub parse: Parse<SyntaxNode>,
    /// The bodies of the methods that insert code, and of no other method.
    pub bodies: ModuleBodies,
}

fn inserted_code_heap(code: &Option<Arc<InsertedCode>>) -> usize {
    code.as_ref().map_or(0, |code| {
        code.parse.heap_bytes()
            + std::mem::size_of_val(code.parse.errors())
            + code.bodies.estimated_heap()
    })
}

pub(crate) fn set_lru_capacity(db: &mut dyn DefDatabase, capacity: usize) {
    inserted_code_query::set_lru_capacity(db, capacity);
}

pub(crate) fn method_body<'db>(
    db: &'db dyn DefDatabase,
    inserted: Option<&'db InsertedCode>,
    method: crate::MethodId,
) -> &'db crate::Body {
    inserted
        .and_then(|code| code.bodies.body(method.local_id))
        .unwrap_or_else(|| db.method_body_ref(crate::MethodIdInput::new(db, method)))
}

#[salsa::tracked(lru = 64, heap_size = inserted_code_heap, returns(ref))]
fn inserted_code_query<'db>(
    db: &'db dyn DefDatabase,
    file_id_input: FileIdInput<'db>,
) -> Option<Arc<InsertedCode>> {
    let file_id = file_id_input.file_id(db);
    let _span = tracing::info_span!("inserted_code", ?file_id).entered();
    let (text, inserting) = blank_directives(&db.parse_ref(file_id).syntax_node())?;
    let parse = parser::parse_with_shared_cache(&text);
    let mut methods = Vec::new();
    for item in db.item_tree_ref(file_id).methods() {
        let range = item.source_range();
        // An insertion that does not parse as a part of its method can swallow the
        // neighbours. The module's own tree is right about them, so it stays in use.
        let node = method_node_at(&parse, range, item.is_function())?;
        if inserting.contains(&range) {
            let lowered = lower_detached_method(&detach(&node), item.is_function());
            methods.push((item.key(), Arc::new(lowered), MethodOffset::new(range.start())));
        }
    }
    let scopes = ModuleItemScopes::collect(&parse.syntax_node());
    let bodies = ModuleBodies::assemble(methods.into_iter(), scopes, None);
    Some(Arc::new(InsertedCode { parse, bodies }))
}

/// The module read with the code it inserts, `None` when it inserts none. The item tree
/// answers for every module without `&ИзменениеИКонтроль`, which is nearly all of them.
pub fn inserted_code(db: &dyn DefDatabase, file_id: FileId) -> Option<&InsertedCode> {
    let changes_methods = db.item_tree_ref(file_id).methods().any(|method| {
        method.annotations().iter().any(|a| a.kind == AnnotationKind::ChangeAndValidate)
    });
    if !changes_methods {
        return None;
    }
    inserted_code_query(db, FileIdInput::new(db, file_id)).as_deref()
}

/// Replace the calls and the idle handlers `summary` records for the methods that insert code
/// with those of the inserted reading. Replacing, not adding: a part of an insertion the
/// parser already reads in place, such as an `Если` header inserted for a deleted one, would
/// be counted twice.
///
/// Notification candidates stay as they are: they name expressions of the module's own
/// bodies, and inference looks them up there.
pub(crate) fn apply_inserted_code(
    db: &dyn DefDatabase,
    module: ModuleId,
    item_tree: &ItemTree,
    metadata: &ModuleMetadata,
    summary: &mut ModuleCallSummary,
) {
    let Some(code) = inserted_code(db, module.file_id) else { return };
    if code.bodies.is_empty() {
        return;
    }
    let inserted = extract_call_summary_with_cancellation(
        item_tree,
        &code.bodies,
        &[],
        Some(metadata),
        &mut || db.unwind_if_revision_cancelled(),
    );
    let kept = |caller: CallerId| match caller {
        CallerId::Method(key) => code.bodies.body(key).is_none(),
        CallerId::ModuleCode => true,
    };
    summary.call_edges.retain(|edge| kept(edge.caller));
    summary.call_edges.extend(inserted.call_edges);
    summary.idle_handler_regs.retain(|reg| kept(reg.caller));
    summary.idle_handler_regs.extend(inserted.idle_handler_regs);
    summary.set_action_regs.retain(|reg| kept(reg.caller));
    summary.set_action_regs.extend(inserted.set_action_regs);
    summary.binds_computed_callback |= inserted.binds_computed_callback;
    if !inserted.name_literal_refs.is_empty() {
        summary.name_literal_refs.extend(inserted.name_literal_refs);
        summary.name_literal_refs.sort_unstable();
        summary.name_literal_refs.dedup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserted_code_heap_counts_parse_and_bodies() {
        let source = "&ИзменениеИКонтроль(\"М\")\nПроцедура Р_М()\n\
                      #Вставка\nА();\n#КонецВставки\nКонецПроцедуры\n";
        let parse = parser::parse_with_shared_cache(source);
        let scopes = ModuleItemScopes::collect(&parse.syntax_node());
        let bodies = ModuleBodies::assemble(std::iter::empty(), scopes, None);
        let expected =
            parse.heap_bytes() + std::mem::size_of_val(parse.errors()) + bodies.estimated_heap();
        let entry = Some(Arc::new(InsertedCode { parse, bodies }));
        assert_eq!(inserted_code_heap(&entry), expected);
        assert!(inserted_code_heap(&entry) > 0);
        assert_eq!(inserted_code_heap(&None), 0);
    }
}
