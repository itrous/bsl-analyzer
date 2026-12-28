use bsl_types::builders::Builders;
use bsl_types::kind::TypeId;
use bsl_types::testing::InMemoryDb;
use hir_def::execution_env::EnvFlags;
use hir_def::{DefWithBodyId, ExprId};

use super::diagnostic_for_binding;
use crate::call_resolution::{
    resolve_candidates, BuiltinCallableId, CallCandidateSet, CallParam, CallParamMode,
    CallSignature, CandidateId, CandidateOrigin, CandidateProvenance,
};
use crate::infer::{CallArgBinding, CandidateCallBinding, InferenceDiagnostic};

fn expr(raw: u32) -> ExprId {
    ExprId::from_raw(la_arena::RawIdx::from_u32(raw))
}

fn candidates(db: &InMemoryDb, parameter_sets: &[&[TypeId]]) -> CallCandidateSet {
    CallCandidateSet::try_from(
        parameter_sets
            .iter()
            .enumerate()
            .map(|(signature_ordinal, parameter_types)| {
                let callable = BuiltinCallableId::Intrinsic(100);
                CallSignature {
                    id: CandidateId::Builtin { callable, signature_ordinal },
                    params: parameter_types
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(index, ty)| CallParam {
                            name: format!("p{index}").into(),
                            ty,
                            has_default: false,
                            mode: CallParamMode::Positional,
                            passing: None,
                            result_follows_argument_text: false,
                            min_version: None,
                        })
                        .collect(),
                    required_args: parameter_types.len(),
                    max_args: Some(parameter_types.len()),
                    return_ty: db.unknown(),
                    origin: CandidateOrigin::Builtin,
                    environment: EnvFlags::EMPTY,
                    provenance: CandidateProvenance::Builtin(callable),
                    from_doc_comment: false,
                }
            })
            .collect::<Vec<_>>(),
    )
    .expect("test candidates must have unique identities")
}

fn binding(db: &InMemoryDb, parameter_sets: &[&[TypeId]], pre_types: &[TypeId]) -> CallArgBinding {
    let candidates = candidates(db, parameter_sets);
    let resolution = resolve_candidates(db, &candidates, pre_types);
    CallArgBinding {
        owner: DefWithBodyId::ModuleCode,
        call_expr: expr(0),
        args: (0..pre_types.len()).map(|index| expr(index as u32 + 1)).collect(),
        candidate: CandidateCallBinding { candidates, resolution },
        in_dead_branch: false,
        min_platform: None,
    }
}

#[test]
fn t12_post_narrowing_applicable_survivor_suppresses_mismatch() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let string = db.string(None, false);
    let binding = binding(&db, &[&[number]], &[string]);

    assert_eq!(diagnostic_for_binding(&db, &binding, &[number], &mut |_| false), None);
}

#[test]
fn t12_post_narrowing_indeterminate_survivor_suppresses_mismatch() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let string = db.string(None, false);
    let binding = binding(&db, &[&[number]], &[string]);

    assert_eq!(diagnostic_for_binding(&db, &binding, &[db.unknown()], &mut |_| false), None);
}

#[test]
fn t12_type_rejection_uses_best_candidate_and_first_incompatible_argument() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let string = db.string(None, false);
    let structure = db.structure(None);
    let date = db.date(bsl_types::facet::DateComponent::DateTime);
    let binding = binding(
        &db,
        &[&[structure, structure], &[number, date], &[number, structure]],
        &[number, string],
    );

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[number, string], &mut |_| false),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(2),
            expected: date,
            actual: string,
            from_doc_comment: false,
        })
    );
}

#[test]
fn t12_arity_rejection_uses_resolver_fallback_once() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let binding = binding(&db, &[&[number, number], &[number, number, number]], &[number]);

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[number], &mut |_| false),
        Some(InferenceDiagnostic::MismatchedArgCount {
            call_expr: expr(0),
            required_count: 2,
            total_count: 2,
            found: 1,
            version_limit: None,
        })
    );
}

#[test]
fn documented_union_with_a_fitting_member_is_relieved() {
    let db = InMemoryDb::new();
    let structure = db.structure(None);
    let maybe_structure = db.union(vec![structure, db.undefined()]);
    let binding = binding(&db, &[&[structure]], &[maybe_structure]);

    assert_eq!(diagnostic_for_binding(&db, &binding, &[maybe_structure], &mut |_| true), None);
}

#[test]
fn computed_union_with_a_fitting_member_is_still_rejected() {
    let db = InMemoryDb::new();
    let structure = db.structure(None);
    let maybe_structure = db.union(vec![structure, db.undefined()]);
    let binding = binding(&db, &[&[structure]], &[maybe_structure]);

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[maybe_structure], &mut |_| false),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(1),
            expected: structure,
            actual: maybe_structure,
            from_doc_comment: false,
        })
    );
}

#[test]
fn documented_union_without_a_fitting_member_is_still_rejected() {
    let db = InMemoryDb::new();
    let structure = db.structure(None);
    let maybe_number = db.union(vec![db.number(None, None), db.undefined()]);
    let binding = binding(&db, &[&[structure]], &[maybe_number]);

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[maybe_number], &mut |_| true),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(1),
            expected: structure,
            actual: maybe_number,
            from_doc_comment: false,
        })
    );
}

#[test]
fn documented_value_of_a_foreign_type_is_still_rejected() {
    let db = InMemoryDb::new();
    let structure = db.structure(None);
    let number = db.number(None, None);
    let binding = binding(&db, &[&[structure]], &[number]);

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[number], &mut |_| true),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(1),
            expected: structure,
            actual: number,
            from_doc_comment: false,
        })
    );
}

#[test]
fn every_incompatible_argument_must_be_relieved() {
    let db = InMemoryDb::new();
    let structure = db.structure(None);
    let number = db.number(None, None);
    let maybe_structure = db.union(vec![structure, db.undefined()]);
    let string = db.string(None, false);
    let binding = binding(&db, &[&[structure, number]], &[maybe_structure, string]);

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[maybe_structure, string], &mut |_| true),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(2),
            expected: number,
            actual: string,
            from_doc_comment: false,
        })
    );
}

#[test]
fn overlapping_overload_wins_over_earlier_disjoint_overload() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let date = db.date(bsl_types::facet::DateComponent::DateTime);
    let string = db.string(None, false);
    let date_or_string = db.union(vec![date, string]);
    let binding = binding(&db, &[&[string, number], &[string, date]], &[string, date_or_string]);

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[string, date_or_string], &mut |_| false),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(2),
            expected: date,
            actual: date_or_string,
            from_doc_comment: false,
        })
    );
}

#[test]
fn shortfall_reports_version_capped_total_without_version_clause() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let param = |name: &str, has_default: bool, min_version: Option<&str>| CallParam {
        name: name.into(),
        ty: number,
        has_default,
        mode: CallParamMode::Positional,
        passing: None,
        result_follows_argument_text: false,
        min_version: min_version.map(Into::into),
    };
    let mut candidates = CallCandidateSet::try_from(vec![CallSignature {
        id: CandidateId::Builtin {
            callable: BuiltinCallableId::PlatformGlobal(1),
            signature_ordinal: 0,
        },
        params: vec![
            param("A", false, None),
            param("B", false, None),
            param("C", true, Some("8.3.21")),
        ]
        .into_boxed_slice(),
        required_args: 2,
        max_args: Some(3),
        return_ty: db.undefined(),
        origin: CandidateOrigin::Builtin,
        environment: EnvFlags::ALL,
        provenance: CandidateProvenance::Builtin(BuiltinCallableId::PlatformGlobal(1)),
        from_doc_comment: false,
    }])
    .unwrap();
    let minimum = bsl_platform::PlatformVersion::parse_release("8.3.17").unwrap();
    candidates.lower_to_platform(minimum);
    let resolution = resolve_candidates(&db, &candidates, &[number]);
    let binding = CallArgBinding {
        owner: DefWithBodyId::ModuleCode,
        call_expr: expr(0),
        args: vec![expr(1)],
        candidate: CandidateCallBinding { candidates, resolution },
        in_dead_branch: false,
        min_platform: Some(minimum),
    };

    assert_eq!(
        diagnostic_for_binding(&db, &binding, &[number], &mut |_| false),
        Some(InferenceDiagnostic::MismatchedArgCount {
            call_expr: expr(0),
            required_count: 2,
            total_count: 2,
            found: 1,
            version_limit: None,
        })
    );
}

#[test]
fn overload_candidate_order_does_not_change_nullable_diagnostic_verdict() {
    let db = InMemoryDb::new();
    let number = db.number(None, None);
    let row = db.platform_object("СтрокаТаблицыЗначений".to_string());
    let maybe_row = db.union(vec![row, db.undefined()]);
    let maybe_row_swapped = db.union(vec![db.undefined(), row]);

    let verdict = |order: &[&[TypeId]], arg: TypeId| {
        let binding = binding(&db, order, &[arg]);
        diagnostic_for_binding(&db, &binding, &[arg], &mut |_| false)
    };

    let expected = Some(InferenceDiagnostic::TypeMismatch {
        expr: expr(1),
        expected: row,
        actual: maybe_row,
        from_doc_comment: false,
    });
    assert_eq!(
        verdict(&[&[row], &[number]], maybe_row),
        expected,
        "overlapping overload must be selected for nullable argument"
    );
    assert_eq!(
        verdict(&[&[number], &[row]], maybe_row),
        expected,
        "reversing overload variants must select the same overlapping expected type"
    );
    assert_eq!(
        verdict(&[&[number], &[row]], maybe_row_swapped),
        Some(InferenceDiagnostic::TypeMismatch {
            expr: expr(1),
            expected: row,
            actual: maybe_row_swapped,
            from_doc_comment: false,
        }),
        "swapping Union arm order must select the same overlapping expected type"
    );
}
