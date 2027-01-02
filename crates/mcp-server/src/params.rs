//! MCP tool parameter types, custom deserializers, and JSON schema builders.

use rmcp::ErrorData as McpError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{contract, tools};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetadataParams {
    /// info (source only) | tree | object | form | template (source only) | status.
    pub(crate) action: String,
    /// `tree`: case-insensitive substring to narrow the returned tree (optional).
    pub(crate) filter: Option<String>,
    /// `tree` in infobase mode: metadata collection, e.g. `Справочники`/`Documents`.
    pub(crate) meta_type: Option<String>,
    /// `tree` in infobase mode: case-insensitive object name/synonym substring.
    pub(crate) name_mask: Option<String>,
    /// `tree` in infobase mode: maximum returned objects (default 100, max 1000).
    pub(crate) max_items: Option<u32>,
    /// Mode-dependent metadata object type. Use a singular analyzer type for `mode=source`
    /// and `mode=auto` without `connection`, e.g. `Документ`/`Справочник`/`ОбщийМодуль`.
    /// Use a plural live-service collection for `mode=infobase` and `mode=auto` with
    /// `connection`, e.g. `Документы`/`Справочники`. Forms are source-only. Required for
    /// `object`, `form` and `template`; values are passed through without singular/plural conversion.
    pub(crate) object_type: Option<String>,
    /// Metadata object name, e.g. `ЗаказКлиента`. Required for `object`; for `form` it
    /// selects the owner object (omit for a configuration-level common form).
    pub(crate) object_name: Option<String>,
    /// `form`: form name (optional; omit to list the owner's forms).
    pub(crate) form_name: Option<String>,
    /// Source `form`/`template`/Role or ChartOfAccounts object: empty for base, extension label for its visible scope; omit for `form`/`template` to include extensions.
    pub(crate) root_id: Option<String>,
    /// `template`: template name (optional; omit to list the owner's templates).
    pub(crate) template_name: Option<String>,
    /// `object`: exact predefined account code in the selected chart of accounts (optional).
    pub(crate) predefined_code: Option<String>,
    /// `tree`/`object`/`info`: output budget in tokens (~4 UTF-8 bytes each)
    /// for `content` and `structuredContent` together (default 6000).
    pub(crate) max_output_tokens: Option<usize>,
    /// Named live 1C connection for `mode=infobase` (optional).
    pub(crate) connection: Option<String>,
    /// auto | source | infobase (default auto).
    pub(crate) mode: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacySearchQueryParams {
    /// Free-text query.
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    pub(crate) query: String,
    /// Cap on returned hits (default 10, minimum 1, max 50).
    #[schemars(range(min = 1))]
    pub(crate) limit: Option<usize>,
    /// Output budget in tokens (~4 chars each) for the text listing and the structured hits
    /// together; over-budget results are trimmed to fit with `budget_exhausted: true` (default
    /// 6000).
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacySearchStatusParams {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocsSearchParams {
    /// Free-text query for the selected search action.
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    pub(crate) query: String,
    /// Cap on returned platform-reference hits (default 10, minimum 1, max 50).
    #[schemars(range(min = 1))]
    pub(crate) limit: Option<usize>,
    /// Output budget in tokens (~4 chars each) for text and structured content together.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListPlatformParams {
    /// Optional platform entity kind: type, method, property, constructor, or global_function.
    pub(crate) kind: Option<tools::platform::PlatformReferenceKind>,
    /// Optional case-insensitive substring of the Russian or English platform entity name.
    pub(crate) name: Option<String>,
    /// Output budget in tokens (~4 chars each) for text and structured content together.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[schemars(transform = document_search_action)]
pub(crate) enum WorkspaceSearchParams {
    SearchCode(LegacySearchQueryParams),
    Status(LegacySearchStatusParams),
    ListPlatform(ListPlatformParams),
    FindDocs(DocsSearchParams),
    SearchDocs(DocsSearchParams),
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[schemars(transform = document_search_action)]
pub(crate) enum ReferenceSearchParams {
    FindDocs(LegacySearchQueryParams),
    SearchDocs(LegacySearchQueryParams),
    Status(LegacySearchStatusParams),
    ListPlatform(ListPlatformParams),
}

pub(crate) fn document_search_action(schema: &mut schemars::Schema) {
    contract::ensure_object_root(schema.ensure_object());

    fn visit(object: &mut serde_json::Map<String, serde_json::Value>) {
        if let Some(properties) =
            object.get_mut("properties").and_then(serde_json::Value::as_object_mut)
        {
            if let Some(action) =
                properties.get_mut("action").and_then(serde_json::Value::as_object_mut)
            {
                action.insert(
                    "description".to_string(),
                    serde_json::Value::String(
                        "Requested search, platform-listing, or lifecycle action.".to_string(),
                    ),
                );
            }
        }
        for value in object.values_mut() {
            match value {
                serde_json::Value::Object(child) => visit(child),
                serde_json::Value::Array(values) => {
                    for value in values {
                        if let serde_json::Value::Object(child) = value {
                            visit(child);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    visit(schema.ensure_object());
}

pub(crate) enum SearchCommand {
    SearchCode(LegacySearchQueryParams),
    Status,
    ListPlatform(ListPlatformParams),
    FindDocs { query: String, limit: Option<usize>, max_output_tokens: Option<usize> },
    SearchDocs { query: String, limit: Option<usize>, max_output_tokens: Option<usize> },
}

impl From<WorkspaceSearchParams> for SearchCommand {
    fn from(params: WorkspaceSearchParams) -> Self {
        match params {
            WorkspaceSearchParams::SearchCode(params) => Self::SearchCode(params),
            WorkspaceSearchParams::Status(_) => Self::Status,
            WorkspaceSearchParams::ListPlatform(params) => Self::ListPlatform(params),
            WorkspaceSearchParams::FindDocs(params) => Self::FindDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
            WorkspaceSearchParams::SearchDocs(params) => Self::SearchDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
        }
    }
}

impl From<ReferenceSearchParams> for SearchCommand {
    fn from(params: ReferenceSearchParams) -> Self {
        match params {
            ReferenceSearchParams::FindDocs(params) => Self::FindDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
            ReferenceSearchParams::SearchDocs(params) => Self::SearchDocs {
                query: params.query,
                limit: params.limit,
                max_output_tokens: params.max_output_tokens,
            },
            ReferenceSearchParams::Status(_) => Self::Status,
            ReferenceSearchParams::ListPlatform(params) => Self::ListPlatform(params),
        }
    }
}

pub(crate) fn deserialize_non_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.is_empty() {
        return Err(serde::de::Error::custom("must not be empty"));
    }
    Ok(value)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntaxHelpByNameParams {
    /// Platform member name to look up, e.g. `СтрНайти` or a type method.
    pub(crate) name: String,
    /// Owning platform type when `name` is a member of a specific type (optional).
    pub(crate) type_name: Option<String>,
    /// Output budget in tokens (~4 chars each) covering the compatibility Markdown and the
    /// structured card together: the Markdown is truncated at a line boundary with a note
    /// pointing at the single-member lookup, and the card's listings take what is left
    /// (`budget_exhausted` says when they were cut). Default 6000.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyntaxHelpByReferenceIdParams {
    /// Exact stable identifier returned by `search(action="list_platform")`.
    #[schemars(length(min = 1))]
    #[serde(deserialize_with = "deserialize_non_empty_string")]
    pub(crate) reference_id: String,
    /// Output budget in tokens (~4 chars each) for Markdown and structured content together.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = syntax_help_xor_schema)]
#[allow(dead_code, reason = "schema-only mirror; deserialization enforces the same XOR below")]
pub(crate) enum SyntaxHelpParamsSchema {
    ByName(SyntaxHelpByNameParams),
    ByReferenceId(SyntaxHelpByReferenceIdParams),
}

pub(crate) enum SyntaxHelpParams {
    ByName(SyntaxHelpByNameParams),
    ByReferenceId(SyntaxHelpByReferenceIdParams),
}

impl<'de> Deserialize<'de> for SyntaxHelpParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("syntax_help params must be an object"))?;
        if object.contains_key("reference_id") {
            if object.contains_key("name") || object.contains_key("type_name") {
                return Err(serde::de::Error::custom(
                    "reference_id cannot be combined with name or type_name",
                ));
            }
            serde_json::from_value(value).map(Self::ByReferenceId).map_err(serde::de::Error::custom)
        } else {
            serde_json::from_value(value).map(Self::ByName).map_err(serde::de::Error::custom)
        }
    }
}

impl JsonSchema for SyntaxHelpParams {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SyntaxHelpParams".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // Inlined, not referenced: this schema IS the published inputSchema, and a root
        // consisting of a `$ref` says nothing about itself — the specification types the
        // root as an object, and a client is not required to follow the reference to
        // learn that.
        <SyntaxHelpParamsSchema as JsonSchema>::json_schema(generator)
    }
}

pub(crate) fn syntax_help_xor_schema(schema: &mut schemars::Schema) {
    let object = schema.ensure_object();
    let Some(mut branches) = object
        .remove("anyOf")
        .or_else(|| object.remove("oneOf"))
        .and_then(|value| value.as_array().cloned())
    else {
        return;
    };
    if let Some(name_branch) = branches.first_mut().and_then(serde_json::Value::as_object_mut) {
        let properties = name_branch
            .entry("properties".to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()
            .expect("schemars emits branch properties as an object");
        properties.insert("reference_id".to_owned(), serde_json::Value::Bool(false));
    }
    object.insert("oneOf".to_owned(), serde_json::Value::Array(branches));
    contract::ensure_object_root(object);
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryParams {
    /// validate | execute | schema.
    pub(crate) action: String,
    /// SDBL text — required for `validate`/`execute`, omitted for `schema`.
    pub(crate) query: Option<String>,
    /// `execute`: cap on returned rows (optional, minimum 1).
    #[schemars(range(min = 1))]
    pub(crate) limit: Option<u32>,
    /// `execute`: named SDBL query parameters (`Param` or `&Param` → value; for dates pass
    /// `{"type": "date", "value": "YYYY-MM-DD[THH:MM:SS]"}` or use `ДАТАВРЕМЯ(...)` in SQL) (optional).
    pub(crate) parameters: Option<std::collections::HashMap<String, serde_json::Value>>,
    /// Named live 1C connection (optional when only one/default connection exists).
    pub(crate) connection: Option<String>,
    /// `validate`: the configuration root the query is meant for — `""` for the configuration,
    /// an extension's id otherwise. An assertion about context, not a narrowing knob: an id
    /// that is not registered fails the call, a registered one is echoed back in `context`.
    pub(crate) root_id: Option<String>,
    /// `execute`: output budget in tokens (~4 chars each) on top of the `limit` row cap —
    /// `limit` bounds how many rows come back, nothing bounds how wide they are. An
    /// over-budget table is truncated at a row boundary with a note (default 6000); when the
    /// row cap fired too, the note says raising the budget alone will not help.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecuteParams {
    /// check | run | eval.
    pub(crate) action: String,
    /// BSL source to `check`/`run`, or the single expression to `eval`.
    pub(crate) code: String,
    /// Named live 1C connection (optional when only one/default connection exists).
    pub(crate) connection: Option<String>,
    /// Source kind for `check`: snippet (default) or complete module.
    pub(crate) input_kind: Option<check_contract::InputKind>,
    /// Expected module kind when `input_kind` is `module`.
    pub(crate) module_type: Option<check_contract::ModuleType>,
    /// Metadata owner or explicit synthetic context for module checks.
    pub(crate) context: Option<check_contract::ModuleContext>,
    /// Output budget in tokens (~4 UTF-8 bytes each) for text and structured content together
    /// (default 6000). Truncated values or user messages are marked explicitly.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventLogParams {
    /// Lower time bound (inclusive), ISO-8601, e.g. `2026-07-05T00:00:00` or `2026-07-05`.
    pub(crate) date_from: Option<String>,
    /// Upper time bound (inclusive), ISO-8601; a date without time (e.g. `2026-07-05`) covers
    /// the end of that day (`23:59:59`).
    pub(crate) date_to: Option<String>,
    /// Severity: Информация/Предупреждение/Ошибка/Примечание or Information/Warning/Error/Note.
    pub(crate) level: Option<String>,
    /// Infobase user name (deleted users can only be matched by name).
    pub(crate) user: Option<String>,
    /// Event name, e.g. `_$Session$_.Authentication` or a metadata event like `_$Data$_.Post`.
    pub(crate) event: Option<String>,
    /// Full metadata name to filter by, e.g. `Документ.ЗаказКлиента`.
    pub(crate) metadata: Option<String>,
    /// Case-insensitive substring filter over the comment/data columns, applied AFTER the
    /// platform read — so it narrows the already-`limit`-capped newest window, it does not
    /// scan the whole log. Widen `limit` if a match may lie deeper.
    pub(crate) contains: Option<String>,
    /// Max records (newest first), default 100, minimum 1, capped at 1000.
    #[schemars(range(min = 1))]
    pub(crate) limit: Option<u32>,
    /// Named live 1C connection (optional when only one/default connection exists).
    pub(crate) connection: Option<String>,
    /// Output budget in tokens (~4 chars each) on top of the `limit` record cap — `limit`
    /// counts records, it does not bound their size. An over-budget read drops the oldest
    /// records, flags `budget_exhausted: true` and carries a `budget_hint` (default 6000);
    /// when the record cap fired too, the hint says raising the budget alone will not help.
    /// In the response, `returned` counts the records actually delivered and `total` the ones
    /// the platform read for this `limit` window — neither is the whole matching population,
    /// which the platform never reports.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GraphParams {
    /// overview | schema | status | node | source | neighbors | callers | callees | resolve
    pub(crate) action: String,
    /// Durable node id (required for node/neighbors/callers/callees).
    pub(crate) id: Option<String>,
    /// Imprecise lookup string (required for `resolve`): wrong casing, a bare method/object
    /// name, or a partial id.
    pub(crate) query: Option<String>,
    /// Durable node ids (required for `source`).
    #[serde(default)]
    pub(crate) ids: Vec<String>,
    /// Output budget in tokens (~4 chars each) for source-bearing actions: `source`
    /// (default 4000) and `node`/`neighbors` at `detail=bodies` (default 6000). When the
    /// body output is truncated the response carries `budget_exhausted: true`.
    pub(crate) max_output_tokens: Option<usize>,
    /// names | signatures | bodies (default: signatures).
    pub(crate) detail: Option<String>,
    /// in | out | both — only for `neighbors` (default: in).
    pub(crate) dir: Option<String>,
    /// Traversal depth for neighbors (default: 1).
    pub(crate) depth: Option<usize>,
    /// Server-side cap on returned neighbour nodes (default: 50).
    pub(crate) max_nodes: Option<usize>,
    /// Keep only edges with these provenances (resolved/inferred/visibility_blocked/unresolved).
    #[serde(default)]
    pub(crate) provenance: Vec<String>,
    /// Keep only edges of these kinds (call/manager_creates/manager_access/query_ref/
    /// contains/data_binding) — lets metadata-impact queries isolate e.g. only `query_ref`.
    #[serde(default)]
    pub(crate) edge_kinds: Vec<String>,
    /// How many top-centrality methods to include in `overview` (default: 20).
    pub(crate) top: Option<usize>,
    /// Ask each edge where its call is written — for `neighbors`/`callers`/`callees`
    /// (default: false). Off, an edge carries no `call_site*` key at all, which is how an
    /// edge nobody asked about is told apart from one that has no place.
    pub(crate) call_sites: Option<bool>,
    /// Cap on places per edge when `call_sites` is on (default: 20, max: 200). What the cap
    /// cuts is declared: `call_sites_total` counts the places before any are shown.
    pub(crate) max_call_sites: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = symbol_info_input_schema)]
pub(crate) struct SymbolInfoParams {
    /// Qualified name of the symbol (primary input): a common-module method
    /// (`ОбщегоНазначения.ЗначениеРеквизитаОбъекта`), a metadata object (`Справочник.Товары`)
    /// or its attribute (`Справочник.Товары.Артикул`), an object/manager module method
    /// (`Документ.ЗаказКлиента.Провести`), or a platform member (`СтрНайти`, `Массив.Добавить`).
    /// Case-insensitive; the MdoType keyword accepts singular or plural, RU or EN.
    pub(crate) symbol: Option<String>,
    /// `path`: the source root that path is spelled against, as carried by every `search`
    /// code hit. Omit for a path already spelled against the workspace; `""` names the
    /// configuration. An extension repeats the configuration's layout, so the same relative
    /// path exists under several roots and the pair is what names one file.
    pub(crate) root_id: Option<String>,
    /// Positional fallback for locals/parameters that have no qualified name: absolute or
    /// workspace-relative `.bsl` path, or a path relative to `root_id`. Requires `line`.
    pub(crate) path: Option<String>,
    /// `path`: 0-based line of the symbol occurrence.
    pub(crate) line: Option<u32>,
    /// `path`: 0-based offset within the line of the symbol occurrence, counted in UTF-16
    /// units — the unit every column this server publishes is counted in, so a
    /// `range.start_character` out of any answer goes straight back in (default 0).
    pub(crate) column: Option<u32>,
    /// Card sections to include: any of `definition` | `type` | `doc`. Empty = all. `usages`
    /// is always a summary and is added when the call graph is ready.
    #[serde(default)]
    pub(crate) include: Vec<String>,
    /// Keep only members of this machine kind; does not affect symbol resolution or `include`.
    pub(crate) member_kind: Option<SymbolMemberKindFilter>,
    /// Keep only members with this exact case-insensitive name.
    pub(crate) member_name: Option<String>,
    /// Type/label language: `ru` (default) or `en`.
    pub(crate) locale: Option<String>,
    /// Output budget in tokens (~4 chars each); an over-budget member list is trimmed and the
    /// response carries `truncated: true` with a `budget_hint` (default 6000).
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SymbolMemberKindFilter {
    Attribute,
    TabularSection,
    Method,
    Variable,
    Property,
    FormAttribute,
    FormElement,
    Handler,
}

impl SymbolMemberKindFilter {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Attribute => "attribute",
            Self::TabularSection => "tabular_section",
            Self::Method => "method",
            Self::Variable => "variable",
            Self::Property => "property",
            Self::FormAttribute => "form_attribute",
            Self::FormElement => "form_element",
            Self::Handler => "handler",
        }
    }
}

pub(crate) fn symbol_info_input_schema(schema: &mut schemars::Schema) {
    let object = schema.ensure_object();
    object.insert(
        "anyOf".to_owned(),
        serde_json::json!([
            {"required": ["symbol"]},
            {"required": ["path", "line"]}
        ]),
    );
    object.insert(
        "dependentRequired".to_owned(),
        serde_json::json!({
            "root_id": ["path", "line"],
            "path": ["line"],
            "line": ["path"],
            "column": ["path", "line"]
        }),
    );
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReferencesParams {
    /// Qualified name of the symbol whose references you want: a common-module method
    /// (`ОбщегоНазначения.ЗначениеРеквизитаОбъекта`), an object/manager module method
    /// (`Справочник.Товары.ОбновитьКэш`), a form-module method
    /// (`Документ.Заказ.Форма.ФормаДокумента.ПриОткрытии` — those need no `Экспорт`, since
    /// handlers never have it), or a short unique name. Case-insensitive. Any OTHER member
    /// declared without `Экспорт` has no qualified name — `symbol_info` reads the same
    /// spelling the same way — so reach it by `path` with `line_content`.
    pub(crate) symbol: Option<String>,
    /// `symbol`: which root to look for the DECLARATION in. The way out of
    /// `outcome: "ambiguous"`, when a configuration and an extension declare the same name.
    /// Not a filter on the answer — that is `area_root_id`.
    pub(crate) anchor_root_id: Option<String>,
    /// `path`: the source root that path is spelled against, as carried by every `search`
    /// code hit. Omit for a path already spelled against the workspace; `""` names the
    /// configuration.
    pub(crate) root_id: Option<String>,
    /// Anchor on a file for what no name addresses (a local, a parameter, a non-exported
    /// member): absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
    /// Needs `line_content` (the text of the line, checked against the file) or `line` (bare
    /// coordinates, taken on trust) — either alone will do, and together they narrow.
    pub(crate) path: Option<String>,
    /// `path`: 0-based line of the occurrence to anchor on.
    pub(crate) line: Option<u32>,
    /// `path`: 0-based offset within the line, counted in UTF-16 units — the unit every
    /// column this server publishes is counted in, so a `range.start_character` out of any
    /// answer goes straight back in. Defaults to 0 for a `path`+`line`
    /// anchor; beside `line_content` it has NO default and narrows only when you pass it —
    /// sending one picks the token under it and refuses when that token is not in your quote,
    /// which is the opposite of what the quote is for.
    pub(crate) column: Option<u32>,
    /// `path`: the text of the line the occurrence is on, as you read it — any substring that
    /// carries at least one whole identifier (a quote cutting a name in half certifies
    /// nothing and is refused by name). Checked against the file before anything is counted,
    /// so a file edited since you read it answers `outcome: "anchor_stale"` instead of a
    /// confident list about whatever token now stands at your coordinates. Makes `line`
    /// optional — and `line` beside it never CHOOSES: when the quote names one symbol the
    /// answer is that symbol wherever it moved (`anchor.relocated_from_line`), and when it
    /// names several the answer is `ambiguous` with `pointed_by_line` on the place your line
    /// stood at.
    pub(crate) line_content: Option<String>,
    /// Show only references from this root. Narrows the ANSWER, not the anchor: a symbol
    /// declared in the configuration and used from an extension takes `anchor_root_id: ""`
    /// with `area_root_id: "<extension>"`.
    pub(crate) area_root_id: Option<String>,
    /// Show only references under this root-relative directory prefix (e.g.
    /// `CommonModules/Продажи`). Combine with `area_root_id`: one relative path lives in
    /// every root that repeats the configuration's layout.
    pub(crate) area_path_prefix: Option<String>,
    /// Keep only these kinds: any of `declaration` | `call` | `write` | `read`. Empty = all.
    #[serde(default)]
    pub(crate) kinds: Vec<String>,
    /// Whether the declaration itself is one of the references (default: true).
    pub(crate) include_declaration: Option<bool>,
    /// Cap on returned references (default 50, max 500). `total` is counted before it, and
    /// the per-file histogram covers everything the limit hid.
    pub(crate) limit: Option<usize>,
    /// Cap on candidate files walked (default 2000, max 10000). Reaching it makes `total` a
    /// lower bound and sets `narrowing_comparable: false`.
    pub(crate) max_files: Option<usize>,
    /// Add a one-line `snippet` of source to every reference (default false). Decoration
    /// only: it is paid for out of whatever budget the answer leaves, so the references, the
    /// `total` and the per-file histogram are the same either way, and previews that did not
    /// fit are counted in `previews_omitted`.
    pub(crate) include_preview: Option<bool>,
    /// Output budget in tokens (~4 chars each), default 6000; a trimmed response says so in
    /// `freshness.completeness`.
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiagnosticsParams {
    /// catalog | schema | status | file | snippet | workspace.
    pub(crate) action: String,
    /// `file`: absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
    /// `snippet`: the host module whose context `code` is analysed in (optional).
    pub(crate) path: Option<String>,
    /// `file`/`snippet`: the source root `path` is spelled against, as carried by every
    /// `search` code hit. Omit for a path already spelled against the workspace; `""` names
    /// the configuration.
    pub(crate) root_id: Option<String>,
    /// `snippet`: BSL text to analyse — statements or whole methods — that is not a file.
    pub(crate) code: Option<String>,
    /// `snippet`: statements | module (default: module when `code` declares a method, a
    /// variable section or a directive, else statements — wrapped into a procedure).
    pub(crate) code_kind: Option<String>,
    /// `snippet`: server | client (default server) — picks the host when `path` is omitted,
    /// and the directive of the wrapper in a form module.
    pub(crate) environment: Option<String>,
    /// `snippet`: names `code` reads that the runner provides (e.g. `Результат`), so they
    /// are not reported as unresolved or unused.
    #[serde(default)]
    pub(crate) known_variables: Vec<String>,
    /// `catalog`: narrow to these codes. `file`/`snippet`: keep only these codes.
    #[serde(default)]
    pub(crate) codes: Vec<String>,
    /// `catalog`: ru | en (default ru) — title language.
    pub(crate) locale: Option<String>,
    /// `file`/`snippet`: inclusive severity floor error|warning|info|hint (default warning).
    pub(crate) min_severity: Option<String>,
    /// `file`: 0-based first line to include (optional).
    pub(crate) range_start: Option<usize>,
    /// `file`: 0-based last line to include (optional).
    pub(crate) range_end: Option<usize>,
    /// `file`/`snippet`: concise | detailed (default concise).
    pub(crate) detail: Option<String>,
    /// `file`/`snippet`: cap on returned findings (default 200).
    pub(crate) max_findings: Option<usize>,
    /// `workspace`: cap on files swept (default 1000).
    pub(crate) max_files: Option<usize>,
    /// `catalog`/`file`/`snippet`/`workspace`: output budget in tokens (~4 chars each), minimum 256;
    /// a truncated response carries `budget_exhausted: true` and a `budget_hint` on how to narrow it
    /// (tighten `codes`/`min_severity`/range or raise the budget). When omitted, no token
    /// budget applies — only the action's own count caps (`max_findings`/`max_files`).
    #[schemars(range(min = 256))]
    pub(crate) max_output_tokens: Option<usize>,
}

pub(crate) fn lite_diagnostics_input_schema(
) -> std::sync::Arc<serde_json::Map<String, serde_json::Value>> {
    let schema = rmcp::handler::server::common::schema_for_input::<DiagnosticsParams>()
        .unwrap_or_else(|e| panic!("Invalid input schema for `DiagnosticsParams`: {e}"));
    let mut object = schema.as_ref().clone();
    if let Some(properties) =
        object.get_mut("properties").and_then(serde_json::Value::as_object_mut)
    {
        properties.remove("max_files");
        properties.insert(
            "action".to_owned(),
            serde_json::json!({
                "description": "catalog | schema | status | file | snippet.",
                "type": "string",
                "enum": ["catalog", "schema", "status", "file", "snippet"]
            }),
        );
        if let Some(root_id) = properties.get_mut("root_id") {
            *root_id = serde_json::json!({
                "description": "The source root `path` is spelled against. Omit for a path already spelled against the workspace; \"\" names the configuration.",
                "type": ["string", "null"]
            });
        }
        if let Some(budget) = properties.get_mut("max_output_tokens") {
            if let Some(object) = budget.as_object_mut() {
                object.insert(
                    "description".to_owned(),
                    serde_json::Value::String(
                        "catalog/file/snippet: output budget in tokens (~4 chars each), minimum 256; a truncated response carries `budget_exhausted: true` and a `budget_hint` on how to narrow it (tighten `codes`/`min_severity`/range or raise the budget). When omitted, no token budget applies — only `max_findings`.".to_owned(),
                    ),
                );
            }
        }
    }
    object.insert("required".to_owned(), serde_json::json!(["action"]));
    object.insert(
        "allOf".to_owned(),
        serde_json::json!([
            {
                "if": {"properties": {"action": {"const": "file"}}, "required": ["action"]},
                "then": {"required": ["path"], "properties": {"path": {"type": "string"}}}
            },
            {
                "if": {"properties": {"action": {"const": "snippet"}}, "required": ["action"]},
                "then": {"required": ["code"], "properties": {"code": {"type": "string"}}}
            }
        ]),
    );
    std::sync::Arc::new(object)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourcePauseParams {
    /// status | pause | resume.
    pub(crate) action: String,
    /// `pause`: how long to stay away from the sources, in seconds (default 120, at most
    /// 1800). Calling `pause` again renews the deadline.
    pub(crate) seconds: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutlineParams {
    /// Absolute or workspace-relative `.bsl` path, or a path relative to `root_id`.
    pub(crate) path: String,
    /// The source root `path` is spelled against, as carried by every `search` code hit. Omit
    /// for a path already spelled against the workspace; `""` names the configuration. An
    /// extension repeats the configuration's layout, so the same relative path exists under
    /// several roots and the pair is what names one file.
    pub(crate) root_id: Option<String>,
    /// `full` (default) — every region and declaration; `regions` — the regions alone, for a
    /// module too big to read method by method.
    pub(crate) mode: Option<String>,
    /// Output budget in tokens (~4 chars each); an over-budget map stops partway through the
    /// file and the response carries `truncated: true` with a `budget_hint` (default 6000).
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ItsHelpParams {
    /// Natural-language question for the ITS expert help.
    pub(crate) question: String,
    /// Output budget in tokens (~4 chars each); a long answer is truncated at a line boundary
    /// with a continuation note (default 6000).
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DebugParams {
    /// attach | disconnect | set_breakpoint | remove_breakpoint | continue | step |
    /// wait_stop | stack_trace | locals | eval.
    pub(crate) action: String,
    /// `attach`: debugger host (required).
    pub(crate) host: Option<String>,
    /// `attach`: debugger port (default 1550).
    pub(crate) port: Option<u16>,
    /// `attach`: infobase name (required).
    pub(crate) infobase: Option<String>,
    /// `attach`: configuration source root (optional).
    pub(crate) config_root: Option<String>,
    /// `attach`: `[name, root]` pairs for loaded extensions (optional).
    #[serde(default)]
    pub(crate) extensions: Vec<[String; 2]>,
    /// `attach`: debug TARGET TYPES to attach, default `Client`, `ManagedClient`, `Server`,
    /// `ServerEmulation`, `HTTPService`; an empty or omitted list means that default (optional).
    #[serde(default)]
    pub(crate) auto_attach: Vec<String>,
    /// `set_breakpoint`/`remove_breakpoint`: target module id (required).
    pub(crate) module: Option<String>,
    /// `set_breakpoint`/`remove_breakpoint`: 1-based line (required).
    pub(crate) line: Option<u32>,
    /// `set_breakpoint`: conditional-breakpoint expression (optional).
    pub(crate) condition: Option<String>,
    /// `step`: `over`/`next`, `in`/`into`, or `out` (required).
    pub(crate) direction: Option<String>,
    /// `continue`/`step`: id of the halted target to act on, as `attach` or `wait_stop` print it
    /// (optional; default the target of the latest stop).
    pub(crate) target: Option<String>,
    /// `wait_stop`: max seconds to wait for a stop event (optional).
    pub(crate) timeout_secs: Option<u64>,
    /// `locals`/`eval`: stack frame to evaluate in — frame 0 is the current frame, and the
    /// numbering matches the printed stack (optional, default 0).
    pub(crate) stack_level: Option<u32>,
    /// `eval`: BSL expression to evaluate in the current stop (required).
    pub(crate) expression: Option<String>,
    /// Output budget in tokens (~4 chars each) for the state-reading actions `stack_trace`,
    /// `locals`, `wait_stop` and `eval`: a deep stack or a wide frame is truncated at a line
    /// boundary with a continuation note (default 6000).
    pub(crate) max_output_tokens: Option<usize>,
}

pub(crate) fn default_debug_port() -> u16 {
    1550
}

/// A name as the caller gave it, or `None` for a blank one: a client that fills every optional
/// field sends an empty string for what it does not ask. Taken for a name, it matches nothing and
/// the answer denies what does exist.
pub(crate) fn given_name(name: Option<&str>) -> Option<&str> {
    name.filter(|name| !name.trim().is_empty())
}

pub(crate) fn require<T>(val: Option<T>, field: &str, action: &str) -> Result<T, McpError> {
    val.ok_or_else(|| {
        McpError::invalid_params(format!("'{field}' is required for action '{action}'"), None)
    })
}
