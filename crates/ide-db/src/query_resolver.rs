//! Metadata resolution for a query that belongs to no file.
//!
//! SDBL lowering asks for metadata through [`QueryMetadataResolver`], and every existing
//! implementation is anchored to a `FileId` — which root a query may see follows from which
//! file it sits in. A query handed to a tool as bare text has no such anchor, so it gets the
//! configurator's view instead: the base configuration plus every extension. External
//! objects stay outside it — SDBL names no external data processor or report, and the
//! roots a tool reports as consulted are exactly these.

use std::sync::Arc;

use bsl_metadata::{
    AttributeType, MdoType, MetadataObject, MetadataResolver, QueryMetadataResolver, Register,
};

use crate::RootDatabaseImpl;

/// The whole-configuration view of metadata, for a consumer with no file to anchor
/// visibility to.
///
/// Deliberately wider than any single file's view: an object defined only in an extension is
/// found. That matches the MCP `metadata object` tool, which answers the same
/// "what does this configuration contain" question.
pub struct AcrossRootsQueryResolver<'a> {
    db: &'a RootDatabaseImpl,
}

impl std::fmt::Debug for AcrossRootsQueryResolver<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcrossRootsQueryResolver").finish_non_exhaustive()
    }
}

impl<'a> AcrossRootsQueryResolver<'a> {
    pub fn new(db: &'a RootDatabaseImpl) -> Self {
        Self { db }
    }
}

impl MetadataResolver for AcrossRootsQueryResolver<'_> {
    fn resolve_defined_type(&self, name: &str) -> Option<AttributeType> {
        self.db.resolve_defined_type_across_designer_roots(name)
    }
}

impl QueryMetadataResolver for AcrossRootsQueryResolver<'_> {
    fn resolve_metadata_object(
        &self,
        mdo_type: MdoType,
        name: &str,
    ) -> Option<Arc<MetadataObject>> {
        self.db.resolve_metadata_object_across_designer_roots(mdo_type, name)
    }

    fn resolve_register(&self, mdo_type: MdoType, name: &str) -> Option<Arc<Register>> {
        self.db.resolve_register_across_designer_roots(mdo_type, name)
    }

    fn document_journal_exists(&self, name: &str) -> Option<bool> {
        self.db.document_journal_exists_across_designer_roots(name)
    }

    fn compatibility_mode(&self) -> Option<String> {
        self.db.compatibility_mode().map(|mode| mode.to_string())
    }

    fn data_lock_control_mode(&self) -> Option<bsl_metadata::DataLockControlMode> {
        self.db.data_lock_control_mode_across_designer_roots()
    }
}

impl RootDatabaseImpl {
    /// [`Self::document_journal_exists_for_file`] over the designer's view alone, for a query
    /// that belongs to no file. A root without a complete listing leaves the answer unknown
    /// unless another root already holds the journal.
    pub fn document_journal_exists_across_designer_roots(&self, name: &str) -> Option<bool> {
        let roots = self.designer_config_roots();
        if roots.is_empty() {
            return None;
        }
        let mut incomplete = false;
        for root in roots {
            let Some(listing) = self.metadata_listing(&root) else {
                incomplete = true;
                continue;
            };
            match crate::metadata::listing_document_journal_exists(self, listing, name) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => incomplete = true,
            }
        }
        (!incomplete).then_some(false)
    }
}
