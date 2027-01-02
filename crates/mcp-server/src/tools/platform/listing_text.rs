use std::fmt::Write;

use crate::tools::search::NO_HITS_TEXT;

/// The listed lines and, where the list is empty or cut, the line that says so: a client that
/// shows the text alone has no other sign that nothing matched or that there is more.
pub(super) fn listing_text(mut lines: String, shown: usize, total: usize) -> String {
    if total == 0 {
        return NO_HITS_TEXT.to_owned();
    }
    if shown < total {
        if !lines.is_empty() {
            lines.push('\n');
        }
        let _ = write!(
            lines,
            "-- showing {shown} of {total} entities (truncated to fit max_output_tokens; raise \
             the budget or narrow kind/name) --"
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    /// The text alone tells an empty list and a cut one from a complete one.
    #[test]
    fn the_listing_text_says_when_it_is_empty_or_cut() {
        let text = |lines: &str, shown, total| super::listing_text(lines.to_owned(), shown, total);
        assert_eq!(text("", 0, 0), "No results found.");
        assert_eq!(text("type: Массив [id]", 1, 1), "type: Массив [id]");
        assert_eq!(
            text("type: Массив [id]", 1, 20),
            "type: Массив [id]\n-- showing 1 of 20 entities (truncated to fit max_output_tokens; \
             raise the budget or narrow kind/name) --"
        );
        assert!(text("", 0, 20).starts_with("-- showing 0 of 20 entities"));
    }
}
