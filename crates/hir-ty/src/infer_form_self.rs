use super::{is_self_name, BareNameOrigin, InferenceContext};
use crate::field_enum::FieldInfo;
use bsl_types::kind::TypeId;
use hir_def::hir::Expr;
use hir_def::resolver::Resolver;
use hir_def::{ExprId, Name};
use stdx::case::CaseExt;

impl InferenceContext<'_> {
    /// The receiver is the form module's own self reference, written literally.
    ///
    /// The test is on the spelling, not on the inferred type: a parameter or
    /// variable that merely holds a `ФормаКлиентскогоПриложения` came from
    /// somewhere else, and resolving it against THIS module's methods would
    /// invent members it does not have.
    pub(super) fn form_self_receiver_name(&mut self, base_id: ExprId) -> Option<Name> {
        if self.in_dead_branch {
            return None;
        }
        let Expr::Path(name) = self.body.expr(base_id) else { return None };
        let name = name.clone();
        if !is_self_name(&name.as_str().fold_lower()) {
            return None;
        }
        let resolver = self.get_resolver();
        let body_binding_shadows = self.body_binding_applies_at(&name, base_id);
        let body_assignment_shadows =
            !body_binding_shadows && self.body_local_assignment_applies_at(&name, base_id);
        if self.self_name_is_shadowed(
            &name,
            &resolver,
            body_binding_shadows || body_assignment_shadows,
        ) {
            return None;
        }
        let metadata = self.db.module_metadata(resolver.module_id()?);
        (metadata.module_type == bsl_metadata::ModuleType::FormModule && metadata.form.is_some())
            .then_some(name)
    }

    /// A field only the module's own form gives a meaning to: an item of `Элементы`, or a
    /// property the main attribute's extension adds to `ЭтотОбъект`.
    pub(super) fn form_member_field(
        &mut self,
        base: ExprId,
        base_ty: TypeId,
        field: &Name,
    ) -> Option<FieldInfo> {
        let resolver = self.get_resolver();
        if let Some(item) =
            crate::form_items::lookup_form_item_field(self.db, &resolver, base_ty, field)
        {
            return Some(item);
        }
        self.form_self_receiver_name(base)?;
        crate::form_self::form_extension_property(self.db, &resolver, field)
    }

    /// The owner of a name the body writes. A write to an attribute of the form gives the
    /// attribute a value: it does not make the name a local of the body, so the later reads keep
    /// the owner while their type still follows the written value.
    pub(super) fn written_name_origin(
        &self,
        resolver: &Resolver,
        name: &Name,
        shadowed: bool,
    ) -> BareNameOrigin {
        if !shadowed
            && !self.in_method_without_form_context()
            && crate::form_attr::is_form_attribute(self.db, resolver, name)
        {
            BareNameOrigin::FormMember
        } else {
            BareNameOrigin::FlowLocal
        }
    }
}
