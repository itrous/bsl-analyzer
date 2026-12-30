use ide_db::RootDatabase;

use super::Candidate;
use crate::completion::fuzzy::PrefixMatcher;
use crate::completion::{CompletionItem, CompletionItemKind};

/// Variables the module body creates by an assignment reaching the cursor.
pub(super) fn complete_module_code_variables<DB: RootDatabase>(
    db: &DB,
    file_id: vfs::FileId,
    offset: syntax::TextSize,
    matcher: &PrefixMatcher,
) -> Vec<Candidate> {
    hir::module_code_locals_at(db, file_id, offset)
        .into_iter()
        .filter(|(name, _)| matcher.admits(name.as_str()))
        .map(|(name, ty)| (assigned_variable_item(&name), ty))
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
