//! Conditional groups (`#Если … #КонецЕсли`) as the compiler sees them: a
//! text-level choice of lines, made before the module is parsed.
//!
//! The platform evaluates the conditions for each environment and compiles
//! the lines of the branch that holds, so a group may tear a construct apart:
//! stand inside an expression, between `Если` and its `Тогда`, or give each
//! branch its own header for one shared body and one shared `КонецЕсли`.
//! Every environment then sees a whole construct, while the source as written
//! has none.
//!
//! A tree cannot hold every variant of such text at once. A group whose
//! branches each hold whole constructs keeps the structured reading — every
//! branch parsed, the group a container. A group that tears a construct is
//! read as one variant instead: the lines of one branch as code, its directive
//! lines and the other branches as opaque parts. What decides which group is
//! which, and which branch is read, is computed here once for the whole input.

use crate::parser::block_words::{block_word, is_name_after, Block, BlockWord};
use crate::parser::input::Sig;
use crate::parser::{Parser, MAX_NESTING_DEPTH};

/// A closed group, by positions among significant tokens.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Conditional {
    /// The `#Если`.
    pub(crate) open: usize,
    /// The `#КонецЕсли`.
    pub(crate) close: usize,
    /// Every branch holds whole constructs: what a branch opens it closes, it
    /// closes nothing opened outside it, and no clause word of an outer
    /// construct stands at its top level.
    pub(crate) balanced: bool,
    /// The branch read as code when the group tears a construct apart: from
    /// the first token after its header to the directive that ends it. `None`
    /// when no condition holds and there is no `#Иначе`.
    pub(crate) active: Option<(usize, usize)>,
    /// Whether the group has an `#Иначе` branch (so no environment skips the
    /// whole group).
    pub(crate) has_else: bool,
    /// Slice of this group's branches `(body_start, body_end)` inside
    /// [`Conditionals::branches`].
    branches_start: usize,
    branches_len: usize,
}

/// All closed conditional groups in an input, together with their branch spans.
pub(crate) struct Conditionals {
    groups: Vec<Conditional>,
    branches: Vec<(usize, usize)>,
}

impl Conditionals {
    pub(crate) fn at(&self, pos: usize) -> Option<Conditional> {
        self.groups.binary_search_by_key(&pos, |group| group.open).ok().map(|i| self.groups[i])
    }

    pub(crate) fn branches_of(&self, group: Conditional) -> &[(usize, usize)] {
        &self.branches[group.branches_start..group.branches_start + group.branches_len]
    }
}

/// One branch: where its code starts and ends, and whether it is taken.
struct Branch {
    body: (usize, usize),
    holds: bool,
}

/// The closed groups of the input, sorted by the position of their `#Если`.
///
/// A group whose header has no `Тогда` before the next directive of the
/// group is left out: its structure is not known, and it keeps whatever the
/// structured reading makes of it, errors included. So is a group without
/// `#КонецЕсли`. Directives inside text an extension removed are not
/// directives of the module and are not counted.
pub(crate) fn conditionals(kind: impl Fn(usize) -> Option<Sig>) -> Conditionals {
    let mut raw: Vec<(usize, Vec<usize>, usize)> = Vec::new();
    let mut open: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut pos = 0;
    while let Some(k) = kind(pos) {
        match k {
            T![PreIf] => open.push((pos, Vec::new())),
            T![PreElsIf] | T![PreElse] => {
                if let Some((_, clauses)) = open.last_mut() {
                    clauses.push(pos);
                }
            }
            T![PreEndIf] => {
                if let Some((start, clauses)) = open.pop() {
                    raw.push((start, clauses, pos));
                }
            }
            T![PreDelete] => {
                while !matches!(kind(pos + 1), Some(T![PreEndDelete]) | None) {
                    pos += 1;
                }
                pos += 1;
            }
            _ => {}
        }
        pos += 1;
    }

    // `raw` is in the order the groups close, so a nested group is decided
    // before the group around it asks about it.
    let mut decided: Vec<Conditional> = Vec::with_capacity(raw.len());
    let mut all_branches: Vec<(usize, usize)> = Vec::new();
    let mut by_open: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (start, clauses, close) in raw {
        let Some(branches) = branches(&kind, start, &clauses, close) else {
            continue;
        };
        let active = branches.iter().find(|branch| branch.holds).map(|branch| branch.body);
        let balanced = branches.iter().all(|branch| {
            let mut blocks = Vec::new();
            let whole = walk(&kind, branch.body, &mut blocks, &decided, &by_open, 0);
            whole && blocks.is_empty()
        });
        let has_else = clauses.iter().any(|&at| kind(at) == Some(T![PreElse]));
        let branches_start = all_branches.len();
        all_branches.extend(branches.iter().map(|branch| branch.body));
        let branches_len = branches.len();
        by_open.insert(start, decided.len());
        decided.push(Conditional {
            open: start,
            close,
            balanced,
            active,
            has_else,
            branches_start,
            branches_len,
        });
    }
    decided.sort_unstable_by_key(|group| group.open);
    Conditionals { groups: decided, branches: all_branches }
}

/// Whether the whole input holds whole constructs, read as the parser reads
/// it: what it opens it closes, and it closes or continues nothing else.
///
/// The decision about a group around a method depends on the method's text
/// only through this, so a method edited from one whole text to another
/// leaves every group around it decided as it was.
pub(crate) fn whole(kind: impl Fn(usize) -> Option<Sig>, conditionals: &Conditionals) -> bool {
    let groups = &conditionals.groups;
    let by_open = groups.iter().enumerate().map(|(index, group)| (group.open, index)).collect();
    let mut end = 0;
    while kind(end).is_some() {
        end += 1;
    }
    let mut blocks = Vec::new();
    walk(&kind, (0, end), &mut blocks, groups, &by_open, 0) && blocks.is_empty()
}

/// The branches of a group, or `None` when a header has no `Тогда`.
fn branches(
    kind: &impl Fn(usize) -> Option<Sig>,
    start: usize,
    clauses: &[usize],
    close: usize,
) -> Option<Vec<Branch>> {
    let directives: Vec<usize> = std::iter::once(start).chain(clauses.iter().copied()).collect();
    let mut branches = Vec::with_capacity(directives.len());
    for (index, &directive) in directives.iter().enumerate() {
        let end = directives.get(index + 1).copied().unwrap_or(close);
        if kind(directive) == Some(T![PreElse]) {
            branches.push(Branch { body: (directive + 1, end), holds: true });
            continue;
        }
        let then = (directive + 1..end).find(|&at| kind(at) == Some(T![KwThen]))?;
        let holds = Condition { kind, at: directive + 1, end: then, depth: 0 }.holds();
        branches.push(Branch { body: (then + 1, end), holds });
    }
    Some(branches)
}

/// A condition evaluated with every symbol defined.
///
/// Any fixed assignment would do for parsing: what matters is that the same
/// condition always picks the same branch, so a construct torn by several
/// groups with one condition is put together from halves that belong
/// together. Taking every symbol as defined is the assignment that needs no
/// list of symbols.
///
/// A condition nested deeper than the parser descends is taken as holding
/// whatever follows: the parser reports it, and the choice only has to be
/// the same every time.
struct Condition<'k, K> {
    kind: &'k K,
    at: usize,
    end: usize,
    depth: u32,
}

impl<K: Fn(usize) -> Option<Sig>> Condition<'_, K> {
    fn holds(mut self) -> bool {
        self.or()
    }

    fn peek(&self) -> Option<Sig> {
        if self.at < self.end {
            (self.kind)(self.at)
        } else {
            None
        }
    }

    fn or(&mut self) -> bool {
        let mut value = self.and();
        while self.peek() == Some(T![KwOr]) {
            self.at += 1;
            let rhs = self.and();
            value = value || rhs;
        }
        value
    }

    fn and(&mut self) -> bool {
        let mut value = self.operand();
        while self.peek() == Some(T![KwAnd]) {
            self.at += 1;
            let rhs = self.operand();
            value = value && rhs;
        }
        value
    }

    fn operand(&mut self) -> bool {
        if self.depth >= MAX_NESTING_DEPTH {
            self.at = self.end;
            return true;
        }
        self.depth += 1;
        let value = self.nested_operand();
        self.depth -= 1;
        value
    }

    fn nested_operand(&mut self) -> bool {
        match self.peek() {
            Some(T![KwNot]) => {
                self.at += 1;
                !self.operand()
            }
            Some(T![LParen]) => {
                self.at += 1;
                let value = self.or();
                if self.peek() == Some(T![RParen]) {
                    self.at += 1;
                }
                value
            }
            Some(_) => {
                self.at += 1;
                true
            }
            None => true,
        }
    }
}

/// Walks code from `range.0` to `range.1`, keeping the constructs it opens on
/// `blocks`. Returns `false` when the code closes or continues a construct it
/// did not open.
///
/// A nested group counts as the parser will read it: a balanced one as
/// nothing, since each of its branches is whole; a torn one as its branch.
///
/// A bracket left open or closed without its pair tears an expression, as a
/// block word does a statement.
///
/// An annotation counts as opening the declaration it belongs to: a range
/// that ends between the two gives one declaration a header per branch.
///
/// Torn groups nested deeper than the parser descends are not followed and
/// count as tearing: the parser reports the depth there anyway.
fn walk(
    kind: &impl Fn(usize) -> Option<Sig>,
    range: (usize, usize),
    blocks: &mut Vec<Block>,
    decided: &[Conditional],
    by_open: &std::collections::HashMap<usize, usize>,
    depth: u32,
) -> bool {
    if depth >= MAX_NESTING_DEPTH {
        return false;
    }
    let mut whole = true;
    let mut annotated = false;
    let mut brackets: i32 = 0;
    let mut at = range.0;
    while at < range.1 {
        let Some(k) = kind(at) else { break };
        if k == T![PreIf] {
            if let Some(group) = by_open.get(&at).map(|&index| decided[index]) {
                if !group.balanced {
                    if let Some(branch) = group.active {
                        whole &= walk(kind, branch, blocks, decided, by_open, depth + 1);
                    }
                }
                at = group.close + 1;
                continue;
            }
        }
        match k {
            T![LParen] | T![LBracket] => brackets += 1,
            T![RParen] | T![RBracket] => {
                brackets -= 1;
                whole &= brackets >= 0;
            }
            _ => {}
        }
        if k == T![PreDelete] {
            while at < range.1 && kind(at) != Some(T![PreEndDelete]) {
                at += 1;
            }
            at += 1;
            continue;
        }
        let previous = at.checked_sub(1).and_then(kind);
        if !is_name_after(previous) {
            if matches!(
                k,
                T![AnnAtClient]
                    | T![AnnAtServer]
                    | T![AnnAtServerNoContext]
                    | T![AnnAtClientAtServer]
                    | T![AnnAtClientAtServerNoContext]
                    | T![AnnBefore]
                    | T![AnnAfter]
                    | T![AnnAround]
                    | T![AnnChangeAndValidate]
                    | T![AnnOnMethodExtensionErrorProhibitModifyModule]
                    | T![AnnOnMethodExtensionErrorProhibitApplyExtension]
                    | T![AnnOnMethodExtensionErrorDontWarn]
                    | T![AnnCustom]
            ) {
                annotated = true;
            } else if matches!(k, T![KwProcedure] | T![KwFunction] | T![KwVar]) {
                annotated = false;
            }
            match block_word(k, previous) {
                Some(BlockWord::Opens(block)) => blocks.push(block),
                Some(BlockWord::Closes(block)) => {
                    if blocks.last() == Some(&block) {
                        blocks.pop();
                    } else {
                        whole = false;
                    }
                }
                Some(BlockWord::Continues(block)) if blocks.last() != Some(&block) => whole = false,
                Some(BlockWord::Continues(_)) | None => {}
            }
        }
        at += 1;
    }
    whole && !annotated && brackets == 0
}

impl Parser<'_> {
    fn kind_at(&self, at: usize) -> Option<Sig> {
        (at < self.end).then(|| self.input.kind(at)).flatten()
    }

    /// Where a look-ahead resumes past the torn-group part starting `n`
    /// tokens ahead, as an offset from here; `None` — no such part there.
    ///
    /// `pending` holds the branches the look-ahead itself entered: their ends
    /// are parts just as the ends of the branches being read are.
    pub(crate) fn torn_if_skip(
        &self,
        n: usize,
        pending: &mut Vec<(usize, usize)>,
    ) -> Option<usize> {
        let at = self.pos + n;
        match self.input.kind(at)? {
            T![PreIf] => {
                let group = self.conditional_at(at)?;
                let resume = match group.active {
                    Some((start, end)) => {
                        pending.push((end, group.close));
                        start
                    }
                    None => group.close + 1,
                };
                Some(resume - self.pos)
            }
            T![PreElsIf] | T![PreElse] | T![PreEndIf] => {
                if let Some(index) = pending.iter().position(|&(end, _)| end == at) {
                    let (_, close) = pending.remove(index);
                    Some(close + 1 - self.pos)
                } else {
                    self.open_torn_ifs
                        .iter()
                        .find(|&&(end, _, _)| end == at)
                        .map(|&(_, close, _)| close + 1 - self.pos)
                }
            }
            _ => None,
        }
    }

    /// Whether preprocessor or extension directives stand here and at least one
    /// compilation path through them can reach a token matching `is_part` (or
    /// ends in an unclosed directive / EOF, given the benefit of the doubt).
    pub(crate) fn directives_lead_to(&self, is_part: impl Fn(Sig) -> bool) -> bool {
        let is_directive = matches!(
            self.current(),
            Some(
                T![PreIf]
                    | T![PreElsIf]
                    | T![PreElse]
                    | T![PreEndIf]
                    | T![PreInsert]
                    | T![PreEndInsert]
                    | T![PreDelete]
                    | T![PreEndDelete]
                    | T![PreRegion]
                    | T![PreEndRegion]
            )
        );
        if !is_directive {
            return false;
        }
        let mut walk = HeaderDirectiveWalk {
            parser: self,
            visited: std::collections::HashSet::new(),
            is_part,
        };
        let mut reached_ends = Vec::new();
        walk.walk(self.pos, self.open_inline_inserts, None, 0, &mut reached_ends)
    }
}

struct HeaderDirectiveWalk<'p, 'a, F> {
    parser: &'p Parser<'a>,
    visited: std::collections::HashSet<(usize, u32)>,
    is_part: F,
}

impl<F: Fn(Sig) -> bool> HeaderDirectiveWalk<'_, '_, F> {
    fn walk(
        &mut self,
        mut at: usize,
        mut open: u32,
        stop_at: Option<usize>,
        depth: u32,
        reached_ends: &mut Vec<u32>,
    ) -> bool {
        const MAX_DIRECTIVE_VISITS: usize = 4096;
        loop {
            if stop_at == Some(at) {
                if !reached_ends.contains(&open) {
                    reached_ends.push(open);
                }
                return false;
            }
            if !self.visited.insert((at, open)) {
                return false;
            }
            if self.visited.len() > MAX_DIRECTIVE_VISITS {
                return true;
            }
            match self.parser.kind_at(at) {
                Some(T![PreRegion]) => {
                    at += 1;
                    if self.parser.kind_at(at) == Some(T![Ident])
                        && !self.parser.input.a_line_break_precedes(at)
                    {
                        at += 1;
                    }
                }
                Some(T![PreEndRegion]) => {
                    at += 1;
                }
                Some(T![PreInsert]) => {
                    open += 1;
                    at += 1;
                }
                Some(T![PreEndInsert]) => {
                    if open > 0 {
                        open -= 1;
                        at += 1;
                    } else {
                        return true;
                    }
                }
                Some(T![PreDelete]) => loop {
                    at += 1;
                    match self.parser.kind_at(at) {
                        Some(T![PreEndDelete]) => {
                            at += 1;
                            break;
                        }
                        Some(_) => {}
                        None => return true,
                    }
                },
                Some(T![PreEndDelete]) => return true,
                Some(T![PreIf]) => {
                    let Some(group) = self.parser.conditional_at(at) else {
                        return true;
                    };
                    if depth >= MAX_NESTING_DEPTH {
                        return true;
                    }
                    let mut exit_opens = Vec::new();
                    let branches = self.parser.conditionals().branches_of(group);
                    for &(start, end) in branches {
                        if self.walk(start, open, Some(end), depth + 1, &mut exit_opens) {
                            return true;
                        }
                    }
                    if !group.has_else && !exit_opens.contains(&open) {
                        exit_opens.push(open);
                    }
                    let Some(last_open) = exit_opens.pop() else {
                        return false;
                    };
                    for next_open in exit_opens {
                        if self.walk(group.close + 1, next_open, stop_at, depth, reached_ends) {
                            return true;
                        }
                    }
                    at = group.close + 1;
                    open = last_open;
                }
                Some(T![PreElsIf] | T![PreElse] | T![PreEndIf]) => {
                    if let Some(&(_, close, _)) =
                        self.parser.open_torn_ifs.iter().find(|&&(end, _, _)| end == at)
                    {
                        at = close + 1;
                    } else {
                        return true;
                    }
                }
                Some(kind) => return (self.is_part)(kind),
                None => return true,
            }
        }
    }
}
