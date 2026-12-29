use intern::NormName;
use rustc_hash::FxHashSet;
use syntax::{SyntaxKind, SyntaxNode};
use text_size::TextRange;

use crate::body::BodyDiagnostic;

use super::LoweringCtx;

/// Reports the labels of a lowered body that no `Перейти` in it names.
///
/// `root` is the tree the body was lowered from. Parsed `GOTO_STMT` nodes provide targets in
/// normal code, while opaque preprocessor/error subtrees are scanned by tokens because jumps
/// inside `#Удаление`, `#Вставка`, or torn conditional arms are not lowered into `Body`.
pub(super) fn emit_labels_without_goto(ctx: &mut LoweringCtx, root: &SyntaxNode) {
    let labels = std::mem::take(&mut ctx.labels);
    if labels.is_empty() || has_unpaired_torn_if_part(root) {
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
        ctx.emit(BodyDiagnostic::LabelWithoutGoto {
            name: name.text().to_string(),
            range: TextRange::new(tilde.text_range().start(), colon.text_range().end()),
        });
    }
}

/// Whether a torn `#Если` crosses the boundary of `root`, leaving an alternative arm of the
/// same body outside what `goto_targets` traverses (either outside a detached method or inside
/// a conditionally opened/closed method skipped during module-code traversal).
fn has_unpaired_torn_if_part(root: &SyntaxNode) -> bool {
    let mut open = 0usize;
    let mut walk = root.preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(node) = event else { continue };
        match node.kind() {
            SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF if &node != root => {
                if open > 0 {
                    return true;
                }
                walk.skip_subtree();
            }
            SyntaxKind::PRE_TORN_IF_PART => {
                let first = node.first_token().map(|t| t.kind());
                let last = node.last_token().map(|t| t.kind());
                if first == Some(SyntaxKind::PRE_IF) {
                    if last != Some(SyntaxKind::PRE_END_IF) {
                        open += 1;
                    }
                } else if open > 0 {
                    open -= 1;
                } else {
                    return true;
                }
            }
            _ => {}
        }
    }
    open > 0
}

/// The names behind every `Перейти` under `root`, the methods of a module excluded: a label is
/// visible only in the body it stands in.
fn goto_targets(root: &SyntaxNode) -> FxHashSet<NormName> {
    let mut targets = FxHashSet::default();
    let mut walk = root.preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(node) = event else { continue };
        match node.kind() {
            SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF if &node != root => {
                walk.skip_subtree();
            }
            SyntaxKind::GOTO_STMT => {
                if let Some(name) = super::stmt::label_name_token(&node) {
                    targets.insert(NormName::intern(name.text()));
                }
                walk.skip_subtree();
            }
            SyntaxKind::PRE_TORN_IF_PART
            | SyntaxKind::PRE_DELETE_DIR
            | SyntaxKind::PRE_INSERT_DIR
            | SyntaxKind::ERROR => {
                scan_opaque_goto_targets(&node, &mut targets);
                walk.skip_subtree();
            }
            _ => {}
        }
    }
    targets
}

/// Scans tokens of an unparsed/opaque fragment (`#Удаление`, `#Вставка`, torn `#Если`, `ERROR`)
/// for `Перейти ~Label`, ignoring member accesses like `Объект.Перейти` and handling keyword
/// label names such as `Перейти ~Перейти`.
fn scan_opaque_goto_targets(node: &SyntaxNode, targets: &mut FxHashSet<NormName>) {
    enum State {
        Idle,
        AfterGoto,
        AfterTilde,
    }
    let mut state = State::Idle;
    let mut prev_sig: Option<SyntaxKind> = None;

    for token in node.descendants_with_tokens().filter_map(|el| el.into_token()) {
        let kind = token.kind();
        if kind.is_trivia() {
            continue;
        }
        match state {
            State::Idle => {
                if kind == SyntaxKind::KW_GOTO && prev_sig != Some(SyntaxKind::DOT) {
                    state = State::AfterGoto;
                }
            }
            State::AfterGoto => match kind {
                SyntaxKind::TILDE => state = State::AfterTilde,
                SyntaxKind::IDENT => {
                    targets.insert(NormName::intern(token.text()));
                    state = State::Idle;
                }
                SyntaxKind::KW_GOTO if prev_sig != Some(SyntaxKind::DOT) => {
                    state = State::AfterGoto;
                }
                _ => state = State::Idle,
            },
            State::AfterTilde => {
                if kind == SyntaxKind::IDENT || kind.is_keyword() {
                    targets.insert(NormName::intern(token.text()));
                }
                state = State::Idle;
            }
        }
        prev_sig = Some(kind);
    }
}
