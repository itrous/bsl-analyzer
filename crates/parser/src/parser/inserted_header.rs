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
        self.is_inserted_header_at(self.pos)
    }

    pub(crate) fn is_inserted_header_at(&self, pos: usize) -> bool {
        self.inserted_headers
            .get_or_init(|| {
                inserted_headers(|at| self.input.kind(at), self.conditionals(), self.input.len())
            })
            .binary_search(&pos)
            .is_ok()
    }

    /// Skips closing/deleted inline directives (`#КонецВставки` while an inline
    /// insert is open, torn `#Если` branch ends, closed `#Удаление..#КонецУдаления`),
    /// and optionally `#Вставка` markers already chosen as inline code by
    /// `inserted_header`. Returns `None` if an unclosed `#Удаление` reaches EOF.
    fn skip_closing_inline_directives(&self, include_inserted_headers: bool) -> Option<usize> {
        let mut open = self.open_inline_inserts;
        let mut pending = Vec::new();
        let mut n = 0;
        loop {
            if self.nth(n) != Some(T![PreIf]) {
                if let Some(resume) = self.torn_if_skip(n, &mut pending) {
                    n = resume;
                    continue;
                }
            }
            match self.nth(n) {
                Some(T![PreInsert])
                    if include_inserted_headers && self.is_inserted_header_at(self.pos + n) =>
                {
                    open += 1;
                    n += 1;
                }
                Some(T![PreEndInsert]) if open > 0 => {
                    open -= 1;
                    n += 1;
                }
                Some(T![PreDelete]) => loop {
                    n += 1;
                    match self.nth(n) {
                        Some(T![PreEndDelete]) => {
                            n += 1;
                            break;
                        }
                        Some(_) => {}
                        None => return None,
                    }
                },
                _ => return Some(n),
            }
        }
    }

    /// Whether closing/deleted inline directives (or an `#Вставка` already
    /// classified as code by `inserted_header`) lead directly to a token
    /// satisfying `continues`.
    pub(crate) fn at_closing_inline_directives_before(
        &self,
        continues: impl Fn(Sig) -> bool,
    ) -> bool {
        self.skip_closing_inline_directives(true)
            .is_some_and(|n| n > 0 && self.nth(n).is_some_and(continues))
    }

    /// Whether a complete (closed) run of closing/deleted inline directives
    /// stands here (`#КонецВставки` while an inline insert is open, torn `#Если`
    /// branch ends, closed `#Удаление..#КонецУдаления`). Returns `false` when
    /// none stand here or when an unclosed `#Удаление` reaches EOF.
    pub(crate) fn at_closed_closing_inline_directives(&self) -> bool {
        self.skip_closing_inline_directives(false).is_some_and(|n| n > 0)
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
        visited.into_iter().collect()
    }
}

fn inserted_headers(
    kind: impl Fn(usize) -> Option<Sig>,
    conditionals: &torn_if::Conditionals,
    len: usize,
) -> Vec<usize> {
    let insert_markers = insert_marker_prefix_counts(&kind, len);
    let mut found = Vec::new();
    let mut scope = Scope::default();
    walk_range(&kind, conditionals, &insert_markers, (0, len), &mut scope, &mut found, 0);
    found.extend(scope.headers());
    found.sort_unstable();
    found.dedup();
    found
}

/// Prefix count of active `#Вставка`/`#КонецВставки` markers (ignoring removed `#Удаление` spans),
/// so checking whether a `#Если..#КонецЕсли` range crosses an insertion boundary is O(1).
fn insert_marker_prefix_counts(kind: &impl Fn(usize) -> Option<Sig>, len: usize) -> Vec<u32> {
    let mut counts = vec![0u32; len + 1];
    let mut count = 0u32;
    let mut pos = 0;
    while pos < len {
        match kind(pos) {
            Some(T![PreInsert] | T![PreEndInsert]) => {
                count += 1;
                counts[pos + 1] = count;
                pos += 1;
            }
            Some(T![PreDelete]) => {
                counts[pos + 1] = count;
                pos += 1;
                while pos < len {
                    let is_end = kind(pos) == Some(T![PreEndDelete]);
                    counts[pos + 1] = count;
                    pos += 1;
                    if is_end {
                        break;
                    }
                }
            }
            _ => {
                counts[pos + 1] = count;
                pos += 1;
            }
        }
    }
    counts
}

fn walk_range(
    kind: &impl Fn(usize) -> Option<Sig>,
    conditionals: &torn_if::Conditionals,
    insert_markers: &[u32],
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
                                        insert_markers,
                                        branch,
                                        &mut branch_scope,
                                        found,
                                        depth + 1,
                                    );
                                    found.extend(branch_scope.headers());
                                }
                            } else if let Some(branch) = group.active {
                                walk_range(
                                    kind,
                                    conditionals,
                                    insert_markers,
                                    branch,
                                    scope,
                                    found,
                                    depth + 1,
                                );
                            }
                            pos = group.close + 1;
                            continue;
                        } else if insert_markers[group.close + 1] == insert_markers[pos] {
                            // A conditional group entirely inside one insertion: balanced branches
                            // stay local to that insertion, while a torn one contributes its active
                            // branch under the same `scope.insertion`.
                            if !group.balanced {
                                if let Some(branch) = group.active {
                                    walk_range(
                                        kind,
                                        conditionals,
                                        insert_markers,
                                        branch,
                                        scope,
                                        found,
                                        depth + 1,
                                    );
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
