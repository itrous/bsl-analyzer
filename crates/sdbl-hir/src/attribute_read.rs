use bsl_metadata::MdoType;
use stdx::case::CaseExt;

/// A declared attribute a query reads. The section and the attribute are named as the
/// metadata declares them; the object, as the source that brought it in spells it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttributeRead {
    pub mdo_type: MdoType,
    pub object_name: String,
    /// The tabular section the attribute is a column of. `None` for an attribute of the
    /// object itself, which may bear the same name as a column of one of its sections.
    pub section_name: Option<String>,
    pub attr_name: String,
}

impl AttributeRead {
    /// This read with its names case-folded: the identity under which two spellings of one
    /// attribute are the same read.
    pub fn case_folded(&self) -> Self {
        Self {
            mdo_type: self.mdo_type,
            object_name: self.object_name.fold_lower(),
            section_name: self.section_name.as_ref().map(|section| section.fold_lower()),
            attr_name: self.attr_name.fold_lower(),
        }
    }

    /// The key that puts reads in an order independent of how they were collected.
    pub fn sort_key(&self) -> impl Ord + '_ {
        (self.mdo_type.english_name(), &self.object_name, &self.section_name, &self.attr_name)
    }

    /// `Тип.Объект.Реквизит`, or `Тип.Объект.Секция.Реквизит` for a column.
    pub fn label(&self) -> String {
        let object = format!("{}.{}", self.mdo_type.russian_name(), self.object_name);
        match &self.section_name {
            Some(section) => format!("{object}.{section}.{}", self.attr_name),
            None => format!("{object}.{}", self.attr_name),
        }
    }
}
