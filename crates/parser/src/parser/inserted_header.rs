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

use std::collections::{HashMap, HashSet};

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
    /// Insertions anchored directly to base text (opening a base-closed/base-continued/unclosed
    /// construct, or continuing/closing a base-opened construct).
    anchored: Vec<usize>,
    /// Undirected coupling edges between insertions that share a construct.
    coupled: Vec<(usize, usize)>,
    /// The constructs of the scope do not pair up, so nothing is concluded about it.
    unpaired: bool,
}

impl Scope {
    fn link(&mut self, opened_by: Option<usize>, current: Option<usize>) {
        match (opened_by, current) {
            (Some(open_ins), None) => self.anchored.push(open_ins),
            (None, Some(cur_ins)) => self.anchored.push(cur_ins),
            (Some(open_ins), Some(cur_ins)) if open_ins != cur_ins => {
                self.coupled.push((open_ins, cur_ins));
            }
            _ => {}
        }
    }

    fn continue_block(&mut self, block: Block) {
        match self.blocks.last().copied() {
            Some((opened, opened_by)) if opened == block => self.link(opened_by, self.insertion),
            _ => self.unpaired = true,
        }
    }

    fn close(&mut self, block: Block) {
        match self.blocks.pop() {
            Some((opened, opened_by)) if opened == block => self.link(opened_by, self.insertion),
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
        if self.anchored.is_empty() {
            return Vec::new();
        }
        if self.coupled.is_empty() {
            self.anchored.sort_unstable();
            self.anchored.dedup();
            return self.anchored;
        }
        // Linear-time BFS across coupled insertions so every component with at least one
        // base-anchored insertion is parsed as code together.
        let mut adj: HashMap<usize, Vec<usize>> = HashMap::new();
        for (a, b) in self.coupled {
            adj.entry(a).or_default().push(b);
            adj.entry(b).or_default().push(a);
        }
        let mut visited: HashSet<usize> = HashSet::with_capacity(self.anchored.len());
        let mut stack: Vec<usize> = Vec::with_capacity(self.anchored.len());
        for ins in self.anchored {
            if visited.insert(ins) {
                stack.push(ins);
            }
        }
        while let Some(node) = stack.pop() {
            if let Some(neighbors) = adj.get(&node) {
                for &next in neighbors {
                    if visited.insert(next) {
                        stack.push(next);
                    }
                }
            }
        }
        let mut active: Vec<usize> = visited.into_iter().collect();
        active.sort_unstable();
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

fn contains_insert_marker(kind: &impl Fn(usize) -> Option<Sig>, start: usize, end: usize) -> bool {
    let mut pos = start;
    while pos <= end {
        match kind(pos) {
            Some(T![PreInsert] | T![PreEndInsert]) => return true,
            Some(T![PreDelete]) => {
                while pos < end && !matches!(kind(pos + 1), Some(T![PreEndDelete]) | None) {
                    pos += 1;
                }
                pos += 1;
            }
            None => break,
            _ => {}
        }
        pos += 1;
    }
    false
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
                if depth < MAX_NESTING_DEPTH {
                    if let Some(group) = conditionals.at(pos) {
                        if scope.insertion.is_none() {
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
                        } else if !contains_insert_marker(kind, pos, group.close) {
                            // A conditional group entirely inside one insertion: balanced branches
                            // stay local to that insertion, while a torn one contributes its active
                            // branch under the same `scope.insertion`.
                            if !group.balanced {
                                if let Some(branch) = group.active {
                                    walk_range(kind, conditionals, branch, scope, found, depth + 1);
                                }
                            }
                            pos = group.close + 1;
                            continue;
                        }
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
                Some(BlockWord::Continues(block)) => scope.continue_block(block),
                Some(BlockWord::Closes(block)) => scope.close(block),
                None => {}
            },
        }
        pos += 1;
    }
}
