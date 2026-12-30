use super::*;
use stdx::case::eq_ignore_case;

/// `Движения` / `RegisterRecords`, the document object's collection of record sets.
fn is_register_records_name(name: &str) -> bool {
    eq_ignore_case(name, "Движения") || eq_ignore_case(name, "RegisterRecords")
}

/// `БлокироватьДляИзменения` / `LockForUpdate` on an accumulation or accounting register record set.
fn is_lock_for_update_name(name: &str) -> bool {
    eq_ignore_case(name, "БлокироватьДляИзменения") || eq_ignore_case(name, "LockForUpdate")
}

impl<'db> InferenceContext<'db> {
    /// Whether `expr` calls a user method/function whose sequential return type is not
    /// path-proved (e.g. a branch with `ВызватьИсключение`/`Возврат` can taint `var_types`).
    pub(super) fn is_user_call_expr(&self, expr: ExprId) -> bool {
        match self.body.expr(expr) {
            Expr::Call { callee, .. } => {
                self.user_call_targets.contains_key(&ExprId::from_idx(*callee))
                    || self.user_call_targets.contains_key(&expr)
            }
            Expr::MethodCall { .. } => self.user_call_targets.contains_key(&expr),
            _ => false,
        }
    }

    /// The document whose `RegisterRecords` collection `collection` evaluates to, together with
    /// the configuration that owns the document receiver.
    ///
    /// Accepts `Объект.Движения`, `ЭтотОбъект.Движения`, and the bare `Движения` of a document's
    /// own object module when `Движения` resolves to [`BareNameOrigin::ObjectMember`].
    fn register_records_owner_document(
        &self,
        collection: ExprId,
        coll_ty: TypeId,
        require_root_config: bool,
    ) -> Option<(String, ConfigId)> {
        let TypeKind::PlatformObject(facet) = self.db.lookup_type(coll_ty) else {
            return None;
        };
        let collection_name = facet.name.fold_lower();
        if collection_name != "коллекциядвижений" && collection_name != "registerrecordscollection"
        {
            return None;
        }
        match self.body.expr(collection) {
            Expr::Field { base, field } if is_register_records_name(field.as_str()) => {
                let base_ty = self.expr_types.get(&ExprId::from_idx(*base)).copied()?;
                let base_ty = crate::this_object::coerce_to_metadata_ref_id(self.db, base_ty)
                    .unwrap_or(base_ty);
                match self.db.lookup_type(base_ty) {
                    TypeKind::MetadataRef(facet)
                        if facet.kind == hir_def::ty::MetadataKind::DocumentObject
                            && (!require_root_config || facet.config_id == ConfigId::Root) =>
                    {
                        Some((facet.name.as_str().to_string(), facet.config_id.clone()))
                    }
                    _ => None,
                }
            }
            Expr::Path(name) if is_register_records_name(name.as_str()) => {
                if !matches!(
                    self.bare_name_resolutions.get(&collection),
                    Some((BareNameOrigin::ObjectMember, _))
                ) {
                    return None;
                }
                let resolver = self.get_resolver();
                let (mdo_type, owner) =
                    crate::this_object::resolve_this_object_owner(self.db, &resolver)?;
                if mdo_type != bsl_metadata::MdoType::Document {
                    return None;
                }
                Some((owner.as_str().to_string(), ConfigId::Root))
            }
            _ => None,
        }
    }

    /// Element type of `Для Каждого … Из Движения`: the union of the record-set types for every
    /// register the document writes to, as its `RegisterRecords` lists them.
    ///
    /// The platform types the collection as `КоллекцияДвижений`, whose element its help
    /// names only generically, so the element is known once the document is: the
    /// collection read off a document object (`Объект.Движения`, `ЭтотОбъект.Движения`) or
    /// the bare `Движения` of the document's own object module. A document this file
    /// cannot see, one an extension adopts (the extension may add registers), one that
    /// writes to no register, or a listed register the configuration does not have leaves
    /// the element unknown.
    pub(super) fn register_records_element_ty(
        &self,
        collection: ExprId,
        coll_ty: TypeId,
    ) -> Option<TypeId> {
        let (document, _) = self.register_records_owner_document(collection, coll_ty, true)?;
        let object = self.db.resolve_metadata_object(
            self.context_file_id,
            bsl_metadata::MdoType::Document,
            &document,
        )?;
        if object.object_belonging() == bsl_metadata::ObjectBelonging::Adopted {
            return None;
        }
        let records = object.register_records();
        if records.is_empty() {
            return None;
        }
        let cfg = crate::this_object::FixedConfigCtx(ConfigId::Root);
        let mut sets = Vec::with_capacity(records.len());
        for (mdo_type, register) in records {
            let kind = hir_def::ty::MetadataKind::record_set_kind_for(*mdo_type)?;
            self.db.resolve_register(self.context_file_id, *mdo_type, register.as_str())?;
            sets.push(self.db.metadata_ref(kind, register.as_str().to_string(), &cfg));
        }
        Some(if sets.len() == 1 { sets[0] } else { self.db.union(sets) })
    }

    /// Type of a named member of a document's `Движения` (`Движения.<Регистр>`,
    /// `ЭтотОбъект.Движения.<Регистр>`, `Док.Движения.<Регистр>`).
    ///
    /// Resolves `field` against the document's merged `RegisterRecords` list (which already
    /// includes adopted extension overlays). Returns `None` if `field` is absent, matches
    /// registers of two different kinds, or refers to a register missing from the visible
    /// configuration.
    pub(super) fn register_records_member_ty(
        &self,
        collection: ExprId,
        coll_ty: TypeId,
        field: &Name,
    ) -> Option<TypeId> {
        let (document, config_id) =
            self.register_records_owner_document(collection, coll_ty, false)?;
        let object = self.db.resolve_metadata_object(
            self.context_file_id,
            bsl_metadata::MdoType::Document,
            &document,
        )?;
        let mut matches = object
            .register_records()
            .iter()
            .filter(|(_, register)| eq_ignore_case(register, field.as_str()));
        let (mdo_type, reg_name) = matches.next()?;
        // Registers of two kinds may share a name; the collection then does not say which is meant.
        if matches.next().is_some() {
            return None;
        }
        let kind = hir_def::ty::MetadataKind::record_set_kind_for(*mdo_type)?;
        let register =
            self.db.resolve_register(self.context_file_id, *mdo_type, reg_name.as_str())?;
        let cfg = crate::this_object::FixedConfigCtx(config_id);
        Some(self.db.metadata_ref(kind, register.name().to_string(), &cfg))
    }

    /// Reports `БлокироватьДляИзменения = Истина` (`LockForUpdate = True`) on a record set whose
    /// register is proved on every reaching path to have `EnableTotalsSplitting = false`.
    pub(super) fn check_lock_for_update_without_totals_splitting(&mut self) {
        if self.owner_is_dead {
            return;
        }
        let body = Arc::clone(&self.body);
        let flow_unreliable =
            hir_def::body::events::hir_suppressed(&body) || body.has_torn_conditionals();
        let mut skipped: Option<FxHashSet<StmtIdx>> = None;
        let mut walk_state: Option<Option<PathWalk>> = None;
        let mut emitted: Vec<(ExprId, Vec<(bsl_metadata::MdoType, Name)>)> = Vec::new();

        for (stmt_id, stmt) in body.stmts_iter() {
            let Stmt::Assign { target, value } = stmt else { continue };
            if !matches!(body.expr_idx(*value), Expr::Literal(Literal::Bool(true))) {
                continue;
            }
            let target_id = ExprId::from_idx(*target);
            let skipped = skipped.get_or_insert_with(|| {
                self.dead_stmts
                    .iter()
                    .chain(self.uncompiled_stmts.iter())
                    .map(|id| id.to_idx())
                    .collect()
            });
            if skipped.contains(&stmt_id.to_idx()) {
                continue;
            }

            match body.expr_idx(*target) {
                Expr::Field { base, field } if is_lock_for_update_name(field.as_str()) => {
                    let base_id = ExprId::from_idx(*base);
                    if flow_unreliable && self.read_through_local(base_id) {
                        continue;
                    }
                    let walk = walk_state.get_or_insert_with(|| {
                        self.global_export_map();
                        let own_defs = self.executable_reaching_defs()?;
                        let read_index = Arc::new(
                            dataflow::reaching_defs::StatementReadIndex::new(Arc::clone(&own_defs)),
                        );
                        Some(PathWalk {
                            inferred_leaves: true,
                            own_defs: Some(own_defs),
                            weigh_possible_writes: true,
                            require_known_on_every_path: true,
                            reject_shared_vars: true,
                            reject_by_ref_params: true,
                            reject_user_calls: true,
                            resolve_register_records_members: true,
                            stmt_reads: Some(read_index),
                            ..PathWalk::default()
                        })
                    });
                    let Some(walk) = walk.as_mut() else {
                        continue;
                    };
                    let Some(reaching_types) = self.types_on_every_path(base_id, walk) else {
                        continue;
                    };
                    let mut registers = Vec::new();
                    if self.collect_non_splitting_registers(&reaching_types, &mut registers)
                        && !registers.is_empty()
                    {
                        emitted.push((target_id, registers));
                    }
                }
                Expr::Path(name) if is_lock_for_update_name(name.as_str()) => {
                    if !matches!(
                        self.assignment_target_resolutions.get(&target_id),
                        Some(BareNameResolution::Resolved {
                            origin: BareNameOrigin::ObjectMember,
                            ..
                        })
                    ) {
                        continue;
                    }
                    let resolver = self.get_resolver();
                    let Some((mdo_type, reg_name)) =
                        crate::this_object::resolve_this_record_set_owner(self.db, &resolver)
                    else {
                        continue;
                    };
                    let Some(register) =
                        self.db.resolve_register(self.context_file_id, mdo_type, reg_name.as_str())
                    else {
                        continue;
                    };
                    if register.enable_totals_splitting() == Some(false) {
                        emitted.push((target_id, vec![(mdo_type, Name::new(register.name()))]));
                    }
                }
                _ => {}
            }
        }

        for (lhs, registers) in emitted {
            self.push_inference_diagnostic(
                InferenceDiagnostic::LockForUpdateWithoutTotalsSplitting { lhs, registers },
            );
        }
    }

    /// Verifies that every type in `types` (flattening unions) is a register record set whose
    /// resolved register explicitly disables totals splitting (`Some(false)`).
    fn collect_non_splitting_registers(
        &self,
        types: &[TypeId],
        out: &mut Vec<(bsl_metadata::MdoType, Name)>,
    ) -> bool {
        if types.is_empty() {
            return false;
        }
        for &ty in types {
            match self.db.lookup_type(ty) {
                TypeKind::Union(arms) => {
                    if !self.collect_non_splitting_registers(arms, out) {
                        return false;
                    }
                }
                TypeKind::MetadataRef(facet) => {
                    let Some(mdo_type) =
                        crate::method_resolution::record_set_kind_to_mdo(facet.kind)
                    else {
                        return false;
                    };
                    let Some(register) = self.db.resolve_register(
                        self.context_file_id,
                        mdo_type,
                        facet.name.as_str(),
                    ) else {
                        return false;
                    };
                    if register.enable_totals_splitting() != Some(false) {
                        return false;
                    }
                    let already = out.iter().any(|(k, n)| {
                        *k == mdo_type && eq_ignore_case(n.as_str(), register.name())
                    });
                    if !already {
                        out.push((mdo_type, Name::new(register.name())));
                    }
                }
                _ => return false,
            }
        }
        true
    }
}
