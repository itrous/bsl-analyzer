//! Insertions (`#Вставка … #КонецВставки`) that share a construct with text outside of
//! insertions.
//!
//! An extension replaces the header of a statement by deleting it and inserting its own, or
//! splits/closes a base construct; the rest of the construct stays in the text of the base. Such
//! an insertion (and any other insertion coupled to it by a shared construct) cannot be kept as
//! an opaque part: the remaining part in the base would be left unmatched. It is read as code
//! instead, its two markers standing among the statements.
//!
//! An insertion whose constructs are closed only by other insertions, with no link to base text,
//! stays opaque, as all of them do.

use crate::parser::block_words::{block_word, Block, BlockWord};
use crate::parser::input::Sig;
use crate::parser::{torn_if, Parser, MAX_NESTING_DEPTH};

impl Parser<'_> {
    /// Whether the `#Вставка` here participates in a construct whose other end is outside of
    /// insertions or missing. Decided once for the whole input, as the pairs of markers are.
    pub(crate) fn at_inserted_header(&self) -> bool {
        self.inserted_headers
            .get_or_init(|| {
                inserted_headers(|pos| self.input.kind(pos), self.conditionals(), self.input.len())
            })
            .binary_search(&self.pos)
            .is_ok()
    }
}

/// The scope (method or module code) being walked.
#[derive(Default)]
struct Scope {
    /// The constructs open here, each with the insertion that opened it.
    blocks: Vec<(Block, Option<usize>)>,
    /// The insertion being read.
    insertion: Option<usize>,
    /// Insertions anchored directly to base text (opening a base-closed or unclosed construct,
    /// or closing a base-opened construct).
    anchored: Vec<usize>,
    /// Undirected coupling edges between insertions that share a construct.
    coupled: Vec<(usize, usize)>,
    /// The constructs of the scope do not pair up, so nothing is concluded about it.
    unpaired: bool,
}

impl Scope {
    fn close(&mut self, block: Block) {
        match self.blocks.pop() {
            Some((opened, opened_by)) if opened == block => match (opened_by, self.insertion) {
                (Some(open_ins), None) => self.anchored.push(open_ins),
                (None, Some(close_ins)) => self.anchored.push(close_ins),
                (Some(open_ins), Some(close_ins)) if open_ins != close_ins => {
                    self.coupled.push((open_ins, close_ins));
                }
                _ => {}
            },
            _ => self.unpaired = true,
        }
    }

    fn headers(mut self) -> Vec<usize> {
        if self.unpaired || self.insertion.is_some() {
            return Vec::new();
        }
        for &(_, opened_by) in &self.blocks {
            if let Some(open_ins) = opened_by {
                self.anchored.push(open_ins);
            }
        }
        self.anchored.sort_unstable();
        self.anchored.dedup();
        if self.anchored.is_empty() || self.coupled.is_empty() {
            return self.anchored;
        }
        // Propagate base-anchoring across every insertion coupled by a shared construct so no
        // half of an insertion-to-insertion pair stays opaque while the other is parsed as code.
        let mut active = self.anchored;
        let mut changed = true;
        while changed {
            changed = false;
            for &(a, b) in &self.coupled {
                let has_a = active.binary_search(&a).is_ok();
                let has_b = active.binary_search(&b).is_ok();
                if has_a != has_b {
                    let missing = if has_a { b } else { a };
                    if let Err(idx) = active.binary_search(&missing) {
                        active.insert(idx, missing);
                        changed = true;
                    }
                }
            }
        }
        active
    }
}

fn inserted_headers(
    kind: impl Fn(usize) -> Option<Sig>,
    conditionals: &torn_if::Conditionals,
    len: usize,
) -> Vec<usize> {
    let mut found = Vec::new();
    let mut scope = Scope::default();
    walk_range(&kind, conditionals, (0, len), &mut scope, &mut found, 0);
    found.extend(scope.headers());
    found.sort_unstable();
    found.dedup();
    found
}

fn walk_range(
    kind: &impl Fn(usize) -> Option<Sig>,
    conditionals: &torn_if::Conditionals,
    range: (usize, usize),
    scope: &mut Scope,
    found: &mut Vec<usize>,
    depth: u32,
) {
    let mut pos = range.0;
    while pos < range.1 {
        let Some(word) = kind(pos) else { break };
        match word {
            T![PreInsert] => {
                scope.unpaired |= scope.insertion.is_some();
                scope.insertion = Some(pos);
            }
            T![PreEndInsert] => {
                scope.unpaired |= scope.insertion.is_none();
                scope.insertion = None;
            }
            T![PreDelete] => {
                while pos + 1 < range.1 && !matches!(kind(pos + 1), Some(T![PreEndDelete]) | None) {
                    pos += 1;
                }
                pos += 1;
            }
            T![PreIf] => {
                if scope.insertion.is_none() && depth < MAX_NESTING_DEPTH {
                    if let Some(group) = conditionals.at(pos) {
                        if group.balanced {
                            for &branch in conditionals.branches_of(group) {
                                let mut branch_scope = Scope::default();
                                walk_range(
                                    kind,
                                    conditionals,
                                    branch,
                                    &mut branch_scope,
                                    found,
                                    depth + 1,
                                );
                                found.extend(branch_scope.headers());
                            }
                        } else if let Some(branch) = group.active {
                            walk_range(kind, conditionals, branch, scope, found, depth + 1);
                        }
                        pos = group.close + 1;
                        continue;
                    }
                }
                scope.unpaired = true;
            }
            T![PreElsIf] | T![PreElse] | T![PreEndIf] => {
                scope.unpaired = true;
            }
            _ => match block_word(word, pos.checked_sub(1).and_then(kind)) {
                Some(BlockWord::Opens(Block::Procedure | Block::Function)) => {
                    found.extend(std::mem::take(scope).headers());
                }
                Some(BlockWord::Closes(Block::Procedure | Block::Function)) => {
                    found.extend(std::mem::take(scope).headers());
                }
                Some(BlockWord::Opens(block)) => scope.blocks.push((block, scope.insertion)),
                Some(BlockWord::Closes(block)) => scope.close(block),
                Some(BlockWord::Continues(_)) | None => {}
            },
        }
        pos += 1;
    }
}
