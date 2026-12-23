use crate::metadata_object::AttributeType;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinedType {
    uuid: Uuid,
    name: String,
    underlying_type: AttributeType,
    /// `false` only for an Adopted extension overlay that omitted `<type>` (and had no
    /// active `<typeExtension>`), so overlaying it preserves the base type while an
    /// explicit empty `<Type/>` / `<type/>` (`has_explicit_type: true`, `Unknown`) wins.
    #[serde(default = "default_true")]
    has_explicit_type: bool,
}

impl DefinedType {
    pub fn builder() -> DefinedTypeBuilder {
        DefinedTypeBuilder::default()
    }

    pub fn uuid(&self) -> Uuid {
        self.uuid
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn underlying_type(&self) -> &AttributeType {
        &self.underlying_type
    }

    pub fn has_explicit_type(&self) -> bool {
        self.has_explicit_type
    }

    /// Overlay an extension's refinement of this defined type onto the base. An explicit
    /// type (including an explicit empty `<Type/>`) replaces the base wholesale; an
    /// adopted overlay with no declared type preserves the inherited base type.
    pub fn apply_extension_overlay(&mut self, overlay: &DefinedType) {
        if overlay.has_explicit_type {
            self.underlying_type = overlay.underlying_type.clone();
            self.has_explicit_type = true;
        }
    }

    /// Heap bytes owned by this defined type, memoised by `ide-db`'s
    /// `parse_defined_type_query` for Salsa's `heap_size` hook: its name plus its
    /// underlying type's own owned payload. New heap-owning fields must be added
    /// here too.
    pub fn estimated_heap_size(&self) -> usize {
        self.name.capacity() + self.underlying_type.estimated_heap_size()
    }
}

#[derive(Default)]
pub struct DefinedTypeBuilder {
    uuid: Option<Uuid>,
    name: Option<String>,
    underlying_type: Option<AttributeType>,
    has_explicit_type: Option<bool>,
}

impl DefinedTypeBuilder {
    pub fn uuid(mut self, uuid: Uuid) -> Self {
        self.uuid = Some(uuid);
        self
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn underlying_type(mut self, underlying_type: AttributeType) -> Self {
        self.underlying_type = Some(underlying_type);
        self
    }

    pub fn has_explicit_type(mut self, has_explicit_type: bool) -> Self {
        self.has_explicit_type = Some(has_explicit_type);
        self
    }

    pub fn build(self) -> DefinedType {
        DefinedType {
            uuid: self.uuid.expect("uuid is required"),
            name: self.name.expect("name is required"),
            underlying_type: self.underlying_type.expect("underlying_type is required"),
            has_explicit_type: self.has_explicit_type.unwrap_or(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata_object::AttributeType;

    #[test]
    fn test_defined_type_creation() {
        let uuid = Uuid::new_v4();
        let defined_type = DefinedType::builder()
            .uuid(uuid)
            .name("ОтметкаВремени")
            .underlying_type(AttributeType::String { length: Some(17) })
            .build();

        assert_eq!(defined_type.uuid(), uuid);
        assert_eq!(defined_type.name(), "ОтметкаВремени");
        assert_eq!(defined_type.underlying_type(), &AttributeType::String { length: Some(17) });
    }
}
