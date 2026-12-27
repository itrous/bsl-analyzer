//! Small lookahead and error-position helpers used by SDBL recovery.

use super::{Event, Parser};

/// Precomputed nearest `CASE` recovery targets starting at a token position.
#[derive(Clone, Copy)]
pub(crate) struct CaseScan {
    pub(crate) word_top: u32,
    pub(crate) word_in_group: u32,
    pub(crate) end_top: u32,
    pub(crate) end_in_group: u32,
    pub(crate) brace_close: u32,
}

impl CaseScan {
    pub(crate) const NONE: Self = Self {
        word_top: u32::MAX,
        word_in_group: u32::MAX,
        end_top: u32::MAX,
        end_in_group: u32::MAX,
        brace_close: u32::MAX,
    };
}

impl<'a> Parser<'a> {
    /// Whether an error was reported since `checkpoint` at the current position
    /// (with no significant token consumed after it).
    pub(crate) fn has_error_here_since(&self, checkpoint: usize) -> bool {
        self.events[checkpoint..]
            .iter()
            .rev()
            .find_map(|event| match event {
                Event::Token { .. } => Some(false),
                Event::Error(_) | Event::ErrorWithSpan { .. } => Some(true),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Reports a mandatory word missing here. What stands in its place may belong to no rule;
    /// a skip that starts here covers the same fault and adds no error of its own.
    pub(crate) fn error_missing_word(&mut self, msg: &'static str) {
        self.missing_word_pos = Some(self.pos);
        self.error_custom_no_bump(msg);
    }

    pub(crate) fn missing_word_reported_here(&self) -> bool {
        self.missing_word_pos == Some(self.pos)
    }

    /// Whatever is skipped from here on still belongs to the fault reported before it.
    pub(crate) fn missing_word_goes_on(&mut self) {
        self.missing_word_pos = Some(self.pos);
    }

    /// Reports a token that never closes and so takes the text to its end. The closers of what
    /// holds it went into the same token; their absence at the end is not reported again.
    pub(crate) fn error_open_to_the_end(&mut self, msg: &'static str) {
        self.error_custom_no_bump(msg);
        self.open_to_the_end = true;
    }

    pub(crate) fn end(&self) -> usize {
        self.end
    }

    /// Number of enclosing `CASE` expressions open in the same paren/brace group.
    pub(crate) fn outer_cases_in_group(&self) -> usize {
        let cur = self.open_group_count();
        self.open_cases.iter().rev().take_while(|&&group| group == cur).count()
    }

    pub(crate) fn outer_expects_then(&self) -> bool {
        self.case_outer_expects_then
    }

    pub(crate) fn in_case(&mut self, rule: impl FnOnce(&mut Self)) {
        let prev_expects_then = std::mem::replace(&mut self.case_outer_expects_then, false);
        self.open_cases.push(self.open_group_count());
        rule(self);
        self.open_cases.pop();
        self.case_outer_expects_then = prev_expects_then;
    }

    pub(crate) fn in_when_condition(&mut self, rule: impl FnOnce(&mut Self)) {
        let prev = std::mem::replace(&mut self.case_outer_expects_then, true);
        rule(self);
        self.case_outer_expects_then = prev;
    }

    /// Returns the precomputed `CASE` recovery entry at `abs_pos` in O(1), building the table
    /// once over the full input on first recovery.
    pub(crate) fn sdbl_case_scan(
        &mut self,
        abs_pos: usize,
        build: impl FnOnce(&mut Self) -> Vec<CaseScan>,
    ) -> CaseScan {
        if self.sdbl_case_scan.get().is_none() {
            let saved_pos = self.pos;
            let saved_end = self.end;
            self.pos = 0;
            self.end = self.input.len();
            let table = build(self);
            self.pos = saved_pos;
            self.end = saved_end;
            let _ = self.sdbl_case_scan.set(table);
        }
        self.sdbl_case_scan
            .get()
            .and_then(|table| table.get(abs_pos).copied())
            .unwrap_or(CaseScan::NONE)
    }
}
