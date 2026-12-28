use intern::NormName;
use rustc_hash::FxHashSet;
use syntax::{SyntaxKind, SyntaxNode};
use text_size::TextRange;

use crate::body::BodyDiagnostic;

use super::LoweringCtx;

/// Reports the labels of a lowered body that no `Перейти` in it names.
///
/// `root` is the tree the body was lowered from. The jumps are read off its tokens rather than
/// off the statements: a jump inside a removed or torn conditional fragment is not lowered, and
/// its label is still not an orphan.
pub(super) fn emit_labels_without_goto(ctx: &mut LoweringCtx, root: &SyntaxNode) {
    let labels = std::mem::take(&mut ctx.labels);
    if labels.is_empty() {
        return;
    }

    let targets = goto_targets(root);
    for (name, node) in labels {
        if targets.contains(&NormName::intern(name.text())) {
            continue;
        }
        let find = |kind| {
            node.children_with_tokens().filter_map(|el| el.into_token()).find(|t| t.kind() == kind)
        };
        // A label still being typed is the parser's to report.
        let (Some(tilde), Some(colon)) = (find(SyntaxKind::TILDE), find(SyntaxKind::COLON)) else {
            continue;
        };
        let needs_space = tilde.prev_token().is_some_and(|t| !t.kind().is_trivia())
            && colon.next_token().is_some_and(|t| !t.kind().is_trivia());
        let before_comment = std::iter::successors(colon.next_token(), |t| t.next_token())
            .find(|t| t.kind() != SyntaxKind::WHITESPACE)
            .is_some_and(|t| t.kind() == SyntaxKind::COMMENT);
        ctx.emit(BodyDiagnostic::LabelWithoutGoto {
            name: name.text().to_string(),
            needs_space,
            before_comment,
            range: TextRange::new(tilde.text_range().start(), colon.text_range().end()),
        });
    }
}

/// The names behind every `Перейти` under `root`, the methods of a module excluded: a label is
/// visible only in the body it stands in.
fn goto_targets(root: &SyntaxNode) -> FxHashSet<NormName> {
    let mut targets = FxHashSet::default();
    let mut after_goto = false;
    let mut walk = root.preorder_with_tokens();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(element) = event else { continue };
        let kind = element.kind();
        let Some(token) = element.as_token() else {
            if matches!(kind, SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF)
                && element.as_node() != Some(root)
            {
                walk.skip_subtree();
            }
            continue;
        };
        if kind == SyntaxKind::KW_GOTO {
            after_goto = true;
        } else if after_goto && !kind.is_trivia() && kind != SyntaxKind::TILDE {
            targets.insert(NormName::intern(token.text()));
            after_goto = false;
        }
    }
    targets
}
