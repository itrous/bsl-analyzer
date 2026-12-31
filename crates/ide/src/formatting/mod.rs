mod config;
mod engine;
mod ir;
mod on_type;
mod whitespace;

#[cfg(test)]
mod tests;

pub use config::FormattingConfig;
pub use engine::{format_file, format_range, FormattingResult, TextEdit};
pub use on_type::on_char_typed;

/// Parse and format a BSL source string, returning the formatting result along
/// with separate parse and format durations for CLI diagnostics.
pub fn format_text_timed(
    content: &str,
    config: &FormattingConfig,
) -> (FormattingResult, std::time::Duration, std::time::Duration) {
    let start = std::time::Instant::now();
    let parsed = parser::parse(content);
    let parse_time = start.elapsed();

    let root = parsed.syntax_node();
    let start = std::time::Instant::now();
    let result = format_file(&root, config);
    let format_time = start.elapsed();

    (result, parse_time, format_time)
}
