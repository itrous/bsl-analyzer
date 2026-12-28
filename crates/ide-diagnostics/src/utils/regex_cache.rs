//! Compiled patterns shared across bodies.
//!
//! A configurable check derives its pattern from the configuration, so the
//! set of distinct patterns in a run is tiny while the number of bodies is
//! not: compiling per body would spend more on regex construction than on
//! the check itself (measured at +27 % user CPU over a cold ERP run).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use once_cell::sync::Lazy;
use regex::Regex;

static CACHE: Lazy<Mutex<HashMap<String, Option<Arc<Regex>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

static FULL_MATCH_CI_CACHE: Lazy<Mutex<HashMap<String, Option<Arc<Regex>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// The compiled `pattern`, built once per process; `None` when it does not
/// compile — remembered too, so an invalid configured pattern is not
/// re-parsed for every body either.
pub fn cached_regex(pattern: &str) -> Option<Arc<Regex>> {
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hit) = cache.get(pattern) {
        return hit.clone();
    }
    let compiled = Regex::new(pattern).ok().map(Arc::new);
    cache.insert(pattern.to_owned(), compiled.clone());
    compiled
}

/// Compiles `pattern` to match a whole string case-insensitively.
///
/// Validates the raw `pattern` first so unbalanced delimiters (`a)b(c`) or a
/// trailing backslash cannot hide inside the outer group. If wrapping fails
/// because `(?x)` left a `#` comment open at EOF, retries with a newline inside
/// the group to close the comment.
pub fn compile_full_match_ci(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()?;
    Regex::new(&format!(r"(?i)\A(?:{pattern})\z"))
        .or_else(|_| Regex::new(&format!("(?i)\\A(?:{pattern}\n)\\z")))
        .ok()
}

/// Cached variant of [`compile_full_match_ci`], built once per process.
pub fn cached_full_match_ci(pattern: &str) -> Option<Arc<Regex>> {
    let mut cache = FULL_MATCH_CI_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hit) = cache.get(pattern) {
        return hit.clone();
    }
    let compiled = compile_full_match_ci(pattern).map(Arc::new);
    cache.insert(pattern.to_owned(), compiled.clone());
    compiled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_pattern_is_one_regex() {
        let a = cached_regex("(?i)^(abc)$").expect("valid");
        let b = cached_regex("(?i)^(abc)$").expect("valid");
        assert!(Arc::ptr_eq(&a, &b));
        assert!(cached_regex("(unclosed").is_none());
    }

    #[test]
    fn full_match_ci_handles_verbose_comments_and_rejects_broken_patterns() {
        let verbose = cached_full_match_ci("(?x)tmp # temporary").expect("verbose comment");
        assert!(verbose.is_match("Tmp"));
        assert!(!verbose.is_match("TmpValue"));

        let trailing_bs_in_comment =
            cached_full_match_ci(r"(?x)tmp # \").expect("backslash inside comment");
        assert!(trailing_bs_in_comment.is_match("TMP"));

        let same = cached_full_match_ci("(?x)tmp # temporary").expect("cached");
        assert!(Arc::ptr_eq(&verbose, &same));

        assert!(compile_full_match_ci("a)b(c").is_none());
        assert!(compile_full_match_ci(r"foo\").is_none());
        assert!(compile_full_match_ci("Шаблон_(").is_none());
    }
}
