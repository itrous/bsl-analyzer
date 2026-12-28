//! How a document is posted.

use serde::{Deserialize, Serialize};

use crate::xml_parser::helpers::child_text;

/// Posting properties of a document. A property that the metadata does not state is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DocumentPosting {
    /// `Проведение`.
    pub allowed: Option<bool>,
    /// `ОперативноеПроведение`.
    pub real_time: Option<bool>,
}

impl DocumentPosting {
    pub(crate) fn from_designer(properties: roxmltree::Node<'_, '_>) -> Self {
        Self {
            allowed: allow_or_deny(child_text(properties, "Posting")),
            real_time: allow_or_deny(child_text(properties, "RealTimePosting")),
        }
    }

    pub(crate) fn from_edt(root: roxmltree::Node<'_, '_>) -> Self {
        Self {
            allowed: allow_or_deny(child_text(root, "posting")),
            real_time: allow_or_deny(child_text(root, "realTimePosting")),
        }
    }

    /// Take what the overlay states and keep the rest.
    pub(crate) fn apply_overlay(&mut self, overlay: Self) {
        self.allowed = overlay.allowed.or(self.allowed);
        self.real_time = overlay.real_time.or(self.real_time);
    }
}

fn allow_or_deny(text: Option<&str>) -> Option<bool> {
    match text?.trim() {
        "Allow" => Some(true),
        "Deny" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::DocumentPosting;

    #[test]
    fn both_layouts_state_the_same_and_an_omitted_property_stays_unknown() {
        let designer = |text: &str| {
            let xml = format!("<Properties>{text}</Properties>");
            DocumentPosting::from_designer(roxmltree::Document::parse(&xml).unwrap().root_element())
        };
        let edt = |text: &str| {
            let xml = format!("<Document>{text}</Document>");
            DocumentPosting::from_edt(roxmltree::Document::parse(&xml).unwrap().root_element())
        };
        let stated = DocumentPosting { allowed: Some(true), real_time: Some(false) };
        assert_eq!(
            designer("<Posting>Allow</Posting><RealTimePosting> Deny </RealTimePosting>"),
            stated
        );
        assert_eq!(edt("<posting>Allow</posting><realTimePosting>Deny</realTimePosting>"), stated);
        assert_eq!(edt(""), DocumentPosting::default());
        assert_eq!(
            designer("<RealTimePosting>Later</RealTimePosting>"),
            DocumentPosting::default()
        );
    }

    #[test]
    fn an_extension_changes_only_what_it_states() {
        let mut base = DocumentPosting { allowed: Some(true), real_time: Some(true) };
        base.apply_overlay(DocumentPosting { allowed: None, real_time: Some(false) });
        assert_eq!(base, DocumentPosting { allowed: Some(true), real_time: Some(false) });
    }
}
