//! Unicode normalization helpers for comparing filesystem paths with NFC metadata names.
//!
//! macOS APFS/HFS+ preserves whatever normalization form a tool wrote to disk (often NFD,
//! where `й` is `и` U+0438 + U+0306), while 1C metadata XML and BSL source store names in
//! NFC (`й` = U+0439). Names are compared in NFC while the original on-disk spelling is kept
//! intact for opening files on case- and normalization-sensitive filesystems.

use std::borrow::Cow;
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

/// Whether `s` is already in Unicode NFC. ASCII strings return `true` without scanning tables.
#[inline]
pub fn is_nfc(s: &str) -> bool {
    s.is_ascii() || unicode_normalization::is_nfc(s)
}

/// Normalize `s` to Unicode NFC, borrowing without allocation when already normalized.
#[inline]
pub fn normalize_nfc(s: &str) -> Cow<'_, str> {
    if is_nfc(s) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.nfc().collect())
    }
}

/// Compare two strings under Unicode NFC equivalence without allocating on the common path.
#[inline]
pub fn eq_nfc(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    normalize_nfc(a) == normalize_nfc(b)
}

/// Case-insensitive comparison under Unicode NFC equivalence.
#[inline]
pub fn eq_ignore_case_nfc(a: &str, b: &str) -> bool {
    if crate::case::eq_ignore_case(a, b) {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    crate::case::eq_ignore_case(&normalize_nfc(a), &normalize_nfc(b))
}

/// Compare two paths under Unicode NFC equivalence (non-UTF-8 paths fall back to byte equality).
#[inline]
pub fn path_eq_nfc(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.to_str(), b.to_str()) {
        (Some(sa), Some(sb)) => eq_nfc(sa, sb),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfc_helpers_handle_cyrillic_and_ascii() {
        let nfc = "КассовыйОрдер";
        let nfd = "Кассовыи\u{0306}Ордер";
        assert!(is_nfc("Catalogs"));
        assert!(is_nfc(nfc));
        assert!(!is_nfc(nfd));
        assert!(matches!(normalize_nfc(nfc), Cow::Borrowed(_)));
        assert_eq!(normalize_nfc(nfd).as_ref(), nfc);
        assert!(eq_nfc(nfc, nfd));
        assert!(!eq_nfc("КассовыйОрдер", "кассовыи\u{0306}ордер"));

        // `ё`, `Й`, and Ukrainian `ї`
        assert!(eq_nfc("Отчёты", "Отче\u{0308}ты"));
        assert!(eq_nfc("Йошкар", "И\u{0306}ошкар"));
        assert!(eq_nfc("Київ", "Киі\u{0308}в"));
    }

    #[test]
    fn path_helpers_compare_nfd() {
        let nfc = Path::new("/cf/Documents/КассовыйОрдер/Ext/ObjectModule.bsl");
        let nfd = Path::new("/cf/Documents/Кассовыи\u{0306}Ордер/Ext/ObjectModule.bsl");
        assert!(path_eq_nfc(nfc, nfd));
    }
}
