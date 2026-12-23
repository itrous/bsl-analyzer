use crate::error::{MetadataError, Result};
use crate::scheduled_job::ScheduledJob;

use super::helpers::{
    child_bool, child_text, find_child, find_mdo_element, is_edt_mdclass_root,
    parse_edt_extension_ownership, parse_uuid, parse_xml,
};

pub fn parse_scheduled_job_xml(xml: &str) -> Result<ScheduledJob> {
    let _span = tracing::debug_span!("parse_scheduled_job_xml").entered();

    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        let uuid = parse_uuid(root.attribute("uuid").unwrap_or(""), "scheduled job")?;
        let (belonging, _) = parse_edt_extension_ownership(root);
        let is_own = belonging == crate::enums::ObjectBelonging::Own;
        let enabled = match find_child(root, "use") {
            Some(node) => match node.text().map(str::trim) {
                Some("true" | "1") => Some(true),
                Some("false" | "0") => Some(false),
                _ => None,
            },
            None if is_own => Some(false),
            None => None,
        };
        return Ok(ScheduledJob {
            uuid,
            name: child_text(root, "name").unwrap_or("").to_string(),
            method_name: child_text(root, "methodName").unwrap_or("").to_string(),
            predefined: child_bool(root, "predefined"),
            use_flag: enabled == Some(true),
            enabled,
            schedule: find_child(root, "schedule").map(super::read_properties::parse_value),
        });
    }
    let mdo = find_mdo_element(&doc)
        .ok_or_else(|| MetadataError::InvalidFormat("No ScheduledJob element found".to_string()))?;

    let uuid_str = mdo.attribute("uuid").unwrap_or("");
    let uuid = parse_uuid(uuid_str, "scheduled job")?;

    let props = find_child(mdo, "Properties").ok_or_else(|| {
        MetadataError::InvalidFormat("ScheduledJob missing Properties".to_string())
    })?;

    let job = ScheduledJob {
        uuid,
        name: child_text(props, "Name").unwrap_or("").to_string(),
        method_name: child_text(props, "MethodName").unwrap_or("").to_string(),
        predefined: child_bool(props, "Predefined"),
        use_flag: child_bool(props, "Use"),
        enabled: match child_text(props, "Use") {
            Some("true" | "1") => Some(true),
            Some("false" | "0") => Some(false),
            _ => None,
        },
        schedule: find_child(props, "Schedule").map(super::read_properties::parse_value),
    };

    tracing::debug!(
        job_name = %job.name(),
        uuid = %job.uuid,
        method_name = %job.method_name(),
        predefined = job.is_predefined(),
        "parsed scheduled job"
    );

    Ok(job)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edt_scheduled_job_defaults_omitted_use_for_own_and_preserves_none_for_adopted() {
        let own_off = r#"<mdclass:ScheduledJob xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="3a0dd0b7-89db-44cf-aff7-3cefed774ca8">
            <name>Фоновое</name>
            <methodName>CommonModule.Модуль.Выполнить</methodName>
            <predefined>true</predefined>
        </mdclass:ScheduledJob>"#;
        let job = parse_scheduled_job_xml(own_off).unwrap();
        assert_eq!(job.name(), "Фоновое");
        assert_eq!(job.method_name(), "CommonModule.Модуль.Выполнить");
        assert!(job.is_predefined());
        assert!(!job.is_enabled());
        assert_eq!(job.enabled(), Some(false));
        assert!(job.schedule().is_none());

        let own_on = own_off.replace("<predefined>true</predefined>", "<use> true </use>");
        let enabled = parse_scheduled_job_xml(&own_on).unwrap();
        assert!(enabled.is_enabled());
        assert_eq!(enabled.enabled(), Some(true));

        let adopted = r#"<mdclass:ScheduledJob xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="3a0dd0b7-89db-44cf-aff7-3cefed774ca9">
            <name>Заимствованное</name>
            <objectBelonging>Adopted</objectBelonging>
        </mdclass:ScheduledJob>"#;
        let adj = parse_scheduled_job_xml(adopted).unwrap();
        assert_eq!(adj.enabled(), None);
        assert!(adj.schedule().is_none());
    }
}
