use crate::body_context::is_method_node;
use crate::{handlers, BodyContext, Diagnostic};
use hir::LocalRange;
use rustc_hash::FxHashSet;
use syntax::ast_utils::is_extension_directive;
use syntax::{NodeOrToken, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, WalkEvent};

const FLAG_DIRTY: u8 = 1 << 0;
const FLAG_LOGICAL_OP: u8 = 1 << 1;
const FLAG_DOT: u8 = 1 << 2;
const FLAG_BINARY_EXPR: u8 = 1 << 3;

/// One walk over the body's nodes and tokens for every single-pass check.
/// For module-level code the walk skips method subtrees, which their own
/// bodies cover, so each node of the file is visited exactly once.
pub fn collect_body_single_pass(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    if !ctx.config.any_enabled(crate::runner::SINGLE_PASS_DIAGNOSTICS) {
        return;
    }

    let _span = tracing::debug_span!("collect_body_single_pass").entered();

    let skip_methods = ctx.is_module_code();
    let mut preorder = ctx.root().preorder_with_tokens();
    let mut in_literal = false;
    let mut literal_parts: Vec<SyntaxToken> = Vec::new();
    let mut flag_stack: Vec<u8> = Vec::new();
    let mut dirty_exprs: FxHashSet<TextRange> = FxHashSet::default();
    let mut complex_assigns: FxHashSet<TextRange> = FxHashSet::default();
    let mut magic_date_candidates: Vec<SyntaxToken> = Vec::new();

    while let Some(event) = preorder.next() {
        match event {
            WalkEvent::Enter(NodeOrToken::Node(node)) => {
                // `skip_subtree` still emits the matching `Leave` for this node,
                // so push its frame before skipping to keep `flag_stack` balanced.
                flag_stack.push(0);
                if skip_methods && is_method_node(&node) {
                    preorder.skip_subtree();
                    continue;
                }
                if node.kind() == SyntaxKind::LITERAL {
                    in_literal = true;
                    literal_parts.clear();
                }
                if let Some(flags) = flag_stack.last_mut() {
                    if is_extension_directive(&NodeOrToken::Node(node.clone()))
                        || node.kind() == SyntaxKind::ERROR
                    {
                        *flags |= FLAG_DIRTY;
                    }
                    if node.kind() == SyntaxKind::BINARY_EXPR {
                        *flags |= FLAG_BINARY_EXPR;
                    }
                }
                check_node_handlers(&node, acc, ctx);
            }
            WalkEvent::Enter(NodeOrToken::Token(token)) => {
                if let Some(flags) = flag_stack.last_mut() {
                    if is_extension_directive(&NodeOrToken::Token(token.clone()))
                        || token.kind() == SyntaxKind::ERROR
                    {
                        *flags |= FLAG_DIRTY;
                    }
                    match token.kind() {
                        SyntaxKind::KW_AND | SyntaxKind::KW_OR => *flags |= FLAG_LOGICAL_OP,
                        SyntaxKind::DOT => *flags |= FLAG_DOT,
                        _ => {}
                    }
                }
                if in_literal
                    && matches!(
                        token.kind(),
                        SyntaxKind::STRING
                            | SyntaxKind::STRING_START
                            | SyntaxKind::STRING_PART
                            | SyntaxKind::STRING_TAIL
                    )
                {
                    literal_parts.push(token.clone());
                } else if !in_literal {
                    handlers::typo::check_bare_string_token(&token, acc, ctx);
                }
                check_token_handlers(&token, acc, ctx);
                if handlers::magic_date::is_candidate_token(&token) {
                    magic_date_candidates.push(token);
                }
            }
            WalkEvent::Leave(NodeOrToken::Node(node)) => {
                let flags = flag_stack.pop().unwrap_or(0);
                if let Some(parent_flags) = flag_stack.last_mut() {
                    *parent_flags |= flags;
                }
                if skip_methods && is_method_node(&node) {
                    continue;
                }
                match node.kind() {
                    SyntaxKind::EXPR => {
                        if flags & FLAG_DIRTY != 0 {
                            dirty_exprs.insert(node.text_range());
                        }
                    }
                    SyntaxKind::ASSIGN_STMT => {
                        if flags & (FLAG_DOT | FLAG_BINARY_EXPR) != 0 {
                            complex_assigns.insert(node.text_range());
                        }
                    }
                    SyntaxKind::UNARY_EXPR | SyntaxKind::BINARY_EXPR => {
                        handlers::double_negatives::check_node(
                            &node,
                            flags & FLAG_LOGICAL_OP != 0,
                            acc,
                            ctx,
                        );
                    }
                    SyntaxKind::LITERAL => {
                        if !literal_parts.is_empty() {
                            handlers::typo::check_string_literal_parts(&literal_parts, acc, ctx);
                            literal_parts.clear();
                        }
                        in_literal = false;
                    }
                    SyntaxKind::TERNARY_EXPR => {
                        handlers::useless_ternary_operator::check_node(
                            &node,
                            &dirty_exprs,
                            acc,
                            ctx,
                        );
                    }
                    _ => {}
                }
            }
            WalkEvent::Leave(NodeOrToken::Token(_)) => {}
        }
    }

    for token in &magic_date_candidates {
        handlers::magic_date::check_token(token, &complex_assigns, acc, ctx);
    }
}

#[inline]
fn check_node_handlers(
    node: &SyntaxNode,
    acc: &mut Vec<Diagnostic<LocalRange>>,
    ctx: &BodyContext,
) {
    handlers::unknown_preprocessor_symbol::check_node(node, acc, ctx);
    handlers::typo::check_node(node, acc, ctx);
    handlers::nested_ternary_operator::check_node(node, acc, ctx);
    handlers::postfix_access_on_expression::check_node(node, acc, ctx);
}

#[inline]
fn check_token_handlers(
    token: &SyntaxToken,
    acc: &mut Vec<Diagnostic<LocalRange>>,
    ctx: &BodyContext,
) {
    handlers::yo_letter_usage::check_token(token, acc, ctx);
    handlers::using_hardcode_path::check_token(token, acc, ctx);
}

#[cfg(test)]
mod tests {
    use crate::{DiagnosticCode, DiagnosticsConfig};

    #[test]
    fn one_string_occurrence_inside_a_method_emits_one_raw_typo() {
        let source = "Процедура Тест()\n\tСообщить(\"гатово\");\nКонецПроцедуры";
        let (db, file_id) = crate::test_utils::create_test_db(source);
        let provider = ide_db::SalsaProvider::new(&db, None);
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::Typo);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);
        let diagnostics = crate::body::for_each_body_context(&ctx, |body_ctx, acc| {
            super::collect_body_single_pass(body_ctx, acc)
        });
        let typos: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::Typo)
            .collect();

        assert_eq!(typos.len(), 1);
        let start: usize = typos[0].range.start().into();
        let end: usize = typos[0].range.end().into();
        assert_eq!(source.get(start..end), Some("гатово"));
    }
}
