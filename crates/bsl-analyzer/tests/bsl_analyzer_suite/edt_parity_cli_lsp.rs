//! End-to-end Designer ↔ EDT parity tests (E2 / issue #900):
//! 1. Synchronous Demo configuration analyzed via `bsl-analyzer analyze` produces
//!    identical diagnostics across Designer XML and EDT 2026.2.2+21 layouts,
//!    with 0 false positives on form handlers/attributes/elements/predefined
//!    and a positive `UnusedParameters` control firing in both formats.
//! 2. Live LSP metadata-only edit of an EDT `Form.form` refreshes diagnostics
//!    for the open `Module.bsl` without touching BSL text.

use super::common;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use common::Lsp;
use serde_json::{json, Value};

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

const COMMON_MODULE_BSL: &str = "\
Процедура ВыполнитьСерверноеДействие(Значение) Экспорт
    Если Значение = Неопределено Тогда
        Возврат;
    КонецЕсли;
КонецПроцедуры
";

const OBJECT_MODULE_BSL: &str = "\
Процедура ПередЗаписью(Отказ)
    Если Отказ Тогда
        Возврат;
    КонецЕсли;
    Если Артикул = \"\" Тогда
        ОбщийСервис.ВыполнитьСерверноеДействие(Ссылка);
    КонецЕсли;
    Для Каждого Строка Из Состав Цикл
        Если Строка.Количество = 0 Тогда
            Возврат;
        КонецЕсли;
    КонецЦикла;
КонецПроцедуры

Процедура ПроверитьПредопределенный() Экспорт
    Элемент = ПредопределенноеЗначение(\"Справочник.Товары.Доставка\");
    Отсутствующий = ПредопределенноеЗначение(\"Справочник.Товары.НетТакого\");
    ОбщийСервис.ВыполнитьСерверноеДействие(Элемент);
    ОбщийСервис.ВыполнитьСерверноеДействие(Отсутствующий);
КонецПроцедуры
";

const FORM_MODULE_BSL: &str = "\
&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
    Если Отказ Или СтандартнаяОбработка Тогда
        Возврат;
    КонецЕсли;
    Элементы.ПолеАртикул.Видимость = Истина;
    Счетчик = Объект.Артикул;
    ВспомогательнаяПроцедура(Счетчик, 1);
КонецПроцедуры

&НаКлиенте
Процедура ВыполнитьКомандуФормы(Команда)
    Если Команда = Неопределено Тогда
        Возврат;
    КонецЕсли;
КонецПроцедуры

&НаСервере
Процедура ВспомогательнаяПроцедура(Используемый, НеиспользуемыйПараметр)
    Если Используемый = \"\" Тогда
        Возврат;
    КонецЕсли;
КонецПроцедуры
";

const COMMAND_MODULE_BSL: &str = "\
&НаКлиенте
Процедура ОбработкаКоманды(ПараметрКоманды, ПараметрыВыполненияКоманды)
    Если ПараметрКоманды = Неопределено Или ПараметрыВыполненияКоманды = Неопределено Тогда
        Возврат;
    КонецЕсли;
КонецПроцедуры
";

fn write_designer_demo(root: &Path) {
    write(
        &root.join("Configuration.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
  <Configuration uuid="11111111-1111-1111-1111-111111111111">
    <Properties>
      <Name>Demo900</Name>
      <DefaultRunMode>ManagedApplication</DefaultRunMode>
      <CompatibilityMode>Version8_3_24</CompatibilityMode>
    </Properties>
    <ChildObjects>
      <CommonModule>ОбщийСервис</CommonModule>
      <Catalog>Товары</Catalog>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );
    write(
        &root.join("CommonModules/ОбщийСервис.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <CommonModule uuid="22222222-2222-2222-2222-222222222222">
    <Properties>
      <Name>ОбщийСервис</Name>
      <Global>false</Global>
      <ClientManagedApplication>false</ClientManagedApplication>
      <Server>true</Server>
      <ExternalConnection>false</ExternalConnection>
      <ClientOrdinaryApplication>false</ClientOrdinaryApplication>
      <ServerCall>false</ServerCall>
      <Privileged>false</Privileged>
      <ReturnValuesReuse>DontUse</ReturnValuesReuse>
    </Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(&root.join("CommonModules/ОбщийСервис/Ext/Module.bsl"), COMMON_MODULE_BSL);

    write(
        &root.join("Catalogs/Товары.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
  <Catalog uuid="33333333-3333-3333-3333-333333333333">
    <Properties>
      <Name>Товары</Name>
      <CodeLength>9</CodeLength>
      <CodeType>String</CodeType>
      <DescriptionLength>50</DescriptionLength>
    </Properties>
    <ChildObjects>
      <Attribute uuid="33333333-0000-0000-0000-000000000001">
        <Properties>
          <Name>Артикул</Name>
          <Type><v8:Type>xs:string</v8:Type><v8:StringQualifiers><v8:Length>25</v8:Length></v8:StringQualifiers></Type>
        </Properties>
      </Attribute>
      <TabularSection uuid="33333333-0000-0000-0000-000000000002">
        <Properties><Name>Состав</Name></Properties>
        <ChildObjects>
          <Attribute uuid="33333333-0000-0000-0000-000000000003">
            <Properties>
              <Name>Количество</Name>
              <Type><v8:Type>xs:decimal</v8:Type><v8:NumberQualifiers><v8:Digits>10</v8:Digits><v8:FractionDigits>0</v8:FractionDigits></v8:NumberQualifiers></Type>
            </Properties>
          </Attribute>
        </ChildObjects>
      </TabularSection>
      <Form>ФормаЭлемента</Form>
      <Command>Печать</Command>
    </ChildObjects>
  </Catalog>
</MetaDataObject>"#,
    );
    write(
        &root.join("Catalogs/Товары/Ext/Predefined.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<PredefinedData xmlns="http://v8.1c.ru/8.3/xcf/predef" version="2.20">
  <Item id="44444444-4444-4444-4444-444444444444">
    <Name>Доставка</Name>
    <IsFolder>false</IsFolder>
  </Item>
</PredefinedData>"#,
    );
    write(&root.join("Catalogs/Товары/Ext/ObjectModule.bsl"), OBJECT_MODULE_BSL);
    write(
        &root.join("Catalogs/Товары/Forms/ФормаЭлемента.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Form uuid="55555555-5555-5555-5555-555555555555">
    <Properties><Name>ФормаЭлемента</Name><FormType>Managed</FormType></Properties>
  </Form>
</MetaDataObject>"#,
    );
    write(
        &root.join("Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
  <Events>
    <Event name="OnCreateAtServer">ПриСозданииНаСервере</Event>
  </Events>
  <ChildItems>
    <InputField name="ПолеАртикул" id="1">
      <DataPath>Объект.Артикул</DataPath>
    </InputField>
  </ChildItems>
  <Attributes>
    <Attribute name="Объект" id="1">
      <Type><v8:Type>cfg:CatalogObject.Товары</v8:Type></Type>
      <MainAttribute>true</MainAttribute>
    </Attribute>
    <Attribute name="Счетчик" id="2">
      <Type><v8:Type>xs:string</v8:Type></Type>
    </Attribute>
  </Attributes>
  <Commands>
    <Command name="ВыполнитьКоманду" id="1">
      <Action>ВыполнитьКомандуФормы</Action>
    </Command>
  </Commands>
</Form>"#,
    );
    write(&root.join("Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form/Module.bsl"), FORM_MODULE_BSL);
    write(
        &root.join("Catalogs/Товары/Commands/Печать.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
  <Command uuid="66666666-6666-6666-6666-666666666666">
    <Properties><Name>Печать</Name></Properties>
  </Command>
</MetaDataObject>"#,
    );
    write(&root.join("Catalogs/Товары/Commands/Печать/Ext/CommandModule.bsl"), COMMAND_MODULE_BSL);
}

fn write_edt_demo(root: &Path) {
    let src = root.join("src");
    write(
        &src.join("Configuration/Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111">
  <name>Demo900</name>
  <defaultRunMode>ManagedApplication</defaultRunMode>
  <compatibilityMode>8.3.24</compatibilityMode>
  <commonModules>CommonModule.ОбщийСервис</commonModules>
  <catalogs>Catalog.Товары</catalogs>
</mdclass:Configuration>"#,
    );
    write(
        &src.join("CommonModules/ОбщийСервис/ОбщийСервис.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-2222-2222-222222222222">
  <name>ОбщийСервис</name>
  <server>true</server>
</mdclass:CommonModule>"#,
    );
    write(&src.join("CommonModules/ОбщийСервис/Module.bsl"), COMMON_MODULE_BSL);

    write(
        &src.join("Catalogs/Товары/Товары.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="33333333-3333-3333-3333-333333333333">
  <name>Товары</name>
  <codeLength>9</codeLength>
  <codeType>String</codeType>
  <descriptionLength>50</descriptionLength>
  <predefined>
    <items id="44444444-4444-4444-4444-444444444444">
      <name>Доставка</name>
    </items>
  </predefined>
  <attributes uuid="33333333-0000-0000-0000-000000000001">
    <name>Артикул</name>
    <type><types>String</types><stringQualifiers><length>25</length></stringQualifiers></type>
  </attributes>
  <tabularSections uuid="33333333-0000-0000-0000-000000000002">
    <name>Состав</name>
    <attributes uuid="33333333-0000-0000-0000-000000000003">
      <name>Количество</name>
      <type><types>Number</types><numberQualifiers><precision>10</precision></numberQualifiers></type>
    </attributes>
  </tabularSections>
  <forms uuid="55555555-5555-5555-5555-555555555555">
    <name>ФормаЭлемента</name>
  </forms>
  <commands uuid="66666666-6666-6666-6666-666666666666">
    <name>Печать</name>
  </commands>
</mdclass:Catalog>"#,
    );
    write(&src.join("Catalogs/Товары/ObjectModule.bsl"), OBJECT_MODULE_BSL);
    write(
        &src.join("Catalogs/Товары/Forms/ФормаЭлемента/Form.form"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:form="http://g5.1c.ru/v8/dt/form">
  <items xsi:type="form:FormField">
    <name>ПолеАртикул</name>
    <id>1</id>
    <dataPath xsi:type="form:DataPath">
      <segments>Объект.Артикул</segments>
    </dataPath>
  </items>
  <handlers>
    <event>OnCreateAtServer</event>
    <name>ПриСозданииНаСервере</name>
  </handlers>
  <attributes>
    <name>Объект</name>
    <id>1</id>
    <valueType><types>CatalogObject.Товары</types></valueType>
    <main>true</main>
  </attributes>
  <attributes>
    <name>Счетчик</name>
    <id>2</id>
    <valueType><types>String</types></valueType>
  </attributes>
  <formCommands>
    <name>ВыполнитьКоманду</name>
    <id>1</id>
    <action xsi:type="form:FormCommandHandlerContainer">
      <handler><name>ВыполнитьКомандуФормы</name></handler>
    </action>
  </formCommands>
</form:Form>"#,
    );
    write(&src.join("Catalogs/Товары/Forms/ФормаЭлемента/Module.bsl"), FORM_MODULE_BSL);
    write(&src.join("Catalogs/Товары/Commands/Печать/CommandModule.bsl"), COMMAND_MODULE_BSL);
}

fn logical_module_key(source_dir: &Path, path: &str) -> String {
    let p = Path::new(path);
    let rel = p
        .strip_prefix(source_dir)
        .map(Path::to_path_buf)
        .or_else(|_| {
            source_dir.canonicalize().and_then(|canon| {
                p.strip_prefix(&canon).map(Path::to_path_buf).map_err(std::io::Error::other)
            })
        })
        .unwrap_or_else(|_| p.to_path_buf());
    let norm = rel.to_string_lossy().replace('\\', "/");
    norm.strip_prefix("src/").unwrap_or(&norm).replace("/Ext/Form/", "/").replace("/Ext/", "/")
}

fn run_analyze(source_dir: &Path) -> BTreeSet<(String, String, u64)> {
    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args(["analyze", "-s", source_dir.to_str().unwrap(), "--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("failed to run bsl-analyzer analyze");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut set = BTreeSet::new();
    let mut file_count = 0usize;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let ev: Value = serde_json::from_str(line).unwrap();
        if ev["type"] == "file" {
            file_count += 1;
            let key = logical_module_key(source_dir, ev["path"].as_str().unwrap());
            for diag in ev["diagnostics"].as_array().unwrap() {
                let code = diag["code"].as_str().unwrap().to_string();
                let start_line = diag["start_line"].as_u64().unwrap();
                set.insert((key.clone(), code, start_line));
            }
        }
    }
    assert_eq!(file_count, 4, "expected all 4 BSL modules analyzed in {}", source_dir.display());
    set
}

#[test]
fn demo_900_designer_and_edt_diagnostics_parity_with_positive_control() {
    let designer = stdx::test_temp::tempdir().unwrap();
    let edt = stdx::test_temp::tempdir().unwrap();

    write_designer_demo(designer.path());
    write_edt_demo(edt.path());

    let designer_diags = run_analyze(designer.path());
    let edt_diags = run_analyze(edt.path());

    assert_eq!(
        edt_diags, designer_diags,
        "EDT diagnostics diverged from Designer!\nEDT: {edt_diags:#?}\nDesigner: {designer_diags:#?}"
    );
    assert!(
        edt_diags.iter().any(|(_, code, _)| code == "UnusedParameters"),
        "positive control UnusedParameters must fire in both formats: {edt_diags:#?}"
    );
    assert!(
        !edt_diags.iter().any(|(_, code, _)| code == "UnusedLocalMethod"),
        "form handlers must not trigger false UnusedLocalMethod: {edt_diags:#?}"
    );
    assert!(
        !edt_diags.iter().any(|(_, code, _)| code == "UnresolvedMethodCall"),
        "common module calls must resolve: {edt_diags:#?}"
    );
    assert!(
        edt_diags.iter().any(|(p, code, line)| {
            p.ends_with("Catalogs/Товары/ObjectModule.bsl")
                && code == "UnresolvedMetadataPath"
                && *line == 16
        }),
        "missing predefined item НетТакого must fire UnresolvedMetadataPath (proving inline <predefined> was loaded and closed): {edt_diags:#?}"
    );
    assert!(
        !edt_diags.iter().any(|(p, code, line)| {
            p.ends_with("Catalogs/Товары/ObjectModule.bsl")
                && code == "UnresolvedMetadataPath"
                && *line == 15
        }),
        "existing inline predefined item Доставка must NOT fire UnresolvedMetadataPath: {edt_diags:#?}"
    );
}

#[test]
fn edt_form_respects_source_exclude_globs() {
    let root = stdx::test_temp::tempdir().unwrap();
    write(
        &root.path().join("bsl-analyzer.toml"),
        "[source]\nroot = \".\"\nexclude_globs = [\"**/Form.form\"]\n",
    );
    write(
        &root.path().join("Configuration/Configuration.mdo"),
        r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111"><name>Excl</name><commonForms>CommonForm.Главная</commonForms></mdclass:Configuration>"#,
    );
    write(
        &root.path().join("CommonForms/Главная/Главная.mdo"),
        r#"<mdclass:CommonForm xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-2222-2222-222222222222"><name>Главная</name></mdclass:CommonForm>"#,
    );
    write(
        &root.path().join("CommonForms/Главная/Form.form"),
        r#"<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form"><handlers><event>OnOpen</event><name>ПриОткрытии</name></handlers></form:Form>"#,
    );
    write(
        &root.path().join("CommonForms/Главная/Module.bsl"),
        "&НаКлиенте\nПроцедура ПриОткрытии()\n    Возврат;\nКонецПроцедуры\n",
    );

    let output = Command::new(env!("CARGO_BIN_EXE_bsl-analyzer-app"))
        .args(["analyze", "-s", root.path().to_str().unwrap(), "--format", "jsonl"])
        .env_remove("ONEC_CONFIGURATIONS_ROOT")
        .output()
        .expect("analyze failed");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let has_unused = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["type"] == "file")
        .flat_map(|e| e["diagnostics"].as_array().cloned().unwrap_or_default())
        .any(|d| d["code"] == "UnusedLocalMethod");
    assert!(
        has_unused,
        "excluded Form.form must not suppress UnusedLocalMethod on ПриОткрытии: {stdout}"
    );
}

#[test]
fn live_lsp_edt_ordinary_form_json_sidecar_edit_refreshes_diagnostics() {
    let root = stdx::test_temp::tempdir().unwrap();
    let src = root.path().join("src");
    write(
        &src.join("Configuration/Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111">
  <name>LiveOrdEdt</name>
  <commonForms>CommonForm.Главная</commonForms>
</mdclass:Configuration>"#,
    );
    write(
        &src.join("CommonForms/Главная/Главная.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:CommonForm xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-2222-2222-222222222222">
  <name>Главная</name>
  <formType>Ordinary</formType>
</mdclass:CommonForm>"#,
    );
    write(&src.join("CommonForms/Главная/Form.oform"), "binary-placeholder");
    let sidecar_path = src.join("CommonForms/Главная/Form.json");
    write(&sidecar_path, r#"{"schema":2,"form":{"boundHandlers":[]}}"#);
    let module_path = src.join("CommonForms/Главная/Module.bsl");
    let module_text = "\
Процедура НоваяКоманда()
    Возврат;
КонецПроцедуры

Процедура НеиспользуемаяПроцедура()
    Возврат;
КонецПроцедуры
";
    write(&module_path, module_text);

    let mut lsp = Lsp::start(root.path());
    let module_uri = lsp_types::Url::from_file_path(&module_path).unwrap();
    let sidecar_uri = lsp_types::Url::from_file_path(&sidecar_path).unwrap();

    let initial = lsp.open(&module_path, module_text);
    let unused_lines = |msg: &Value| -> Vec<u64> {
        msg["params"]["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["code"] == "UnusedLocalMethod")
            .filter_map(|d| d["range"]["start"]["line"].as_u64())
            .collect()
    };
    let has_both_unused = |msg: &Value| {
        msg["params"]["uri"].as_str() == Some(module_uri.as_str()) && unused_lines(msg).len() == 2
    };
    if !has_both_unused(&initial) {
        lsp.wait_for(|msg| {
            msg["method"] == "textDocument/publishDiagnostics" && has_both_unused(msg)
        });
    }

    write(&sidecar_path, r#"{"schema":2,"form":{"boundHandlers":["НоваяКоманда"]}}"#);
    lsp.send(json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeWatchedFiles",
        "params": {"changes": [{"uri": sidecar_uri, "type": 2}]}
    }));

    // Sidecar must be ACCEPTED (no OrdinaryFormDialogUnread), bind НоваяКоманда (line 0),
    // and keep UnusedLocalMethod active on НеиспользуемаяПроцедура (line 4).
    lsp.wait_for(|msg| {
        msg["method"] == "textDocument/publishDiagnostics"
            && msg["params"]["uri"].as_str() == Some(module_uri.as_str())
            && msg["params"]["diagnostics"].as_array().is_some_and(|ds| {
                !ds.iter().any(|d| d["code"] == "OrdinaryFormDialogUnread")
                    && unused_lines(msg) == vec![4]
            })
    });

    // Breaking Form.json must report OrdinaryFormDialogUnread with EDT paths (Form.json, not Ext/Form/Form.json).
    write(&sidecar_path, "{");
    lsp.send(json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeWatchedFiles",
        "params": {"changes": [{"uri": sidecar_uri, "type": 2}]}
    }));
    lsp.wait_for(|msg| {
        msg["method"] == "textDocument/publishDiagnostics"
            && msg["params"]["uri"].as_str() == Some(module_uri.as_str())
            && msg["params"]["diagnostics"].as_array().is_some_and(|ds| {
                ds.iter().any(|d| {
                    d["code"] == "OrdinaryFormDialogUnread"
                        && d["message"].as_str().is_some_and(|m| {
                            m.contains("Form.json") && !m.contains("Ext/Form/Form.json")
                        })
                })
            })
    });
    lsp.shutdown(99);
}

#[test]
fn live_lsp_edt_form_metadata_only_edit_refreshes_diagnostics() {
    let root = stdx::test_temp::tempdir().unwrap();
    let src = root.path().join("src");
    write(
        &src.join("Configuration/Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111">
  <name>LiveEdt</name>
  <commonForms>CommonForm.Главная</commonForms>
</mdclass:Configuration>"#,
    );
    write(
        &src.join("CommonForms/Главная/Главная.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:CommonForm xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-2222-2222-222222222222">
  <name>Главная</name>
</mdclass:CommonForm>"#,
    );
    let form_xml_path = src.join("CommonForms/Главная/Form.form");
    write(
        &form_xml_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:form="http://g5.1c.ru/v8/dt/form">
</form:Form>"#,
    );
    let module_path = src.join("CommonForms/Главная/Module.bsl");
    let module_text = "&НаКлиенте\nПроцедура НоваяКоманда(Команда)\n    Если Команда = Неопределено Тогда\n        Возврат;\n    КонецЕсли;\nКонецПроцедуры\n";
    write(&module_path, module_text);

    let mut lsp = Lsp::start(root.path());
    let module_uri = lsp_types::Url::from_file_path(&module_path).unwrap();
    let form_uri = lsp_types::Url::from_file_path(&form_xml_path).unwrap();

    let initial = lsp.open(&module_path, module_text);
    let has_unused_method = |msg: &Value| {
        msg["params"]["uri"].as_str() == Some(module_uri.as_str())
            && msg["params"]["diagnostics"]
                .as_array()
                .is_some_and(|ds| ds.iter().any(|d| d["code"] == "UnusedLocalMethod"))
    };
    if !has_unused_method(&initial) {
        lsp.wait_for(|msg| {
            msg["method"] == "textDocument/publishDiagnostics" && has_unused_method(msg)
        });
    }

    // Metadata-only edit: bind НоваяКоманда in Form.form without touching Module.bsl.
    write(
        &form_xml_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:form="http://g5.1c.ru/v8/dt/form">
  <formCommands>
    <name>НоваяКоманда</name>
    <id>1</id>
    <action xsi:type="form:FormCommandHandlerContainer">
      <handler><name>НоваяКоманда</name></handler>
    </action>
  </formCommands>
</form:Form>"#,
    );
    lsp.send(json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeWatchedFiles",
        "params": {"changes": [{"uri": form_uri, "type": 2}]}
    }));

    lsp.wait_for(|msg| {
        msg["method"] == "textDocument/publishDiagnostics"
            && msg["params"]["uri"].as_str() == Some(module_uri.as_str())
            && msg["params"]["diagnostics"]
                .as_array()
                .is_some_and(|ds| !ds.iter().any(|d| d["code"] == "UnusedLocalMethod"))
    });
    lsp.shutdown(99);
}
