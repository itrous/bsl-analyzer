use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::metadata_object::MdoType;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Role {
    #[serde(rename = "uuid")]
    pub(crate) uuid: Uuid,

    #[serde(rename = "name")]
    pub(crate) name: String,

    #[serde(rename = "data", default)]
    pub(crate) data: RoleData,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RoleData {
    #[serde(rename = "setForNewObjects", default)]
    set_for_new_objects: Option<bool>,

    #[serde(rename = "setForAttributesByDefault", default)]
    set_for_attributes_by_default: Option<bool>,

    #[serde(rename = "independentRightsOfChildObjects", default)]
    independent_rights_of_child_objects: Option<bool>,

    /// Metadata objects the role grants rights on, parsed from `Rights.xml`. Lets the call
    /// graph carry role → object reference edges for impact analysis ("which roles grant
    /// rights on this object"). Excludes the `Configuration.*` session/admin pseudo-object,
    /// which is not a real metadata object.
    #[serde(rename = "objects", default)]
    objects: Vec<RoleObjectRef>,
}

/// One metadata object referenced by a role's rights, plus the RLS restriction condition
/// texts attached to that object's rights (if any). The condition text is row-level-security
/// query text that may name further objects; it is resolved lazily by the graph build, not
/// here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleObjectRef {
    pub mdo_type: MdoType,
    pub name: String,
    /// RLS `restrictionByCondition` condition texts on this object's rights.
    #[serde(default)]
    pub restrictions: Vec<String>,
}

impl RoleObjectRef {
    /// Heap bytes owned by this reference: its name plus the restriction-text vec.
    pub fn estimated_heap_size(&self) -> usize {
        self.name.capacity()
            + stdx::heap::vec_bytes::<String>(self.restrictions.len())
            + self.restrictions.iter().map(String::capacity).sum::<usize>()
    }
}

impl Role {
    pub fn new(name: impl Into<String>) -> Self {
        Self { uuid: Uuid::new_v4(), name: name.into(), data: RoleData::default() }
    }

    pub(crate) fn with_data(uuid: Uuid, name: String, data: RoleData) -> Self {
        Self { uuid, name, data }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn uuid(&self) -> &Uuid {
        &self.uuid
    }

    pub fn data(&self) -> &RoleData {
        &self.data
    }

    /// Metadata objects this role grants rights on (excludes the `Configuration.*` pseudo-object).
    pub fn objects(&self) -> &[RoleObjectRef] {
        &self.data.objects
    }

    /// Heap bytes owned by this role, memoised by `ide-db`'s `parse_role_query`
    /// for Salsa's `heap_size` hook: its name plus its data's own owned payload.
    /// New heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        self.name.capacity() + self.data.estimated_heap_size()
    }
}

impl RoleData {
    pub(crate) fn from_known(
        set_for_new_objects: Option<bool>,
        set_for_attributes_by_default: Option<bool>,
        independent_rights_of_child_objects: Option<bool>,
    ) -> Self {
        Self {
            set_for_new_objects,
            set_for_attributes_by_default,
            independent_rights_of_child_objects,
            objects: Vec::new(),
        }
    }

    pub fn set_for_new_objects(&self) -> bool {
        self.set_for_new_objects.unwrap_or(false)
    }

    pub fn set_for_attributes_by_default(&self) -> bool {
        self.set_for_attributes_by_default.unwrap_or(false)
    }

    pub fn independent_rights_of_child_objects(&self) -> bool {
        self.independent_rights_of_child_objects.unwrap_or(false)
    }

    /// `None` when `Rights.xml` was absent, unreadable, or carried an invalid value.
    pub fn set_for_new_objects_known(&self) -> Option<bool> {
        self.set_for_new_objects
    }

    /// `None` when `Rights.xml` was absent, unreadable, or carried an invalid value.
    pub fn set_for_attributes_by_default_known(&self) -> Option<bool> {
        self.set_for_attributes_by_default
    }

    /// `None` when `Rights.xml` was absent, unreadable, or carried an invalid value.
    pub fn independent_rights_of_child_objects_known(&self) -> Option<bool> {
        self.independent_rights_of_child_objects
    }

    pub fn objects(&self) -> &[RoleObjectRef] {
        &self.objects
    }

    pub fn with_objects(mut self, objects: Vec<RoleObjectRef>) -> Self {
        self.objects = objects;
        self
    }

    /// Heap bytes owned by this data: the object-reference vec and each
    /// reference's own owned payload (the three bool flags cost nothing).
    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::vec_bytes::<RoleObjectRef>(self.objects.len())
            + self.objects.iter().map(RoleObjectRef::estimated_heap_size).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_role_accessors() {
        let role = Role::new("ПолныеПрава");
        assert_eq!(role.name(), "ПолныеПрава");
        assert!(!role.data().set_for_new_objects());
    }

    #[test]
    fn test_role_with_data() {
        let data = RoleData::from_known(Some(true), Some(true), Some(false));
        let role = Role::with_data(Uuid::new_v4(), "TestRole".to_string(), data);

        assert_eq!(role.name(), "TestRole");
        assert!(role.data().set_for_new_objects());
        assert!(role.data().set_for_attributes_by_default());
        assert!(!role.data().independent_rights_of_child_objects());
    }

    #[test]
    fn test_role_data_default() {
        let data = RoleData::default();
        assert!(!data.set_for_new_objects());
        assert!(!data.set_for_attributes_by_default());
        assert!(!data.independent_rights_of_child_objects());
    }
}
