use crate::command::Command;
use crate::error::{MetadataError, Result};

use super::helpers::{
    child_text, find_child, find_mdo_element, is_edt_mdclass_root, mdo_uuid, parse_xml,
};

pub fn parse_command_xml(xml: &str, name: &str) -> Result<Command> {
    let _span = tracing::debug_span!("parse_command_xml", name).entered();

    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        let kind = root.tag_name().name();
        if kind != "Command" && kind != "CommonCommand" {
            return Err(MetadataError::InvalidFormat(format!(
                "Expected a Command or CommonCommand element, found {kind}"
            )));
        }
        let command_name =
            child_text(root, "name").map(str::trim).filter(|s| !s.is_empty()).unwrap_or(name);
        return Ok(Command::new(command_name, mdo_uuid(root)));
    }
    let mdo = find_mdo_element(&doc)
        .ok_or_else(|| MetadataError::InvalidFormat("No Command element found".to_string()))?;

    // The file next to a command module's directory holds `<Command>` (an
    // object's command) or `<CommonCommand>`; any other element means the path
    // led somewhere else, and its uuid must not pass for the command's.
    let kind = mdo.tag_name().name();
    if kind != "Command" && kind != "CommonCommand" {
        return Err(MetadataError::InvalidFormat(format!(
            "Expected a Command or CommonCommand element, found {kind}"
        )));
    }

    let command_name =
        find_child(mdo, "Properties").and_then(|props| child_text(props, "Name")).unwrap_or(name);

    Ok(Command::new(command_name, mdo_uuid(mdo)))
}

/// The command owning a `CommandModule.bsl`, by the XML next to the command's
/// directory: `…/Commands/<Имя>/Ext/CommandModule.bsl` (an object command) and
/// `…/CommonCommands/<Имя>/Ext/CommandModule.bsl` (a common command) share the
/// shape `<collection>/<Имя>.xml`.
pub fn parse_command_from_bsl_path(bsl_path: &std::path::Path) -> Result<Command> {
    parse_command_from_bsl_path_with_owner_in(bsl_path, None, &bsl_conventions::RealFs)
}

pub fn parse_command_from_bsl_path_in(
    bsl_path: &std::path::Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Result<Command> {
    parse_command_from_bsl_path_with_owner_in(bsl_path, None, tree)
}

pub fn parse_command_from_bsl_path_with_owner_in(
    bsl_path: &std::path::Path,
    owner: Option<&super::helpers::EdtOwnerChildren>,
    tree: &dyn bsl_conventions::DirTree,
) -> Result<Command> {
    parse_command_from_bsl_path_with_reader_in(bsl_path, owner, tree, &mut |p| {
        stdx::read_gate::read_to_string(p)
    })
}

pub fn parse_command_from_bsl_path_with_reader_in(
    bsl_path: &std::path::Path,
    owner: Option<&super::helpers::EdtOwnerChildren>,
    tree: &dyn bsl_conventions::DirTree,
    read_text: &mut dyn FnMut(&std::path::Path) -> std::io::Result<String>,
) -> Result<Command> {
    let normalized = bsl_path.to_string_lossy().replace('\\', "/");
    let edt_object_shape = edt_object_command_shape(&normalized);
    if owner.is_some() {
        if let Some(parsed) = edt_object_shape.clone() {
            return parse_edt_command_from_bsl_path_in(bsl_path, parsed, owner, tree, read_text);
        }
    }
    if let Some(
        parsed @ (crate::module_path::CommandModulePath::Common { is_edt: true, .. }
        | crate::module_path::CommandModulePath::Object { is_edt: true, .. }),
    ) = crate::module_path::parse_command_module_path(&normalized)
    {
        return parse_edt_command_from_bsl_path_in(bsl_path, parsed, owner, tree, read_text);
    }

    let command_dir = bsl_path.parent().and_then(|ext| ext.parent()).ok_or_else(|| {
        MetadataError::InvalidFormat(format!("Invalid command module path: {}", bsl_path.display()))
    })?;
    let name = command_dir.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        MetadataError::InvalidFormat(format!(
            "Cannot extract command name from: {}",
            bsl_path.display()
        ))
    })?;
    let collection_dir = command_dir.parent().ok_or_else(|| {
        MetadataError::InvalidFormat(format!(
            "Cannot locate the command collection of: {}",
            bsl_path.display()
        ))
    })?;

    let xml_path = match bsl_conventions::find_child_stem_exact_in(
        tree,
        collection_dir,
        name,
        bsl_conventions::XML_EXTENSION,
    ) {
        Some(path) => path,
        None => {
            if let Some(parsed) = edt_object_shape {
                return parse_edt_command_from_bsl_path_in(
                    bsl_path, parsed, owner, tree, read_text,
                );
            }
            return Err(MetadataError::InvalidFormat(format!(
                "Cannot locate command XML for '{name}' in {}",
                collection_dir.display()
            )));
        }
    };
    let xml = read_text(&xml_path).map_err(|error| {
        MetadataError::InvalidFormat(format!("cannot read {}: {error}", xml_path.display()))
    })?;

    parse_command_xml(&xml, name)
}

fn edt_object_command_shape<'a>(
    normalized: &'a str,
) -> Option<crate::module_path::CommandModulePath<'a>> {
    let parts: Vec<&str> = normalized.split('/').collect();
    let n = parts.len();
    if n < 5
        || bsl_conventions::conventional_of(parts[n - 1])
            != Some(bsl_conventions::ConventionalName::CommandModule)
        || !crate::module_path::is_commands_dir(parts[n - 3])
        || !crate::module_path::is_known_collection_dir(parts[n - 5])
    {
        return None;
    }
    Some(crate::module_path::CommandModulePath::Object {
        collection: parts[n - 5],
        object_name: parts[n - 4],
        command_name: parts[n - 2],
        is_edt: true,
    })
}

fn parse_edt_command_from_bsl_path_in(
    bsl_path: &std::path::Path,
    parsed: crate::module_path::CommandModulePath<'_>,
    owner: Option<&super::helpers::EdtOwnerChildren>,
    tree: &dyn bsl_conventions::DirTree,
    read_text: &mut dyn FnMut(&std::path::Path) -> std::io::Result<String>,
) -> Result<Command> {
    let cmd_dir = bsl_path.parent().ok_or_else(|| {
        MetadataError::InvalidFormat(format!(
            "Invalid EDT command module path: {}",
            bsl_path.display()
        ))
    })?;
    match parsed {
        crate::module_path::CommandModulePath::Common { command_name, .. } => {
            let mdo_path = bsl_conventions::find_child_stem_exact_in(
                tree,
                cmd_dir,
                command_name,
                bsl_conventions::MDO_EXTENSION,
            )
            .ok_or_else(|| {
                MetadataError::InvalidFormat(format!(
                    "Cannot find EDT common command descriptor in {}",
                    cmd_dir.display()
                ))
            })?;
            let xml = read_text(&mdo_path).map_err(|error| {
                MetadataError::InvalidFormat(format!("cannot read {}: {error}", mdo_path.display()))
            })?;
            parse_command_xml(&xml, command_name)
        }
        crate::module_path::CommandModulePath::Object { object_name, command_name, .. } => {
            if let Some(children) = owner {
                let (resolved_name, uuid) =
                    children.find_command(command_name).ok_or_else(|| {
                        MetadataError::InvalidFormat(format!(
                        "Command '{command_name}' not declared in snapshot owner '{object_name}'"
                    ))
                    })?;
                return Ok(Command::new(resolved_name, uuid));
            }
            let obj_dir = cmd_dir
                .parent()
                .and_then(|commands_dir| commands_dir.parent())
                .ok_or_else(|| {
                    MetadataError::InvalidFormat(format!(
                        "Cannot locate owner directory for EDT command: {}",
                        bsl_path.display()
                    ))
                })?;
            let mdo_path = bsl_conventions::find_child_stem_exact_in(
                tree,
                obj_dir,
                object_name,
                bsl_conventions::MDO_EXTENSION,
            )
            .ok_or_else(|| {
                MetadataError::InvalidFormat(format!(
                    "Cannot find owner EDT descriptor for command '{}' in {}",
                    command_name,
                    obj_dir.display()
                ))
            })?;
            let xml = read_text(&mdo_path).map_err(|error| {
                MetadataError::InvalidFormat(format!("cannot read {}: {error}", mdo_path.display()))
            })?;
            let children = super::helpers::parse_edt_owner_children_xml(&xml)?;
            let (resolved_name, uuid) = children.find_command(command_name).ok_or_else(|| {
                MetadataError::InvalidFormat(format!(
                    "Command '{}' not declared in {}",
                    command_name,
                    mdo_path.display()
                ))
            })?;
            Ok(Command::new(resolved_name, uuid))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBJECT_COMMAND_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Command uuid="3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111">
        <Properties>
            <Name>ДобавитьРеквизит</Name>
            <Action>ДобавитьРеквизит</Action>
        </Properties>
    </Command>
</MetaDataObject>"#;

    const COMMON_COMMAND_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <CommonCommand uuid="5b9f7d02-c0da-4e02-b48a-1a5f2a6d7222">
        <Properties>
            <Name>АвтономнаяРабота</Name>
        </Properties>
    </CommonCommand>
</MetaDataObject>"#;

    #[test]
    fn parses_an_object_command_with_its_uuid() {
        let command = parse_command_xml(OBJECT_COMMAND_XML, "ДобавитьРеквизит").unwrap();
        assert_eq!(command.name(), "ДобавитьРеквизит");
        assert_eq!(command.uuid().to_string(), "3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111");
    }

    #[test]
    fn parses_a_common_command_with_its_uuid() {
        let command = parse_command_xml(COMMON_COMMAND_XML, "АвтономнаяРабота").unwrap();
        assert_eq!(command.name(), "АвтономнаяРабота");
        assert_eq!(command.uuid().to_string(), "5b9f7d02-c0da-4e02-b48a-1a5f2a6d7222");
    }

    /// A missing uuid degrades to nil: the command still loads, and a consumer
    /// of the uuid (the vendor-support map) sees an unidentified object.
    #[test]
    fn missing_uuid_degrades_to_nil() {
        let xml = OBJECT_COMMAND_XML.replace(" uuid=\"3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111\"", "");
        let command = parse_command_xml(&xml, "ДобавитьРеквизит").unwrap();
        assert!(command.uuid().is_nil());
    }

    /// A malformed uuid degrades the same way instead of losing the command.
    #[test]
    fn malformed_uuid_degrades_to_nil() {
        let xml = OBJECT_COMMAND_XML
            .replace("uuid=\"3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111\"", "uuid=\"не-uuid\"");
        let command = parse_command_xml(&xml, "ДобавитьРеквизит").unwrap();
        assert!(command.uuid().is_nil());
    }

    /// A foreign collection's file is rejected: its uuid must not pass for a
    /// command's owner identity.
    #[test]
    fn a_non_command_element_is_rejected() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa">
        <Properties>
            <Name>Товары</Name>
        </Properties>
    </Catalog>
</MetaDataObject>"#;
        assert!(parse_command_xml(xml, "Товары").is_err());
    }

    /// The production shape: the XML found next to the command's directory,
    /// both for an object command (`Catalogs/…/Commands/…`) and a common one.
    #[test]
    fn reads_the_command_from_a_bsl_module_path() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();

        let write_command = |collection: &str, name: &str, xml: &str| {
            let module_dir = root.join(collection).join(name).join("Ext");
            std::fs::create_dir_all(&module_dir).unwrap();
            std::fs::write(module_dir.join("CommandModule.bsl"), "").unwrap();
            std::fs::write(root.join(collection).join(format!("{name}.xml")), xml).unwrap();
            root.join(collection).join(name).join("Ext").join("CommandModule.bsl")
        };

        let object_module = write_command("Commands", "ДобавитьРеквизит", OBJECT_COMMAND_XML);
        let command = parse_command_from_bsl_path(&object_module).unwrap();
        assert_eq!(command.name(), "ДобавитьРеквизит");
        assert_eq!(command.uuid().to_string(), "3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111");

        let common_module = write_command("CommonCommands", "АвтономнаяРабота", COMMON_COMMAND_XML);
        let command = parse_command_from_bsl_path(&common_module).unwrap();
        assert_eq!(command.name(), "АвтономнаяРабота");
        assert_eq!(command.uuid().to_string(), "5b9f7d02-c0da-4e02-b48a-1a5f2a6d7222");
    }

    #[test]
    fn edt_command_from_bsl_path_reads_common_and_inline_object_commands() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();

        let common_dir = root.join("CommonCommands/АвтономнаяРабота");
        std::fs::create_dir_all(&common_dir).unwrap();
        std::fs::write(
            common_dir.join("АвтономнаяРабота.mdo"),
            r#"<mdclass:CommonCommand xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="5b9f7d02-c0da-4e02-b48a-1a5f2a6d7222"><name>АвтономнаяРабота</name></mdclass:CommonCommand>"#,
        )
        .unwrap();
        let common_bsl = common_dir.join("CommandModule.bsl");
        std::fs::write(&common_bsl, "").unwrap();
        let cmd = parse_command_from_bsl_path(&common_bsl).unwrap();
        assert_eq!(cmd.name(), "АвтономнаяРабота");
        assert_eq!(cmd.uuid().to_string(), "5b9f7d02-c0da-4e02-b48a-1a5f2a6d7222");

        let obj_dir = root.join("Catalogs/Товары");
        let obj_cmd_dir = obj_dir.join("Commands/Печать");
        std::fs::create_dir_all(&obj_cmd_dir).unwrap();
        std::fs::write(
            obj_dir.join("Товары.mdo"),
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111"><name>Товары</name><commands uuid="3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111"><name>Печать</name></commands></mdclass:Catalog>"#,
        )
        .unwrap();
        let obj_bsl = obj_cmd_dir.join("CommandModule.bsl");
        std::fs::write(&obj_bsl, "").unwrap();
        let obj_cmd = parse_command_from_bsl_path(&obj_bsl).unwrap();
        assert_eq!(obj_cmd.name(), "Печать");
        assert_eq!(obj_cmd.uuid().to_string(), "3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e111");

        // Same-length + same-mtime edit of owner `.mdo` must never serve cached stale UUID.
        let mdo_path = obj_dir.join("Товары.mdo");
        let saved_mtime = std::fs::metadata(&mdo_path).unwrap().modified().unwrap();
        std::fs::write(
            &mdo_path,
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111"><name>Товары</name><commands uuid="3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e112"><name>Печать</name></commands></mdclass:Catalog>"#,
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&mdo_path)
            .unwrap()
            .set_modified(saved_mtime)
            .unwrap();
        let updated = parse_command_from_bsl_path(&obj_bsl).unwrap();
        assert_eq!(updated.uuid().to_string(), "3c1a9e64-8a2b-4a2a-9f61-9b6f4b23e112");
    }

    #[test]
    fn designer_canonical_command_probe_does_not_list_collection_dir() {
        struct CountingFs(std::cell::Cell<usize>);
        impl bsl_conventions::DirTree for CountingFs {
            fn child_names(&self, dir: &std::path::Path) -> Vec<std::ffi::OsString> {
                let names = bsl_conventions::RealFs.child_names(dir);
                self.0.set(self.0.get() + names.len());
                names
            }
            fn kind_of(&self, path: &std::path::Path) -> Option<bsl_conventions::EntryKind> {
                bsl_conventions::RealFs.kind_of(path)
            }
            fn entries(&self, dir: &std::path::Path) -> Vec<bsl_conventions::TreeEntry> {
                let entries = bsl_conventions::RealFs.entries(dir);
                self.0.set(self.0.get() + entries.len());
                entries
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let cc = dir.path().join("CommonCommands");
        for i in 0..10 {
            let ext = cc.join(format!("C{i}/Ext"));
            std::fs::create_dir_all(&ext).unwrap();
            std::fs::write(ext.join("CommandModule.bsl"), "").unwrap();
            std::fs::write(cc.join(format!("C{i}.xml")), COMMON_COMMAND_XML).unwrap();
        }
        let fs = CountingFs(std::cell::Cell::new(0));
        for i in 0..10 {
            let bsl = cc.join(format!("C{i}/Ext/CommandModule.bsl"));
            assert!(parse_command_from_bsl_path_in(&bsl, &fs).is_ok());
        }
        assert_eq!(fs.0.get(), 0, "canonical Designer command probe must not enumerate siblings");
    }

    #[test]
    fn edt_object_command_named_ext_under_common_commands_owner() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let owner_mdo = dir.path().join("Catalogs/CommonCommands/CommonCommands.mdo");
        let cmd_bsl = dir.path().join("Catalogs/CommonCommands/Commands/Ext/CommandModule.bsl");
        std::fs::create_dir_all(cmd_bsl.parent().unwrap()).unwrap();
        let mdo_xml = r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>CommonCommands</name><commands uuid="11111111-1111-1111-1111-111111111111"><name>Ext</name></commands></m:Catalog>"#;
        std::fs::write(&owner_mdo, mdo_xml).unwrap();
        std::fs::write(&cmd_bsl, "").unwrap();

        let owner = super::super::parse_edt_owner_children_xml(mdo_xml).unwrap();
        let with_owner = parse_command_from_bsl_path_with_owner_in(
            &cmd_bsl,
            Some(&owner),
            &bsl_conventions::RealFs,
        )
        .unwrap();
        assert_eq!(with_owner.name(), "Ext");
        assert_eq!(with_owner.uuid().to_string(), "11111111-1111-1111-1111-111111111111");

        let without_owner = parse_command_from_bsl_path(&cmd_bsl).unwrap();
        assert_eq!(without_owner.uuid().to_string(), "11111111-1111-1111-1111-111111111111");
    }
}
