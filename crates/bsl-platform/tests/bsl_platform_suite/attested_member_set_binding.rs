//! A member-surface attestation binds the names of the pinned corpus it was
//! verified against: a corpus of the attested release that dropped or replaced a
//! member must not turn a miss into a proven absence.

use bsl_platform::{
    MemberSurface, PlatformData, PlatformHelp, PlatformHelpOrigin, PlatformHelpRequest,
    PlatformHelpSourceKind, PlatformSnapshot,
};
use serde_json::Value;

const FACTS: &str = include_str!("../../data/platform_facts.json");
const OVERLAYS: &str = include_str!("../../data/platform_overlays.json");

fn served(version: Option<&str>, edit: impl FnOnce(&mut Value)) -> PlatformData {
    let mut corpus: Value = serde_json::from_str(FACTS).unwrap();
    edit(&mut corpus);
    let snapshot = PlatformSnapshot::from_corpus_json_with_overlays(
        &serde_json::to_vec(&corpus).unwrap(),
        OVERLAYS,
    )
    .unwrap();
    PlatformData::from_help(PlatformHelp::loaded(
        PlatformHelpRequest::ExternalPath("attested-members.json".into()),
        snapshot,
        PlatformHelpOrigin {
            source: PlatformHelpSourceKind::External,
            location: Some("attested-members.json".to_owned()),
            platform_version: version.map(str::to_owned),
            digest: None,
        },
    ))
}

#[test]
fn a_truncated_attested_surface_drops_its_attestation() {
    let intact = served(Some("8.3.27"), |_| {});
    assert!(intact.platform_type_member_surface_verified("HTTPRequest", MemberSurface::Fields));

    let truncated = served(Some("8.3.27"), |corpus| {
        corpus["properties"].as_array_mut().unwrap().retain(|property| {
            !(property["type_name"] == "HTTPRequest" && property["english_name"] == "Headers")
        });
    });
    assert!(truncated.get_property("HTTPRequest", "Headers").is_none());
    assert!(!truncated.platform_type_member_surface_verified("HTTPRequest", MemberSurface::Fields));
    assert!(!truncated.platform_type_member_surface_verified("HTTPЗапрос", MemberSurface::Fields));
}

#[test]
fn a_replaced_attested_member_drops_the_attestation() {
    let replaced = served(Some("8.3.27"), |corpus| {
        let property = corpus["properties"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|property| {
                property["type_name"] == "HTTPRequest" && property["english_name"] == "Headers"
            })
            .unwrap();
        property["name"] = Value::String("ДругиеЗаголовки".to_owned());
        property["english_name"] = Value::String("OtherHeaders".to_owned());
    });
    assert!(replaced.get_property("HTTPRequest", "Headers").is_none());
    assert!(!replaced.platform_type_member_surface_verified("HTTPRequest", MemberSurface::Fields));
}

#[test]
fn truncated_managed_form_or_value_manager_drops_attestation() {
    let truncated_form = served(Some("8.3.27"), |corpus| {
        corpus["methods"].as_array_mut().unwrap().retain(|method| {
            !(method["type_name"] == "ClientApplicationForm" && method["english_name"] == "Close")
        });
    });
    assert!(truncated_form.get_method("ClientApplicationForm", "Закрыть").is_none());
    assert!(
        !truncated_form
            .platform_type_member_surface_verified("ClientApplicationForm", MemberSurface::Methods),
        "a corpus that lost ClientApplicationForm.Close must drop its method-surface attestation"
    );

    let truncated_vm = served(Some("8.3.27"), |corpus| {
        corpus["properties"].as_array_mut().unwrap().retain(|property| {
            !(property["type_name"]
                .as_str()
                .is_some_and(|t| t.starts_with("ConstantValueManager."))
                && property["name"] == "Значение")
        });
    });
    assert!(
        !truncated_vm
            .platform_type_member_surface_verified("ConstantValueManager", MemberSurface::Fields),
        "a corpus that lost ConstantValueManager.Значение must drop its field-surface attestation"
    );
}
