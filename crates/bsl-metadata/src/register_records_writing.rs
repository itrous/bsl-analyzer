//! How posting writes the register records of a document.

use serde::{Deserialize, Serialize};

/// `ЗаписьДвиженийПриПроведении` of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisterRecordsWriting {
    /// `ЗаписыватьМодифицированные`: the platform writes every changed record set itself.
    Modified,
    /// `ЗаписыватьВыбранные`: only the sets whose `Записывать` is set.
    Selected,
}

impl RegisterRecordsWriting {
    /// The property from the values that the Designer and EDT write for `Проведение` and for the
    /// property itself. A document that denies posting writes no records, so it has none.
    pub(crate) fn of_document(posting: Option<&str>, writing: Option<&str>) -> Option<Self> {
        if posting.is_some_and(|text| text.trim() == "Deny") {
            return None;
        }
        match writing?.trim() {
            "WriteModified" => Some(Self::Modified),
            "WriteSelected" => Some(Self::Selected),
            _ => None,
        }
    }
}
