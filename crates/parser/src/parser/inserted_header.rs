//! Insertions (`#Вставка … #КонецВставки`) that open a construct the text around them closes.
//!
//! An extension replaces the header of a statement by deleting it and inserting its own; the body
//! and the closing word stay in the text of the base. Such an insertion cannot be kept as an
//! opaque part: the closing word would be left without a construct. It is read as code instead,
//! its two markers standing among the statements.
//!
//! An insertion whose construct is closed by another insertion stays opaque, as both of them do.

use crate::parser::block_words::{block_word, Block, BlockWord};
use crate::parser::input::Sig;
use crate::parser::Parser;

impl Parser<'_> {
    /// Whether the `#Вставка` here opens a construct that is closed outside of insertions or
    /// never. Decided once for the whole input, as the pairs of markers are.
    pub(crate) fn at_inserted_header(&self) -> bool {
        self.inserted_headers
            .get_or_init(|| inserted_headers(|pos| self.input.kind(pos)))
            .binary_search(&self.pos)
            .is_ok()
    }
}

/// The method being walked.
#[derive(Default)]
struct Method {
    /// The constructs open here, each with the insertion that opened it.
    blocks: Vec<(Block, Option<usize>)>,
    /// How many constructs were open at each `#Если` still open.
    groups: Vec<usize>,
    /// The insertion being read.
    insertion: Option<usize>,
    /// An insertion that left a construct open, and whether the text of the base closes it.
    left_open: Vec<(usize, bool)>,
    /// The constructs of the method do not pair up, so nothing is concluded about it.
    unpaired: bool,
}

impl Method {
    fn close(&mut self, block: Block) {
        match self.blocks.pop() {
            Some((opened, by)) if opened == block => {
                if let Some(by) = by.filter(|_| by != self.insertion) {
                    self.left_open.push((by, self.insertion.is_none()));
                }
            }
            _ => self.unpaired = true,
        }
        self.unpaired |= self.groups.last().is_some_and(|&open| self.blocks.len() < open);
    }

    /// Branches of a `#Если` are alternatives, so a construct torn by one has no single closer.
    fn end_branch(&mut self) {
        self.unpaired |= self.groups.last().is_some_and(|&open| self.blocks.len() != open);
    }

    fn headers(mut self) -> impl Iterator<Item = usize> {
        if self.unpaired || self.insertion.is_some() {
            self.left_open.clear();
        } else {
            let never_closed = self.blocks.iter().filter_map(|&(_, by)| by);
            self.left_open.extend(never_closed.map(|by| (by, true)));
        }
        self.left_open.sort_unstable();
        // The construct another insertion closes sorts first and decides for the insertion.
        self.left_open.dedup_by_key(|&mut (by, _)| by);
        self.left_open.into_iter().filter(|&(_, by_base)| by_base).map(|(by, _)| by)
    }
}

fn inserted_headers(kind: impl Fn(usize) -> Option<Sig>) -> Vec<usize> {
    let mut found = Vec::new();
    let mut method = Method::default();
    let mut pos = 0;
    while let Some(word) = kind(pos) {
        match word {
            T![PreInsert] => {
                method.unpaired |= method.insertion.is_some();
                method.insertion = Some(pos);
            }
            T![PreEndInsert] => method.insertion = None,
            T![PreDelete] => {
                while !matches!(kind(pos + 1), Some(T![PreEndDelete]) | None) {
                    pos += 1;
                }
                pos += 1;
            }
            T![PreIf] => method.groups.push(method.blocks.len()),
            T![PreElsIf] | T![PreElse] => method.end_branch(),
            T![PreEndIf] => {
                method.end_branch();
                method.groups.pop();
            }
            _ => match block_word(word, pos.checked_sub(1).and_then(&kind)) {
                Some(BlockWord::Opens(Block::Procedure | Block::Function)) => {
                    method = Method::default();
                }
                Some(BlockWord::Closes(Block::Procedure | Block::Function)) => {
                    found.extend(std::mem::take(&mut method).headers());
                }
                Some(BlockWord::Opens(block)) => method.blocks.push((block, method.insertion)),
                Some(BlockWord::Closes(block)) => method.close(block),
                Some(BlockWord::Continues(_)) | None => {}
            },
        }
        pos += 1;
    }
    found
}
