use hir::DefWithBodyId;
use ide_db::RootDatabase;

use super::Candidate;
use crate::completion::fuzzy::PrefixMatcher;
use crate::completion::{CompletionItem, CompletionItemKind};

/// Variables the module body creates by an assignment above the cursor.
///
/// Module code runs top to bottom once, so a name assigned only below the cursor
/// holds nothing yet. A name declared with `Перем` is not an implicit local: it comes
/// with the module's own symbols.
pub(super) fn complete_module_code_variables<DB: RootDatabase>(
    db: &DB,
    file_id: vfs::FileId,
    offset: syntax::TextSize,
    matcher: &PrefixMatcher,
) -> Vec<Candidate> {
    let bodies = db.module_bodies(hir::ModuleId::new(file_id));
    let Some(code) = bodies.module_code_result() else {
        return Vec::new();
    };
    let source_map = code.source_map();
    let routed = hir::infer_owner(db, file_id, DefWithBodyId::ModuleCode);

    routed
        .implicit_locals()
        .values()
        .filter(|info| matcher.admits(info.name.as_str()))
        .filter(|info| {
            info.assignments.iter().any(|assignment| {
                source_map.expr_range(assignment.target).is_some_and(|target| target.end() < offset)
            })
        })
        .map(|info| (assigned_variable_item(&info.name), Some(info.ty)))
        .collect()
}

pub(super) fn assigned_variable_item(name: &hir::Name) -> CompletionItem {
    CompletionItem {
        label: name.as_str().to_string(),
        detail: Some("Переменная".to_string()),
        kind: CompletionItemKind::Variable,
        insert_text: name.as_str().to_string(),
        documentation: None,
        sort_text: None,
        filter_text: None,
        source: None,
    }
}
