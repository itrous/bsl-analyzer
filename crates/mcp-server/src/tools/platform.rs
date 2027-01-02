use crate::tools::response::{serialized_bytes, structured_with_text, truncate_text_to_budget};
use bsl_platform::PlatformDataInner;
use rmcp::model::CallToolResult;
use rmcp::ErrorData as McpError;
use rustc_hash::{FxHashMap, FxHashSet};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt::Write;
use std::sync::{Arc, Mutex, OnceLock};

mod constructor;
mod listing_text;
mod type_text;

use constructor::{
    callable_from_constructor, constructor_card, constructor_name, constructor_signature,
    constructor_title,
};
use type_text::format_type_info;

pub const REFERENCE_DOCUMENT_SCHEMA_VERSION: u32 = 1;

/// A large platform type unfolds its constructors, methods and properties in full, so the
/// card goes out through the output budget. The note points at the cheaper follow-up: one
/// member's card via `type_name` instead of the whole type.
const BUDGET_NOTE: &str = "\n-- карточка усечена под max_output_tokens; повысьте бюджет или \
                           запросите один метод: name=\"ИмяМетода\", type_name=\"ИмяТипа\" --\n";

const PROPERTY_BUDGET_NOTE: &str = "\n-- карточка усечена под max_output_tokens; повысьте бюджет \
                                    или запросите одно свойство: name=\"ИмяСвойства\", \
                                    type_name=\"ИмяТипа\" --\n";

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, JsonSchema, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlatformReferenceKind {
    Type,
    Method,
    Property,
    Constructor,
    GlobalFunction,
}

impl PlatformReferenceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Method => "method",
            Self::Property => "property",
            Self::Constructor => "constructor",
            Self::GlobalFunction => "global_function",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, JsonSchema, Serialize)]
pub(crate) struct PlatformReference {
    pub(crate) reference_id: String,
    pub(crate) kind: PlatformReferenceKind,
    pub(crate) owner: String,
    pub(crate) name: String,
    pub(crate) english_name: Option<String>,
    pub(crate) description: Option<String>,
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct ListPlatformResponse {
    action: ListPlatformAction,
    schema_version: ListPlatformSchemaVersion,
    items: Vec<PlatformReference>,
    shown: usize,
    total: usize,
    budget_exhausted: bool,
    budget_hint: Option<String>,
}

#[derive(JsonSchema, Serialize)]
enum ListPlatformAction {
    #[serde(rename = "list_platform")]
    ListPlatform,
}

#[derive(JsonSchema, Serialize)]
enum ListPlatformSchemaVersion {
    #[serde(rename = "1")]
    V1,
}

pub(crate) fn list_platform(
    platform: &'static PlatformDataInner,
    kind: Option<PlatformReferenceKind>,
    name: Option<&str>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let needle = name.map(str::to_lowercase);
    let entries: Vec<&CatalogEntry> = platform_catalog(platform)
        .entries
        .iter()
        .filter(|entry| kind.is_none_or(|kind| entry.reference.kind == kind))
        .filter(|entry| {
            needle.as_deref().is_none_or(|needle| {
                entry.search_names.iter().any(|candidate| candidate.contains(needle))
            })
        })
        .collect();
    let shown = shown_within_budget(&entries, max_output_tokens.saturating_mul(4))?;
    let shown_entries = &entries[..shown];
    list_platform_response(
        shown_entries.iter().map(|entry| entry.reference.clone()).collect(),
        shown,
        entries.len(),
        shown_entries.iter().map(|entry| entry.line.as_str()).collect::<Vec<_>>().join("\n"),
    )
}

fn list_platform_response(
    items: Vec<PlatformReference>,
    shown: usize,
    total: usize,
    text: String,
) -> Result<CallToolResult, McpError> {
    let exhausted = shown < total;
    let body = serde_json::to_value(ListPlatformResponse {
        action: ListPlatformAction::ListPlatform,
        schema_version: ListPlatformSchemaVersion::V1,
        items,
        shown,
        total,
        budget_exhausted: exhausted,
        budget_hint: exhausted.then(|| "narrow kind/name or increase max_output_tokens".to_owned()),
    })
    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    Ok(structured_with_text(listing_text::listing_text(text, shown, total), body))
}

/// How many leading `entries` the answer shows within `ceiling` serialized bytes: all of them
/// when they fit, otherwise the longest prefix that fits next to the exhausted-budget hint, or
/// none. The answer's size is its envelope with empty `items` and no lines, plus every shown item
/// and escaped text line, plus a comma between items and an escaped `\n` after every line but the
/// answer's last; JSON escaping is per character, so the sum is the serialized length exactly and
/// no candidate is built.
fn shown_within_budget(entries: &[&CatalogEntry], ceiling: usize) -> Result<usize, McpError> {
    let total = entries.len();
    let envelope = |shown| {
        list_platform_response(Vec::new(), shown, total, String::new())
            .map(|empty| serialized_bytes(&empty))
    };
    let parts = |entry: &CatalogEntry| entry.item_bytes + entry.line_bytes;

    let complete = envelope(total)?
        + entries.iter().copied().map(parts).sum::<usize>()
        + 3 * total.saturating_sub(1);
    if complete <= ceiling {
        return Ok(total);
    }
    let exhausted = envelope(0)?;
    let mut shown = 0;
    let mut items = 0;
    for (index, entry) in entries[..total.saturating_sub(1)].iter().enumerate() {
        // The cut list's last line is the note, which repeats the count of shown items.
        items += parts(entry) + if index == 0 { 2 } else { 3 };
        if exhausted + 2 * (decimal_len(index + 1) - 1) + items > ceiling {
            break;
        }
        shown = index + 1;
    }
    Ok(shown)
}

fn decimal_len(value: usize) -> usize {
    value.checked_ilog10().map_or(1, |exponent| exponent as usize + 1)
}

/// The platform catalog as `list_platform` and `reference_id` lookups see it. The platform
/// snapshot is fixed for the process, so every reference is derived once.
struct PlatformCatalog {
    /// Every reference in the listing's order.
    entries: Vec<CatalogEntry>,
    by_reference_id: FxHashMap<String, CatalogTarget>,
}

struct CatalogEntry {
    reference: PlatformReference,
    line: String,
    /// Lowercased decoded names plus raw corpus forms when HTML entities were decoded.
    search_names: Vec<String>,
    /// Serialized length of `reference` as an item of the answer.
    item_bytes: usize,
    /// Length of `line` inside the answer's escaped text, without quotes.
    line_bytes: usize,
}

impl CatalogEntry {
    fn new(reference: PlatformReference, mut raw_lower: Vec<String>) -> Self {
        let line = if reference.owner.is_empty() {
            format!("{}: {} [{}]", reference.kind.as_str(), reference.name, reference.reference_id)
        } else {
            format!(
                "{}: {}.{} [{}]",
                reference.kind.as_str(),
                reference.owner,
                reference.name,
                reference.reference_id
            )
        };
        raw_lower.push(reference.name.to_lowercase());
        if let Some(english) = reference.english_name.as_deref() {
            raw_lower.push(english.to_lowercase());
        }
        Self {
            search_names: raw_lower,
            item_bytes: serialized_bytes(&reference),
            line_bytes: serialized_bytes(&line) - 2,
            line,
            reference,
        }
    }
}

/// A catalog item as an index into its `PlatformDataInner::all_*()` collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogTarget {
    Type(usize),
    Method(usize),
    Property(usize),
    Constructor(usize),
    GlobalFunction(usize),
}

struct PlatformCache<T: 'static> {
    primary: OnceLock<(usize, &'static T)>,
    extra: OnceLock<Mutex<FxHashMap<usize, &'static T>>>,
}

impl<T: 'static> PlatformCache<T> {
    const fn new() -> Self {
        Self { primary: OnceLock::new(), extra: OnceLock::new() }
    }

    fn get_or_init(
        &self,
        platform: &'static PlatformDataInner,
        build: impl Fn(&'static PlatformDataInner) -> T,
    ) -> &'static T {
        let key = platform as *const PlatformDataInner as usize;
        let &(primary_key, primary) =
            self.primary.get_or_init(|| (key, Box::leak(Box::new(build(platform)))));
        if primary_key == key {
            return primary;
        }
        let mut map =
            self.extra.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        let &mut cached = map.entry(key).or_insert_with(|| Box::leak(Box::new(build(platform))));
        cached
    }
}

static PLATFORM_CATALOG: PlatformCache<PlatformCatalog> = PlatformCache::new();

fn platform_catalog(platform: &'static PlatformDataInner) -> &'static PlatformCatalog {
    PLATFORM_CATALOG.get_or_init(platform, |platform| {
        let mut targets = Vec::with_capacity(
            platform.all_types().len()
                + platform.all_methods().len()
                + platform.all_properties().len()
                + platform.all_constructors().len()
                + platform.all_global_functions().len(),
        );
        let mut push = |reference, target, name: &str, english: &str| {
            let raw = [name, english]
                .into_iter()
                .filter(|s| s.contains('&'))
                .map(str::to_lowercase)
                .collect();
            targets.push((reference, target, raw));
        };
        for (i, item) in platform.all_types().iter().enumerate() {
            push(reference_for_type(item), CatalogTarget::Type(i), &item.name, &item.english_name);
        }
        for (i, item) in platform.all_methods().iter().enumerate() {
            let reference = reference_for_method(platform, item);
            push(reference, CatalogTarget::Method(i), &item.name, &item.english_name);
        }
        for (i, item) in platform.all_properties().iter().enumerate() {
            let reference = reference_for_property(platform, item);
            push(reference, CatalogTarget::Property(i), &item.name, &item.english_name);
        }
        for (i, item) in platform.all_constructors().iter().enumerate() {
            let reference = reference_for_constructor(platform, item);
            push(reference, CatalogTarget::Constructor(i), &constructor_name(item), "");
        }
        for (i, item) in platform.all_global_functions().iter().enumerate() {
            let reference = reference_for_global_function(platform, item);
            push(reference, CatalogTarget::GlobalFunction(i), &item.name, &item.english_name);
        }

        let by_reference_id = index_reference_ids(
            targets.iter().map(|(reference, target, _)| (reference.reference_id.clone(), *target)),
        );
        targets.sort_by_cached_key(|(item, _, _)| {
            (
                item.kind,
                item.owner.to_lowercase(),
                item.name.to_lowercase(),
                item.reference_id.clone(),
            )
        });
        PlatformCatalog {
            entries: targets
                .into_iter()
                .map(|(reference, _, raw_lower)| CatalogEntry::new(reference, raw_lower))
                .collect(),
            by_reference_id,
        }
    })
}

/// The first target of every `reference_id`, in iteration order — the item a linear scan of the
/// catalog would find.
fn index_reference_ids(
    targets: impl IntoIterator<Item = (String, CatalogTarget)>,
) -> FxHashMap<String, CatalogTarget> {
    let mut index = FxHashMap::default();
    for (reference_id, target) in targets {
        index.entry(reference_id).or_insert(target);
    }
    index
}

pub(crate) fn platform_reference_for_document(
    platform: &'static PlatformDataInner,
    kind: &str,
    title: &str,
) -> Option<PlatformReference> {
    fn unique_match<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
        let item = matches.next()?;
        matches.next().is_none().then_some(item)
    }

    match kind {
        "type" => unique_match(
            platform
                .all_types()
                .iter()
                .filter(|item| title == format!("{} / {}", item.name, item.english_name)),
        )
        .map(reference_for_type),
        "method" => unique_match(platform.all_methods().iter().filter(|item| {
            title
                == format!(
                    "{}.{} / {}.{}",
                    item.type_name, item.name, item.type_name, item.english_name
                )
        }))
        .map(|item| reference_for_method(platform, item)),
        "property" => unique_match(platform.all_properties().iter().filter(|item| {
            title
                == format!(
                    "{}.{} / {}.{}",
                    item.type_name, item.name, item.type_name, item.english_name
                )
        }))
        .map(|item| reference_for_property(platform, item)),
        "constructor" => unique_match(
            platform.all_constructors().iter().filter(|item| title == constructor_title(item)),
        )
        .map(|item| reference_for_constructor(platform, item)),
        "global_function" => unique_match(
            platform
                .all_global_functions()
                .iter()
                .filter(|item| title == format!("{} / {}", item.name, item.english_name)),
        )
        .map(|item| reference_for_global_function(platform, item)),
        _ => None,
    }
}

/// Reference documents of `platform`, which need not be the process snapshot.
pub fn build_reference_documents_from(platform: &PlatformDataInner) -> Vec<bsl_search::Document> {
    let mut documents = Vec::new();

    for item in platform.all_types() {
        let lookup = type_lookup_name(platform, &item.name, &item.english_name);
        let names = |values: Vec<String>| values.join(", ");
        documents.push(bsl_search::Document {
            title: format!("{} / {}", item.name, item.english_name),
            body: format!(
                "Тип: {} / {}\nМетоды: {}\nСвойства: {}\nКонструкторы: {}",
                item.name,
                item.english_name,
                names(
                    platform
                        .get_type_methods(lookup)
                        .iter()
                        .map(|value| format!("{} / {}", value.name, value.english_name))
                        .collect(),
                ),
                names(
                    properties_of_type(platform, item, lookup)
                        .iter()
                        .map(|value| format!("{} / {}", value.name, value.english_name))
                        .collect(),
                ),
                names(
                    platform
                        .get_constructors(lookup)
                        .iter()
                        .map(|value| constructor_name(value))
                        .collect(),
                ),
            ),
            kind: "type".to_owned(),
        });
    }
    for item in platform.all_methods() {
        documents.push(callable_document(
            "method",
            format!("{}.{} / {}.{}", item.type_name, item.name, item.type_name, item.english_name),
            format!("Тип: {}\nМетод: {} / {}\n", item.type_name, item.name, item.english_name),
            item.return_type.as_deref(),
            platform.get_method_docs(item.id).as_ref(),
        ));
    }
    for item in platform.all_properties() {
        let docs = platform.get_property_docs(item.id);
        let mut body = format!(
            "Тип: {}\nСвойство: {} / {}\nТип значения: {}\nТолько чтение: {}\n",
            item.type_name,
            item.name,
            item.english_name,
            item.property_types.join(", "),
            item.is_readonly,
        );
        if let Some(docs) = docs {
            if !docs.description.is_empty() {
                let _ = writeln!(body, "Описание: {}", docs.description);
            }
        }
        documents.push(bsl_search::Document {
            title: format!(
                "{}.{} / {}.{}",
                item.type_name, item.name, item.type_name, item.english_name
            ),
            body,
            kind: "property".to_owned(),
        });
    }
    for item in platform.all_constructors() {
        let docs = platform.get_constructor_docs(item.id);
        let mut body =
            format!("Тип: {}\nКонструктор: {}\n", item.type_name, constructor_name(item));
        if let Some(docs) = docs {
            append_documentation(
                &mut body,
                &docs.syntax,
                &docs.description,
                &docs.params,
                &docs.examples,
            );
        }
        documents.push(bsl_search::Document {
            title: constructor_title(item),
            body,
            kind: "constructor".to_owned(),
        });
    }
    for item in platform.all_global_functions() {
        documents.push(callable_document(
            "global_function",
            format!("{} / {}", item.name, item.english_name),
            format!("Глобальная функция: {} / {}\n", item.name, item.english_name),
            item.return_type.as_deref(),
            platform.get_global_function_docs(item.id).as_ref(),
        ));
    }
    documents.sort_by(|left, right| {
        (&left.kind, &left.title, &left.body).cmp(&(&right.kind, &right.title, &right.body))
    });
    documents
}

pub fn reference_documents_fingerprint(documents: &[bsl_search::Document]) -> String {
    let mut canonical: Vec<_> = documents
        .iter()
        .map(|item| json!({"kind": item.kind, "title": item.title, "body": item.body}))
        .collect();
    canonical.sort_by(|left, right| {
        serde_json::to_string(left)
            .expect("reference document serializes")
            .cmp(&serde_json::to_string(right).expect("reference document serializes"))
    });
    blake3::hash(
        serde_json::to_vec(&(REFERENCE_DOCUMENT_SCHEMA_VERSION, canonical))
            .expect("reference corpus serializes")
            .as_slice(),
    )
    .to_hex()
    .to_string()
}

fn callable_document(
    kind: &str,
    title: String,
    mut body: String,
    return_type: Option<&str>,
    docs: Option<&bsl_platform::MethodDocs>,
) -> bsl_search::Document {
    if let Some(return_type) = return_type {
        let _ = writeln!(body, "Возвращает: {return_type}");
    }
    if let Some(docs) = docs {
        append_documentation(
            &mut body,
            &docs.syntax,
            &docs.description,
            &docs.params,
            &docs.examples,
        );
    }
    bsl_search::Document { title, body, kind: kind.to_owned() }
}

fn append_documentation(
    body: &mut String,
    syntax: &str,
    description: &str,
    params: &[bsl_platform::ParamDocs],
    examples: &[bsl_platform::CodeExample],
) {
    if !syntax.is_empty() {
        let _ = writeln!(body, "Синтаксис: {syntax}");
    }
    if !description.is_empty() {
        let _ = writeln!(body, "Описание: {description}");
    }
    for param in params {
        let _ = writeln!(body, "Параметр {}: {}", param.name, param.description);
    }
    for example in examples {
        let _ = writeln!(body, "Пример: {}", example.code);
    }
}

fn reference_for_type(item: &bsl_platform::PlatformType) -> PlatformReference {
    let english_name = non_empty(item.english_name.as_str());
    reference(
        PlatformReferenceKind::Type,
        String::new(),
        item.name.as_str(),
        english_name.clone(),
        None,
        json!(["type", item.name.as_str(), english_name, item.xdto_name.as_deref()]),
    )
}

fn reference_for_method(
    platform: &'static PlatformDataInner,
    item: &bsl_platform::PlatformMethod,
) -> PlatformReference {
    let (owner, owner_identity) = owner_identity(platform, item.type_name.as_str());
    let english_name = non_empty(item.english_name.as_str());
    let signature = callable_identity(
        item.return_type.as_deref(),
        &item.parameters,
        item.variants
            .iter()
            .map(|variant| (variant.variant_name.as_deref(), variant.parameters.as_slice())),
    );
    reference(
        PlatformReferenceKind::Method,
        owner,
        item.name.as_str(),
        english_name.clone(),
        platform.get_method_docs(item.id).and_then(|docs| non_empty(&docs.description)),
        json!(["method", owner_identity, item.name.as_str(), english_name, signature]),
    )
}

fn reference_for_property(
    platform: &'static PlatformDataInner,
    item: &bsl_platform::PlatformProperty,
) -> PlatformReference {
    let (owner, owner_identity) = owner_identity(platform, item.type_name.as_str());
    let english_name = non_empty(item.english_name.as_str());
    reference(
        PlatformReferenceKind::Property,
        owner,
        item.name.as_str(),
        english_name.clone(),
        platform.get_property_docs(item.id).and_then(|docs| non_empty(&docs.description)),
        json!([
            "property",
            owner_identity,
            item.name.as_str(),
            english_name,
            item.property_types.iter().map(|value| value.as_str()).collect::<Vec<_>>(),
            item.is_readonly
        ]),
    )
}

fn reference_for_constructor(
    platform: &'static PlatformDataInner,
    item: &bsl_platform::PlatformConstructor,
) -> PlatformReference {
    let (owner, owner_identity) = owner_identity(platform, item.type_name.as_str());
    let (name, signature) = (constructor_name(item), constructor_signature(item));
    reference(
        PlatformReferenceKind::Constructor,
        owner,
        &name,
        None,
        platform.get_constructor_docs(item.id).and_then(|docs| non_empty(&docs.description)),
        json!(["constructor", owner_identity, name, signature]),
    )
}

fn reference_for_global_function(
    platform: &PlatformDataInner,
    item: &bsl_platform::GlobalFunction,
) -> PlatformReference {
    let english_name = non_empty(item.english_name.as_str());
    let signature = callable_identity(
        item.return_type.as_deref(),
        &item.parameters,
        item.variants
            .iter()
            .map(|variant| (variant.variant_name.as_deref(), variant.parameters.as_slice())),
    );
    reference(
        PlatformReferenceKind::GlobalFunction,
        String::new(),
        item.name.as_str(),
        english_name.clone(),
        platform.get_global_function_docs(item.id).and_then(|docs| non_empty(&docs.description)),
        json!(["global_function", item.name.as_str(), english_name, signature]),
    )
}

/// The id is built from the names as the catalog keeps them, so ids handed out earlier still open;
/// only what a reader sees is decoded.
fn reference(
    kind: PlatformReferenceKind,
    owner: String,
    name: &str,
    english_name: Option<String>,
    description: Option<String>,
    identity: Value,
) -> PlatformReference {
    let digest =
        blake3::hash(serde_json::to_string(&identity).expect("identity serializes").as_bytes());
    PlatformReference {
        reference_id: format!(
            "{}:{}:{}~{}",
            kind.as_str(),
            percent_encode(&owner),
            percent_encode(name),
            digest.to_hex()
        ),
        kind,
        owner: display_type_name(&owner),
        name: display_type_name(name),
        english_name: english_name.as_deref().map(display_type_name),
        description,
    }
}

/// Owner types by exact English name and by exact name; on a clash the first type in catalog
/// order wins, as a linear scan of `all_types()` would.
struct OwnerIndex {
    by_english: FxHashMap<&'static str, usize>,
    by_name: FxHashMap<&'static str, usize>,
}

static OWNER_INDEX: PlatformCache<OwnerIndex> = PlatformCache::new();

fn owner_index(platform: &'static PlatformDataInner) -> &'static OwnerIndex {
    OWNER_INDEX.get_or_init(platform, |platform| {
        let types = platform.all_types();
        let mut index = OwnerIndex {
            by_english: FxHashMap::with_capacity_and_hasher(types.len(), Default::default()),
            by_name: FxHashMap::with_capacity_and_hasher(types.len(), Default::default()),
        };
        for (position, item) in types.iter().enumerate() {
            index.by_english.entry(item.english_name.as_str()).or_insert(position);
            index.by_name.entry(item.name.as_str()).or_insert(position);
        }
        index
    })
}

fn owner_identity(platform: &'static PlatformDataInner, owner: &str) -> (String, Value) {
    let index = owner_index(platform);
    let owner_type = index
        .by_english
        .get(owner)
        .or_else(|| index.by_name.get(owner))
        .map(|&position| &platform.all_types()[position]);
    match owner_type {
        Some(item) => (
            item.name.to_string(),
            json!([
                item.name.as_str(),
                non_empty(item.english_name.as_str()),
                item.xdto_name.as_deref()
            ]),
        ),
        None => (owner.to_owned(), json!([owner, null, null])),
    }
}

fn callable_identity<'a>(
    return_type: Option<&str>,
    parameters: &[bsl_platform::MethodParam],
    variants: impl Iterator<Item = (Option<&'a str>, &'a [bsl_platform::MethodParam])>,
) -> String {
    let mut identity = format!("({})", parameter_identity(parameters));
    for (name, parameters) in variants {
        let _ =
            write!(identity, "|{}({})", name.unwrap_or_default(), parameter_identity(parameters));
    }
    if let Some(return_type) = return_type {
        let _ = write!(identity, "->{return_type}");
    }
    identity
}

fn parameter_identity(parameters: &[bsl_platform::MethodParam]) -> String {
    parameters
        .iter()
        .map(|parameter| {
            format!(
                "{}:{}:{}:{}",
                parameter.name,
                parameter.param_type.as_deref().unwrap_or_default(),
                parameter.is_optional,
                parameter.is_variadic
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[derive(JsonSchema, Serialize)]
#[serde(untagged)]
#[allow(
    clippy::large_enum_variant,
    reason = "boxing the flattened card changes the published Schemars union shape"
)]
enum SyntaxHelpResponse {
    Card {
        schema_version: SyntaxHelpSchemaVersion,
        #[serde(flatten)]
        item: SyntaxHelpItem,
        text_truncated: bool,
        budget_exhausted: bool,
    },
    NotFound {
        schema_version: SyntaxHelpSchemaVersion,
        status: SyntaxHelpNotFoundStatus,
        unresolved: SyntaxHelpUnresolved,
        reference_id: Option<String>,
        name: Option<String>,
        type_name: Option<String>,
        budget_exhausted: bool,
    },
    BudgetExhausted {
        schema_version: SyntaxHelpSchemaVersion,
        status: SyntaxHelpBudgetStatus,
        budget_exhausted: bool,
        budget_hint: String,
    },
}

#[derive(JsonSchema, Serialize)]
enum SyntaxHelpSchemaVersion {
    #[serde(rename = "3")]
    V3,
}

/// The request parameter that names nothing: `name` means that `type_name`, if given, is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum SyntaxHelpUnresolved {
    ReferenceId,
    Name,
    TypeName,
}

#[derive(JsonSchema, Serialize)]
enum SyntaxHelpNotFoundStatus {
    #[serde(rename = "not_found")]
    NotFound,
}

#[derive(JsonSchema, Serialize)]
enum SyntaxHelpBudgetStatus {
    #[serde(rename = "budget_exhausted")]
    BudgetExhausted,
}

pub(crate) fn syntax_help_output_schema() -> Arc<serde_json::Map<String, Value>> {
    let generated = rmcp::handler::server::tool::schema_for_type::<SyntaxHelpResponse>();
    let mut schema = generated.as_ref().clone();
    let flattened = (|| {
        let Value::Array(mut responses) = schema.remove("anyOf")? else { return None };
        let card = responses.first()?.as_object()?;
        let common_properties = card.get("properties")?.as_object()?.clone();
        let common_required = card.get("required")?.as_array()?.clone();
        let item_branches = card.get("oneOf")?.as_array()?;
        let mut one_of = Vec::with_capacity(item_branches.len() + responses.len() - 1);
        for item in item_branches {
            let mut item = item.clone();
            let item_object = item.as_object_mut()?;
            item_object.get_mut("properties")?.as_object_mut()?.extend(common_properties.clone());
            let required = item_object.get_mut("required")?.as_array_mut()?;
            for key in &common_required {
                if !required.contains(key) {
                    required.push(key.clone());
                }
            }
            one_of.push(item);
        }
        one_of.extend(responses.drain(1..));
        schema.insert("oneOf".into(), Value::Array(one_of));
        Some(schema)
    })();
    let mut schema = flattened.unwrap_or_else(|| generated.as_ref().clone());
    crate::contract::ensure_object_root(&mut schema);
    Arc::new(schema)
}

#[derive(JsonSchema, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SyntaxHelpItem {
    Type {
        name: String,
        english_name: String,
        min_version: Option<String>,
        contexts: Vec<SyntaxContext>,
        iterable_element_types: Vec<String>,
        xdto_name: Option<String>,
        constructors: Vec<SyntaxCallable>,
        methods: Vec<SyntaxMethodSummary>,
        properties: Vec<SyntaxPropertySummary>,
    },
    Method {
        matches: Vec<SyntaxCallable>,
    },
    Constructor {
        constructor: SyntaxCallable,
    },
    GlobalFunction {
        function: SyntaxCallable,
    },
    Keyword {
        name: String,
        english_name: String,
        syntax: String,
        description: String,
        parameters: Vec<SyntaxDocParameter>,
        min_version: Option<String>,
    },
    Property {
        name: String,
        english_name: String,
        owner_type: Option<String>,
        property_types: Vec<String>,
        read_only: bool,
        min_version: Option<String>,
        contexts: Vec<SyntaxContext>,
        description: Option<String>,
        notes: Option<String>,
        see_also: Vec<String>,
    },
}

#[derive(JsonSchema, Serialize)]
struct SyntaxCallable {
    name: String,
    english_name: Option<String>,
    owner_type: Option<String>,
    variant_name: Option<String>,
    return_type: Option<String>,
    parameters: Vec<SyntaxParameter>,
    variants: Vec<SyntaxVariant>,
    min_version: Option<String>,
    contexts: Vec<SyntaxContext>,
    documentation: Option<SyntaxDocumentation>,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxMethodSummary {
    name: String,
    english_name: String,
    return_type: Option<String>,
    min_version: Option<String>,
    contexts: Vec<SyntaxContext>,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxPropertySummary {
    name: String,
    english_name: String,
    property_types: Vec<String>,
    read_only: bool,
    min_version: Option<String>,
    contexts: Vec<SyntaxContext>,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxVariant {
    name: Option<String>,
    parameters: Vec<SyntaxParameter>,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxParameter {
    name: String,
    parameter_type: Option<String>,
    optional: bool,
    variadic: bool,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxDocumentation {
    syntax: String,
    description: String,
    parameters: Vec<SyntaxDocParameter>,
    examples: Vec<SyntaxExample>,
    notes: Option<String>,
    see_also: Vec<String>,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxDocParameter {
    name: String,
    description: String,
    default_value: Option<String>,
}

#[derive(JsonSchema, Serialize)]
struct SyntaxExample {
    code: String,
    description: Option<String>,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum SyntaxContext {
    ThickClient,
    ThinClient,
    WebClient,
    Server,
    MobileClient,
    ExternalConnection,
}

pub fn bsl_syntax_help(
    platform: &'static PlatformDataInner,
    name: &str,
    type_name: Option<&str>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    match syntax_help_card(platform, name, type_name) {
        Ok((text, item)) => syntax_help_result(platform, text, item, max_output_tokens),
        Err(unresolved) => {
            syntax_help_not_found(unresolved, None, Some(name), type_name, max_output_tokens)
        }
    }
}

pub(crate) fn bsl_syntax_help_by_reference_id(
    platform: &'static PlatformDataInner,
    reference_id: &str,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let card =
        platform_catalog(platform).by_reference_id.get(reference_id).map(|target| match *target {
            CatalogTarget::Type(index) => type_card(platform, &platform.all_types()[index]),
            CatalogTarget::Method(index) => method_card(platform, &platform.all_methods()[index]),
            CatalogTarget::Property(index) => {
                property_card(platform, &platform.all_properties()[index])
            }
            CatalogTarget::Constructor(index) => {
                constructor_card(platform, &platform.all_constructors()[index])
            }
            CatalogTarget::GlobalFunction(index) => {
                let item = &platform.all_global_functions()[index];
                (
                    format_global_function(platform, item),
                    SyntaxHelpItem::GlobalFunction {
                        function: callable_from_global_function(platform, item),
                    },
                )
            }
        });
    match card {
        Some((text, item)) => syntax_help_result(platform, text, item, max_output_tokens),
        None => syntax_help_not_found(
            SyntaxHelpUnresolved::ReferenceId,
            Some(reference_id),
            None,
            None,
            max_output_tokens,
        ),
    }
}

fn syntax_help_result(
    platform: &PlatformDataInner,
    mut text: String,
    item: SyntaxHelpItem,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let refusal = CardRefusal::new(platform, &item);
    let budget_note = match &item {
        SyntaxHelpItem::Type { methods, properties, .. }
            if methods.is_empty() && !properties.is_empty() =>
        {
            PROPERTY_BUDGET_NOTE
        }
        _ => BUDGET_NOTE,
    };
    let mut body = serde_json::to_value(SyntaxHelpResponse::Card {
        schema_version: SyntaxHelpSchemaVersion::V3,
        item,
        text_truncated: false,
        budget_exhausted: false,
    })
    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    // The Markdown is served first, but not out of the card identity's pocket: charging it the
    // whole ceiling leaves nothing for the kind and the names, and the pair then trips the
    // over-ceiling check below — an answer with a truncated rendering and a naming card becomes
    // an empty envelope. What the identity needs is reserved before the text is cut.
    let text_budget = max_output_tokens.saturating_sub(identity_bytes(&body).div_ceil(4));
    let text_truncated = truncate_text_to_budget(&mut text, text_budget, budget_note);
    body["text_truncated"] = json!(text_truncated);
    let budget_exhausted = fit_card_to_budget(&mut body, max_output_tokens, text.len());
    body["budget_exhausted"] = json!(budget_exhausted);
    let ceiling = max_output_tokens.saturating_mul(4);
    if text.len() + serialized_bytes(&body) > ceiling {
        body = serde_json::to_value(SyntaxHelpResponse::BudgetExhausted {
            schema_version: SyntaxHelpSchemaVersion::V3,
            status: SyntaxHelpBudgetStatus::BudgetExhausted,
            budget_exhausted: true,
            budget_hint: "increase max_output_tokens or request one exact reference_id".to_owned(),
        })
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        text = refusal.text(ceiling.saturating_sub(serialized_bytes(&body)));
    }
    Ok(structured_with_text(text, body))
}

/// What the text says when the card does not fit the budget. An empty text reads as
/// "there is no such help", so it names what was found and the call that fits.
struct CardRefusal {
    message: String,
    /// A shorter refusal that still names the entity when `message` does not fit.
    short_message: Option<String>,
    /// The types whose cards were asked for at once, by the names `type_name` accepts.
    owners: Vec<String>,
}

impl CardRefusal {
    /// The one text that ignores the budget: when neither the full nor the short refusal fits,
    /// there is nothing shorter to say.
    const FLOOR: &str = "Повысьте max_output_tokens";

    fn new(platform: &PlatformDataInner, item: &SyntaxHelpItem) -> Self {
        const RAISE: &str = "не помещается в max_output_tokens. Повысьте бюджет";
        let whole = |title: String| Self {
            message: format!("Карточка {title} {RAISE}.\n"),
            short_message: None,
            owners: Vec::new(),
        };
        match item {
            SyntaxHelpItem::Method { matches } => match matches.as_slice() {
                [method] => whole(callable_title(method)),
                methods => {
                    let Some(name) = shared_name(methods) else {
                        return whole(methods.first().map(callable_title).unwrap_or_default());
                    };
                    let mut seen = FxHashSet::default();
                    let mut owners = Vec::new();
                    for method in methods {
                        if let Some(owner) = owner_lookup_name(platform, method, name) {
                            if seen.insert(owner.clone()) {
                                owners.push(owner);
                            }
                        }
                    }
                    if owners.len() <= 1 {
                        return whole(
                            methods.first().map(callable_title).unwrap_or_else(|| name.to_owned()),
                        );
                    }
                    Self {
                        message: format!(
                            "Метод {name} найден у нескольких типов ({}), в бюджет не помещается. \
                             Уточните: name=\"{name}\", type_name=\"ИмяТипа\".\n",
                            owners.len()
                        ),
                        short_message: Some(format!("Метод {name} {RAISE}.\n")),
                        owners,
                    }
                }
            },
            SyntaxHelpItem::Type { name, english_name, methods, .. } => {
                let lookup = display_type_name(type_lookup_name(platform, name, english_name));
                if methods.is_empty() {
                    return whole(lookup);
                }
                Self {
                    message: format!(
                        "Карточка {lookup} {RAISE} или запросите один метод: name=\"ИмяМетода\", \
                         type_name=\"{lookup}\".\n"
                    ),
                    short_message: Some(format!("Карточка {lookup} {RAISE}.\n")),
                    owners: Vec::new(),
                }
            }
            SyntaxHelpItem::Constructor { constructor } => {
                let created = constructor.owner_type.as_deref().unwrap_or_default();
                whole(format!("конструктора {}", display_type_name(created)))
            }
            SyntaxHelpItem::GlobalFunction { function } => whole(callable_title(function)),
            SyntaxHelpItem::Keyword { name, .. } => whole(name.clone()),
            SyntaxHelpItem::Property { name, owner_type, .. } => {
                whole(member_title(owner_type.as_deref(), name))
            }
        }
    }

    fn text(&self, budget_bytes: usize) -> String {
        if self.message.len() > budget_bytes {
            return self
                .short_message
                .as_deref()
                .filter(|short| short.len() <= budget_bytes)
                .unwrap_or(Self::FLOOR)
                .to_owned();
        }
        let mut text = self.message.clone();
        let listing = self.owners.iter().fold(String::new(), |mut listing, owner| {
            let _ = writeln!(listing, "- {owner}");
            listing
        });
        if text.len() + listing.len() <= budget_bytes {
            text.push_str(&listing);
            return text;
        }
        let total = self.owners.len();
        let mut shown = 0;
        let mut fitting = None;
        for owner in &self.owners {
            let _ = writeln!(text, "- {owner}");
            shown += 1;
            let note = format!("-- показаны типы: {shown} из {total}; повысьте бюджет --\n");
            if text.len() + note.len() > budget_bytes {
                break;
            }
            fitting = Some((text.len(), note));
        }
        match fitting {
            Some((end, note)) => {
                text.truncate(end);
                text.push_str(&note);
                text
            }
            None => self.message.clone(),
        }
    }
}

/// The name that opens every one of the methods found together, matching the
/// case-insensitive RU/EN lookup rule of `syntax_help_card` (`Get` is `Получить`
/// on most types and `Выбрать` on a few).
fn shared_name(methods: &[SyntaxCallable]) -> Option<&str> {
    let first = methods.first()?;
    let matches_all = |candidate: &str| {
        let folded = candidate.to_lowercase();
        methods.iter().all(|method| {
            method.name.to_lowercase() == folded
                || method
                    .english_name
                    .as_deref()
                    .is_some_and(|english| english.to_lowercase() == folded)
        })
    };
    if matches_all(&first.name) {
        return Some(&first.name);
    }
    first.english_name.as_deref().filter(|english| matches_all(english))
}

fn callable_title(callable: &SyntaxCallable) -> String {
    member_title(callable.owner_type.as_deref(), &callable.name)
}

fn member_title(owner: Option<&str>, name: &str) -> String {
    owner.map_or_else(|| name.to_owned(), |owner| format!("{owner}.{name}"))
}

/// The owner by its Russian name where the catalog has one: the catalog keys methods by the
/// English name, while the code the answer is for is mostly written in Russian.
fn owner_lookup_name(
    platform: &PlatformDataInner,
    method: &SyntaxCallable,
    lookup_method: &str,
) -> Option<String> {
    let owner = method.owner_type.as_deref()?;
    let named = platform.get_type(owner);
    let russian = named.map(|named| &named.name).filter(|name| {
        let found = platform.get_method(name, lookup_method);
        found.is_some_and(|found| display_type_name(&found.type_name) == owner)
    });
    Some(russian.map_or_else(|| owner.to_owned(), |name| display_type_name(name)))
}

fn syntax_help_not_found(
    unresolved: SyntaxHelpUnresolved,
    reference_id: Option<&str>,
    name: Option<&str>,
    type_name: Option<&str>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let target = reference_id.or(name).unwrap_or_default();
    let short_text = format!("Сущность платформы не найдена: {target}");
    let full_text = match type_name {
        Some(tn) if tn.trim().is_empty() => format!("{short_text}. Тип не указан"),
        Some(tn) => match unresolved {
            SyntaxHelpUnresolved::TypeName => format!("{short_text}. Тип {tn} неизвестен"),
            _ => format!("{short_text}. У типа {tn} нет такого метода или свойства"),
        },
        None => short_text.clone(),
    };
    let mut body = serde_json::to_value(SyntaxHelpResponse::NotFound {
        schema_version: SyntaxHelpSchemaVersion::V3,
        status: SyntaxHelpNotFoundStatus::NotFound,
        unresolved,
        reference_id: reference_id.map(str::to_owned),
        name: name.map(str::to_owned),
        type_name: type_name.map(str::to_owned),
        budget_exhausted: false,
    })
    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    let ceiling = max_output_tokens.saturating_mul(4);
    let body_bytes = serialized_bytes(&body);
    let text = if full_text.len() + body_bytes <= ceiling {
        full_text
    } else if short_text.len() + body_bytes <= ceiling {
        short_text
    } else {
        body["budget_exhausted"] = json!(true);
        short_text
    };
    Ok(structured_with_text(text, body))
}

/// The card's own size with every listing emptied — the kind, the names, the flags, which no
/// budget may drop.
fn identity_bytes(body: &Value) -> usize {
    let mut identity = body.clone();
    for (key, _) in LISTINGS {
        if let Some(array) = identity.get_mut(key).and_then(Value::as_array_mut) {
            array.clear();
        }
    }
    serialized_bytes(&identity)
}

/// Fit the card into what the Markdown left of `max_output_tokens`, reporting whether the pair
/// still exceeds it.
///
/// The response carries the rendering and the card together, so both are charged to one ceiling
/// — budgeting the text alone overshoots it by the card's size, which for a large platform type
/// is the larger half (see [`crate::tools::response::structured_with_text`]). The text is served
/// first, because clients have parsed it since before the card existed; the card's listings then
/// take what is left, in the order and with the floors [`LISTINGS`] gives them. A pair that is
/// still over the ceiling says so through this flag instead of going out silently oversized.
fn fit_card_to_budget(body: &mut Value, max_output_tokens: usize, text_bytes: usize) -> bool {
    let ceiling = max_output_tokens.saturating_mul(4);
    let mut listings = Vec::new();
    for (key, keep_one) in LISTINGS {
        if let Some(array) = body.get_mut(key).and_then(Value::as_array_mut) {
            listings.push((key, std::mem::take(array), keep_one));
        }
    }

    // With the listings taken out, what remains is the identity of the card — the kind, the
    // names, the flags — which no budget may drop: a card that cannot say what it describes is
    // worse than a card that says it is partial.
    let mut left = ceiling.saturating_sub(text_bytes + serialized_bytes(body));
    let mut dropped = false;
    for (key, mut items, keep_one) in listings {
        let (used, cut) = fit_listing(&mut items, left, keep_one);
        left = left.saturating_sub(used);
        dropped |= cut;
        body[key] = Value::Array(items);
    }
    dropped || text_bytes + serialized_bytes(body) > ceiling
}

/// The card's listings, in the order they are paid for, each with whether its first entry
/// survives a budget too small for it.
///
/// `matches` is the answer to the lookup itself, and an empty one would read as "nothing found";
/// a type's constructors and methods are supplementary, and the Markdown note already points at
/// the single-member lookup that returns them affordably.
const LISTINGS: [(&str, bool); 4] =
    [("matches", true), ("constructors", false), ("methods", false), ("properties", false)];

/// Keep the leading entries of a listing that fit `budget_bytes`, reporting the bytes kept and
/// whether anything was dropped.
fn fit_listing(items: &mut Vec<Value>, budget_bytes: usize, keep_one: bool) -> (usize, bool) {
    let mut used = 0usize;
    let mut keep = 0usize;
    for (i, item) in items.iter().enumerate() {
        let next = used + serialized_bytes(item) + usize::from(i > 0);
        if next > budget_bytes && !(keep_one && keep == 0) {
            break;
        }
        used = next;
        keep = i + 1;
    }
    let dropped = keep < items.len();
    items.truncate(keep);
    (used, dropped)
}

fn syntax_help_card(
    platform: &PlatformDataInner,
    name: &str,
    type_name: Option<&str>,
) -> Result<(String, SyntaxHelpItem), SyntaxHelpUnresolved> {
    if let Some(tn) = type_name {
        return search_member_of_type(platform, tn, name);
    }

    if let Some(func) = platform.get_global_function(name) {
        return Ok((
            format_global_function(platform, func),
            SyntaxHelpItem::GlobalFunction {
                function: callable_from_global_function(platform, func),
            },
        ));
    }

    if let Some(pt) = platform.get_type(name) {
        return Ok(type_card(platform, pt));
    }

    let types = platform.all_types();
    let name_lower = name.to_lowercase();
    if let Some(pt) = types.iter().find(|t| {
        t.name.to_lowercase() == name_lower || t.english_name.to_lowercase() == name_lower
    }) {
        return Ok(type_card(platform, pt));
    }

    let all_methods = platform.all_methods();
    let matches: Vec<_> = all_methods
        .iter()
        .filter(|m| {
            m.name.to_lowercase() == name_lower || m.english_name.to_lowercase() == name_lower
        })
        .collect();

    if !matches.is_empty() {
        let mut out = format!("# Метод: {name}\n\n");
        if matches.len() > 1 {
            let _ = writeln!(out, "Найден у нескольких типов:\n");
        }
        for m in &matches {
            let owner = display_type_name(&m.type_name);
            let (m_name, m_en) = platform.method_display_names(m);
            let m_name = display_type_name(&m_name);
            let m_en = display_type_name(&m_en);
            let _ = writeln!(out, "## {owner}.{m_name} / {owner}.{m_en}\n");
            format_method_signature(&mut out, &m_name, &m.parameters, m.return_type.as_deref());
            if let Some(docs) = platform.get_method_docs(m.id) {
                format_docs(&mut out, &docs);
            }
            out.push('\n');
        }
        return Ok((
            out,
            SyntaxHelpItem::Method {
                matches: matches
                    .into_iter()
                    .map(|method| callable_from_method(platform, method))
                    .collect(),
            },
        ));
    }

    if let Some(kw) = platform.get_keyword_docs(name) {
        return Ok((
            format_keyword_docs(&kw),
            SyntaxHelpItem::Keyword {
                name: kw.keyword_ru.to_string(),
                english_name: kw.keyword_en.to_string(),
                syntax: kw.syntax.clone(),
                description: kw.description.clone(),
                parameters: kw.params.iter().map(doc_parameter).collect(),
                min_version: kw.min_version.clone(),
            },
        ));
    }

    if let Some(property) = platform.get_global_property(name) {
        return Ok(property_card(platform, property));
    }

    if let Some((owner, member)) = name.rsplit_once('.') {
        let (owner, member) = (owner.trim(), member.trim());
        // Accept `Type.Member` and single-dot template instances like `CatalogManager.<Name>.Member`,
        // but never drop extra intermediate segments of an unrelated dotted path.
        let owner_has_valid_shape = platform.get_type(owner).is_some()
            || (owner.split('.').count() <= 2
                && owner.split('.').all(|seg| !seg.trim().is_empty()));
        if owner_has_valid_shape && !owner.is_empty() && !member.is_empty() {
            if let Ok(found) = search_member_of_type(platform, owner, member) {
                return Ok(found);
            }
        }
    }

    Err(SyntaxHelpUnresolved::Name)
}

/// The name that leads back to this very type when `ru` is shared, unless `en` points elsewhere.
fn type_lookup_name<'a>(platform: &PlatformDataInner, ru: &'a str, en: &'a str) -> &'a str {
    let en_ok = !en.is_empty()
        && platform.is_ambiguous_type_name(ru)
        && platform.get_type(en).is_none_or(|t| {
            stdx::case::eq_ignore_case(&display_type_name(&t.english_name), &display_type_name(en))
        });
    if en_ok {
        en
    } else {
        ru
    }
}

/// Properties owned by `item`: uses the indexed `get_type_properties` fast path whenever
/// `lookup` resolves back to `item`, falling back to an exact English-key match only when
/// both names of `item` are shadowed by other types.
fn properties_of_type<'a>(
    platform: &'a PlatformDataInner,
    item: &bsl_platform::PlatformType,
    lookup: &str,
) -> Vec<&'a bsl_platform::PlatformProperty> {
    if platform.get_type(lookup).is_none_or(|resolved| {
        stdx::case::eq_ignore_case(&resolved.english_name, &item.english_name)
    }) {
        platform.get_type_properties(lookup)
    } else {
        platform
            .all_properties()
            .iter()
            .filter(|property| stdx::case::eq_ignore_case(&property.type_name, &item.english_name))
            .collect()
    }
}

fn type_card(
    platform: &PlatformDataInner,
    item: &bsl_platform::PlatformType,
) -> (String, SyntaxHelpItem) {
    let lookup = type_lookup_name(platform, &item.name, &item.english_name);
    (
        format_type_info(platform, item),
        SyntaxHelpItem::Type {
            name: display_type_name(&item.name),
            english_name: display_type_name(&item.english_name),
            min_version: item.min_version.as_ref().map(ToString::to_string),
            contexts: context_names(item.context),
            iterable_element_types: item
                .iter_element_types
                .iter()
                .map(ToString::to_string)
                .collect(),
            xdto_name: item.xdto_name.as_ref().map(ToString::to_string),
            constructors: platform
                .get_constructors(lookup)
                .into_iter()
                .map(|constructor| callable_from_constructor(platform, constructor))
                .collect(),
            methods: platform.get_type_methods(lookup).into_iter().map(method_summary).collect(),
            properties: properties_of_type(platform, item, lookup)
                .into_iter()
                .map(|property| property_summary(platform, property))
                .collect(),
        },
    )
}

/// A member of a named type: a method, or failing that a property.
///
/// Both are members and both are addressed the same way — `(type, name)` — so
/// one of them answering and the other not made every property of every type a
/// name the dictionary could find and this tool could not open.
fn lookup_direct_member(
    platform: &PlatformDataInner,
    type_name: &str,
    member_name: &str,
) -> Option<(String, SyntaxHelpItem)> {
    if let Some(method) = platform.get_method(type_name, member_name) {
        return Some(method_card(platform, method));
    }
    // The property table is keyed by the owner the platform records, and for a
    // member of the global context that owner is `Global context` — the very
    // string the dictionary publishes. There is no second lookup to fall back
    // to: searching the global properties by bare name would answer a WRONG
    // `type_name` with a card about something else instead of refusing it.
    platform.get_property(type_name, member_name).map(|property| property_card(platform, property))
}

fn search_member_of_type(
    platform: &PlatformDataInner,
    type_name: &str,
    member_name: &str,
) -> Result<(String, SyntaxHelpItem), SyntaxHelpUnresolved> {
    if let Some(card) = lookup_direct_member(platform, type_name, member_name) {
        return Ok(card);
    }
    if let Some(owner) = platform.get_type(type_name) {
        if !platform.is_ambiguous_type_name(type_name) {
            // Legacy English aliases (e.g. `NotifyDescription`), unique XDTO aliases, and
            // pattern types resolve through `get_type` to a canonical type whose members may
            // be keyed under its canonical names rather than the alias itself. Only unambiguous
            // canonical names may be consulted so a unique name like `FormItems` never falls
            // through a shared Russian name (`ЭлементыФормы`) onto another type's member.
            for candidate in [&owner.english_name, &owner.name] {
                if !candidate.is_empty()
                    && !stdx::case::eq_ignore_case(candidate, type_name)
                    && !platform.is_ambiguous_type_name(candidate)
                {
                    if let Some(card) = lookup_direct_member(platform, candidate, member_name) {
                        return Ok(card);
                    }
                }
            }
        }
        if is_name_pattern(&owner.name) {
            if let Some(card) = lookup_template_member(platform, owner, member_name) {
                return Ok(card);
            }
        }
        return Err(SyntaxHelpUnresolved::Name);
    }
    match match_template_owner(platform, type_name) {
        TemplateMatch::Unique(owner) => {
            if let Some(card) = lookup_template_member(platform, owner, member_name) {
                return Ok(card);
            }
            return Err(SyntaxHelpUnresolved::Name);
        }
        TemplateMatch::Ambiguous => return Err(SyntaxHelpUnresolved::Name),
        TemplateMatch::None => {}
    }
    // Member tables also record owners with no `PlatformType` entry (such as `Global context`).
    let known_owner = !platform.get_type_methods(type_name).is_empty()
        || !platform.get_type_properties(type_name).is_empty();
    Err(if known_owner { SyntaxHelpUnresolved::Name } else { SyntaxHelpUnresolved::TypeName })
}

enum TemplateMatch<'a> {
    None,
    Unique(&'a bsl_platform::PlatformType),
    Ambiguous,
}

/// A member of a type the catalog records only as a pattern over an application
/// object's name: `РегистрБухгалтерииНаборЗаписей.<Имя регистра бухгалтерии>`,
/// `СправочникОбъект.<Имя справочника>`. Nobody types the pattern, so the owner is
/// asked for by its head in either language (`РегистрБухгалтерииНаборЗаписей`,
/// `AccountingRegisterRecordSet`) or with a concrete object name in place of the
/// placeholder (`РегистрБухгалтерииНаборЗаписей.Хозрасчетный`). The member is then
/// looked up the way the analyzer resolves it on such a receiver, by its displayed
/// name: the catalog keeps a pattern's method names truncated to `<Имя`.
///
/// Only a head that names exactly one pattern answers, and never a name that is a type
/// of its own: that type's members were already asked for and are the answer. The one
/// exception is the pattern's XDTO name (`AccountingRegisterRecordSet`), which the type
/// index already maps to the pattern itself.
fn lookup_template_member(
    platform: &PlatformDataInner,
    owner: &bsl_platform::PlatformType,
    member_name: &str,
) -> Option<(String, SyntaxHelpItem)> {
    let prefix = name_head(&owner.english_name);
    if let Some(method) = platform.find_prefixed_method(&prefix, member_name) {
        return Some(method_card(platform, method));
    }
    let member = member_name.to_lowercase();
    platform
        .get_manager_properties(&prefix)
        .into_iter()
        .find(|property| {
            property.name.to_lowercase() == member || property.english_name.to_lowercase() == member
        })
        .map(|property| property_card(platform, property))
}

/// Pattern types whose head (in either language) is the head of `type_name`.
fn match_template_owner<'a>(platform: &'a PlatformDataInner, type_name: &str) -> TemplateMatch<'a> {
    let head = name_head(type_name);
    if head.is_empty() {
        return TemplateMatch::None;
    }
    let mut owners = platform.all_types().iter().filter(|candidate| {
        is_name_pattern(&candidate.name)
            && (name_head(&candidate.name) == head || name_head(&candidate.english_name) == head)
    });
    match (owners.next(), owners.next()) {
        (None, _) => TemplateMatch::None,
        (Some(owner), None) => TemplateMatch::Unique(owner),
        (Some(_), Some(_)) => TemplateMatch::Ambiguous,
    }
}

/// The catalog writes a pattern's placeholder HTML-escaped (`&lt;Имя ...&gt;`).
fn is_name_pattern(name: &str) -> bool {
    name.contains("&lt;") || name.contains('<')
}

fn name_head(name: &str) -> String {
    name.split('.').next().unwrap_or_default().trim().to_lowercase()
}

fn property_card(
    platform: &PlatformDataInner,
    property: &bsl_platform::PlatformProperty,
) -> (String, SyntaxHelpItem) {
    let docs = platform.get_property_docs(property.id);
    let owner = (!property.type_name.is_empty()).then(|| display_type_name(&property.type_name));

    let mut out = match &owner {
        Some(owner) => {
            format!("# {}.{} / {}.{}\n\n", owner, property.name, owner, property.english_name)
        }
        None => format!("# {} / {}\n\n", property.name, property.english_name),
    };
    if !property.property_types.is_empty() {
        let _ = writeln!(out, "Тип: {}\n", property.property_types.join(", "));
    }
    if property.is_readonly {
        let _ = writeln!(out, "Только чтение.\n");
    }
    if let Some(docs) = &docs {
        if !docs.description.is_empty() {
            let _ = writeln!(out, "## Описание\n\n{}\n", docs.description);
        }
        if let Some(notes) = &docs.notes {
            let _ = writeln!(out, "## Примечания\n\n{notes}\n");
        }
    }

    (
        out,
        SyntaxHelpItem::Property {
            name: property.name.to_string(),
            english_name: property.english_name.to_string(),
            owner_type: owner,
            property_types: property.property_types.iter().map(ToString::to_string).collect(),
            read_only: property.is_readonly,
            min_version: property.min_version.as_ref().map(ToString::to_string),
            contexts: context_names(platform.property_availability(property)),
            description: docs.as_ref().map(|d| d.description.clone()),
            notes: docs.as_ref().and_then(|d| d.notes.clone()),
            see_also: docs.map(|d| d.see_also).unwrap_or_default(),
        },
    )
}

fn method_card(
    platform: &PlatformDataInner,
    method: &bsl_platform::PlatformMethod,
) -> (String, SyntaxHelpItem) {
    let (name, english_name) = platform.method_display_names(method);
    let owner = display_type_name(&method.type_name);
    let mut out = format!("# {owner}.{name} / {owner}.{english_name}\n\n");
    format_method_signature(&mut out, &name, &method.parameters, method.return_type.as_deref());
    if let Some(docs) = platform.get_method_docs(method.id) {
        format_docs(&mut out, &docs);
    }
    (out, SyntaxHelpItem::Method { matches: vec![callable_from_method(platform, method)] })
}

/// A pattern owner as a reader writes it: the catalog keeps the placeholder
/// HTML-escaped (`AccountingRegisterRecordSet.&lt;Accounting register name&gt;`).
pub(crate) fn display_type_name(type_name: &str) -> String {
    bsl_platform::display_type_name(type_name).into_owned()
}

fn callable_from_method(
    platform: &PlatformDataInner,
    method: &bsl_platform::PlatformMethod,
) -> SyntaxCallable {
    let (name, english_name) = platform.method_display_names(method);
    SyntaxCallable {
        name,
        english_name: Some(english_name),
        owner_type: Some(display_type_name(&method.type_name)),
        variant_name: None,
        return_type: method.return_type.as_ref().map(ToString::to_string),
        parameters: method.parameters.iter().map(parameter).collect(),
        variants: method
            .variants
            .iter()
            .map(|variant| SyntaxVariant {
                name: variant.variant_name.as_ref().map(ToString::to_string),
                parameters: variant.parameters.iter().map(parameter).collect(),
            })
            .collect(),
        min_version: method.min_version.as_ref().map(ToString::to_string),
        contexts: context_names(method.context),
        documentation: platform.get_method_docs(method.id).as_ref().map(documentation),
    }
}

fn callable_from_global_function(
    platform: &PlatformDataInner,
    function: &bsl_platform::GlobalFunction,
) -> SyntaxCallable {
    SyntaxCallable {
        name: function.name.to_string(),
        english_name: Some(function.english_name.to_string()),
        owner_type: None,
        variant_name: None,
        return_type: function.return_type.as_ref().map(ToString::to_string),
        parameters: function.parameters.iter().map(parameter).collect(),
        variants: function
            .variants
            .iter()
            .map(|variant| SyntaxVariant {
                name: variant.variant_name.as_ref().map(ToString::to_string),
                parameters: variant.parameters.iter().map(parameter).collect(),
            })
            .collect(),
        min_version: function.min_version.as_ref().map(ToString::to_string),
        contexts: context_names(function.context),
        documentation: platform.get_global_function_docs(function.id).as_ref().map(documentation),
    }
}

fn method_summary(method: &bsl_platform::PlatformMethod) -> SyntaxMethodSummary {
    SyntaxMethodSummary {
        name: method.name.to_string(),
        english_name: method.english_name.to_string(),
        return_type: method.return_type.as_ref().map(ToString::to_string),
        min_version: method.min_version.as_ref().map(ToString::to_string),
        contexts: context_names(method.context),
    }
}

fn property_summary(
    platform: &PlatformDataInner,
    property: &bsl_platform::PlatformProperty,
) -> SyntaxPropertySummary {
    SyntaxPropertySummary {
        name: property.name.to_string(),
        english_name: property.english_name.to_string(),
        property_types: property.property_types.iter().map(ToString::to_string).collect(),
        read_only: property.is_readonly,
        min_version: property.min_version.as_ref().map(ToString::to_string),
        contexts: context_names(platform.property_availability(property)),
    }
}

fn parameter(param: &bsl_platform::MethodParam) -> SyntaxParameter {
    SyntaxParameter {
        name: param.name.to_string(),
        parameter_type: param.param_type.as_ref().map(ToString::to_string),
        optional: param.is_optional,
        variadic: param.is_variadic,
    }
}

fn documentation(docs: &bsl_platform::MethodDocs) -> SyntaxDocumentation {
    SyntaxDocumentation {
        syntax: docs.syntax.clone(),
        description: docs.description.clone(),
        parameters: docs.params.iter().map(doc_parameter).collect(),
        examples: docs.examples.iter().map(example).collect(),
        notes: docs.notes.clone(),
        see_also: docs.see_also.clone(),
    }
}

fn doc_parameter(param: &bsl_platform::ParamDocs) -> SyntaxDocParameter {
    SyntaxDocParameter {
        name: param.name.to_string(),
        description: param.description.clone(),
        default_value: param.default_value.clone(),
    }
}

fn example(example: &bsl_platform::CodeExample) -> SyntaxExample {
    SyntaxExample { code: example.code.clone(), description: example.description.clone() }
}

/// An entry with no availability markup is available everywhere, so an empty list here means
/// exactly one thing: the platform marked the entry available in no context at all.
fn context_names(context: Option<bsl_platform::ContextAvailability>) -> Vec<SyntaxContext> {
    let context = bsl_platform::ContextAvailability::effective(context.as_ref());
    [
        (context.thick_client, SyntaxContext::ThickClient),
        (context.thin_client, SyntaxContext::ThinClient),
        (context.web_client, SyntaxContext::WebClient),
        (context.server, SyntaxContext::Server),
        (context.mobile_client, SyntaxContext::MobileClient),
        (context.external_connection, SyntaxContext::ExternalConnection),
    ]
    .into_iter()
    .filter(|(available, _)| *available)
    .map(|(_, name)| name)
    .collect()
}

fn format_global_function(
    platform: &PlatformDataInner,
    func: &bsl_platform::GlobalFunction,
) -> String {
    let mut out = format!("# {} / {}\n\n", func.name, func.english_name);
    format_method_signature(&mut out, &func.name, &func.parameters, func.return_type.as_deref());
    if let Some(docs) = platform.get_global_function_docs(func.id) {
        format_docs(&mut out, &docs);
    }
    out
}

fn format_keyword_docs(kw: &bsl_platform::KeywordDocs) -> String {
    let mut out = format!("# {} / {}\n\n", kw.keyword_ru, kw.keyword_en);
    let _ = writeln!(out, "## Синтаксис\n\n```bsl\n{}\n```\n", kw.syntax);
    let _ = writeln!(out, "## Описание\n\n{}", kw.description);
    if !kw.params.is_empty() {
        let _ = writeln!(out, "\n## Параметры\n");
        for p in &kw.params {
            let _ = writeln!(out, "- **{}**: {}", p.name, p.description);
        }
    }
    out
}

fn format_method_signature(
    out: &mut String,
    name: &str,
    params: &[bsl_platform::MethodParam],
    return_type: Option<&str>,
) {
    let _ = write!(out, "```bsl\n{name}(");
    for (i, p) in params.iter().enumerate() {
        if i > 0 {
            let _ = write!(out, ", ");
        }
        if p.is_optional {
            let _ = write!(out, "[");
        }
        let _ = write!(out, "{}", p.name);
        if let Some(ref pt) = p.param_type {
            let _ = write!(out, ": {pt}");
        }
        if p.is_optional {
            let _ = write!(out, "]");
        }
    }
    let _ = write!(out, ")");
    if let Some(ret) = return_type {
        let _ = write!(out, ": {ret}");
    }
    let _ = writeln!(out, "\n```\n");
}

fn format_docs(out: &mut String, docs: &bsl_platform::MethodDocs) {
    format_doc_body(out, &docs.description, &docs.params, &docs.examples, docs.notes.as_deref());
}

/// Render the shared documentation body (description / params / examples / notes).
/// Methods and constructors carry the same doc fields, so both render through here.
fn format_doc_body(
    out: &mut String,
    description: &str,
    params: &[bsl_platform::ParamDocs],
    examples: &[bsl_platform::CodeExample],
    notes: Option<&str>,
) {
    if !description.is_empty() {
        let _ = writeln!(out, "## Описание\n\n{description}\n");
    }
    if !params.is_empty() {
        let _ = writeln!(out, "## Параметры\n");
        for p in params {
            if let Some(ref def) = p.default_value {
                let _ = writeln!(out, "- **{}** (по умолчанию: {def}): {}", p.name, p.description);
            } else {
                let _ = writeln!(out, "- **{}**: {}", p.name, p.description);
            }
        }
        out.push('\n');
    }
    if !examples.is_empty() {
        let _ = writeln!(out, "## Примеры\n");
        for ex in examples {
            if let Some(ref desc) = ex.description {
                let _ = writeln!(out, "{desc}\n");
            }
            let _ = writeln!(out, "```bsl\n{}\n```\n", ex.code);
        }
    }
    if let Some(notes) = notes {
        let _ = writeln!(out, "## Примечания\n\n{notes}\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn platform_catalog() -> &'static PlatformCatalog {
        super::platform_catalog(PlatformDataInner::instance())
    }

    fn list_platform(
        kind: Option<PlatformReferenceKind>,
        name: Option<&str>,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        super::list_platform(PlatformDataInner::instance(), kind, name, max_output_tokens)
    }

    fn bsl_syntax_help(
        name: &str,
        type_name: Option<&str>,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        super::bsl_syntax_help(PlatformDataInner::instance(), name, type_name, max_output_tokens)
    }

    fn bsl_syntax_help_by_reference_id(
        reference_id: &str,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        super::bsl_syntax_help_by_reference_id(
            PlatformDataInner::instance(),
            reference_id,
            max_output_tokens,
        )
    }

    fn syntax_help_card(
        name: &str,
        type_name: Option<&str>,
    ) -> Result<(String, SyntaxHelpItem), SyntaxHelpUnresolved> {
        super::syntax_help_card(PlatformDataInner::instance(), name, type_name)
    }

    fn build_reference_documents() -> Vec<bsl_search::Document> {
        super::build_reference_documents_from(PlatformDataInner::instance())
    }

    fn catalog_references() -> Vec<&'static PlatformReference> {
        platform_catalog().entries.iter().map(|entry| &entry.reference).collect()
    }

    #[test]
    fn reference_ids_are_encoded_identity_digests_and_stable_when_a_peer_is_added() {
        let original = reference(
            PlatformReferenceKind::Type,
            "Владелец:100%".to_owned(),
            "Имя Юникод",
            Some("Name".to_owned()),
            None,
            json!(["type", "Имя Юникод", "Name", "XdtoA"]),
        );
        let peer = reference(
            PlatformReferenceKind::Type,
            "Владелец:100%".to_owned(),
            "Имя Юникод",
            Some("Other".to_owned()),
            None,
            json!(["type", "Имя Юникод", "Other", "XdtoB"]),
        );
        assert!(original.reference_id.contains("%3A"));
        assert!(original.reference_id.contains("%25"));
        assert!(original.reference_id.contains("%D0"));
        let digest = original.reference_id.rsplit_once('~').unwrap().1;
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
        assert_ne!(original.reference_id, peer.reference_id);
        assert_eq!(
            original.reference_id,
            reference(
                PlatformReferenceKind::Type,
                "Владелец:100%".to_owned(),
                "Имя Юникод",
                Some("Name".to_owned()),
                None,
                json!(["type", "Имя Юникод", "Name", "XdtoA"]),
            )
            .reference_id
        );
    }

    #[test]
    fn platform_catalog_contains_all_five_kinds_and_distinguishes_type_homonyms() {
        let references = catalog_references();
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        for kind in [
            PlatformReferenceKind::Type,
            PlatformReferenceKind::Method,
            PlatformReferenceKind::Property,
            PlatformReferenceKind::Constructor,
            PlatformReferenceKind::GlobalFunction,
        ] {
            assert!(references.iter().any(|item| item.kind == kind), "missing {kind:?}");
        }
        let homonyms: Vec<_> = references
            .iter()
            .filter(|item| item.kind == PlatformReferenceKind::Type && item.name == "ЭлементыФормы")
            .collect();
        assert!(homonyms.len() >= 2, "expected real platform homonyms: {homonyms:?}");
        let ids: std::collections::BTreeSet<_> =
            homonyms.iter().map(|item| item.reference_id.as_str()).collect();
        assert_eq!(ids.len(), homonyms.len());
        assert!(references.windows(2).all(|pair| {
            (
                pair[0].kind,
                pair[0].owner.to_lowercase(),
                pair[0].name.to_lowercase(),
                &pair[0].reference_id,
            ) <= (
                pair[1].kind,
                pair[1].owner.to_lowercase(),
                pair[1].name.to_lowercase(),
                &pair[1].reference_id,
            )
        }));
    }

    #[test]
    fn an_enumeration_value_is_available_where_its_enumeration_is() {
        let platform = PlatformDataInner::instance();
        let Some(enumeration) = platform.get_type("РежимДиалогаВопрос") else {
            return;
        };
        let (_, card) = type_card(platform, enumeration);
        let card = serde_json::to_value(card).unwrap();
        let contexts = &card["contexts"];
        assert!(!contexts.as_array().unwrap().contains(&json!("server")), "{contexts}");
        let values = card["properties"].as_array().unwrap();
        assert!(!values.is_empty());
        assert!(values.iter().all(|value| &value["contexts"] == contexts), "{values:?}");

        let (_, value) = search_member_of_type(platform, "РежимДиалогаВопрос", "ДаНет").unwrap();
        assert_eq!(&serde_json::to_value(value).unwrap()["contexts"], contexts);
    }

    #[test]
    fn list_platform_filters_bilingual_names_and_preserves_sorted_dto() {
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        let result = list_platform(Some(PlatformReferenceKind::Type), Some("array"), 6000).unwrap();
        let body = structured(&result);
        assert_eq!(body["action"], "list_platform");
        assert_eq!(body["schema_version"], "1");
        let items = body["items"].as_array().unwrap();
        assert!(!items.is_empty());
        assert!(items.iter().all(|item| item["kind"] == "type"));
        assert!(items.iter().any(|item| item["english_name"] == "Array"));
        assert_eq!(body["shown"], items.len());
        assert_eq!(body["total"], items.len());

        let ru = list_platform(Some(PlatformReferenceKind::Type), Some("мАсСиВ"), 6000).unwrap();
        assert!(structured(&ru)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "Массив"));

        let references = catalog_references();
        let method = references
            .iter()
            .find(|item| {
                item.kind == PlatformReferenceKind::Method
                    && item.english_name.as_ref().is_some_and(|name| !name.is_empty())
            })
            .expect("the real catalog must contain a bilingual method");
        for query in
            [method.name.to_uppercase(), method.english_name.as_ref().unwrap().to_uppercase()]
        {
            let result =
                list_platform(Some(PlatformReferenceKind::Method), Some(&query), usize::MAX)
                    .unwrap();
            let items = structured(&result)["items"].as_array().unwrap();
            assert!(items.iter().all(|item| item["kind"] == "method"));
            assert!(items.iter().any(|item| item["reference_id"] == method.reference_id));
        }

        assert_eq!(non_empty(""), None);
    }

    /// The budget is filled to the last entry that fits, the note of a cut list included.
    #[test]
    fn list_platform_shows_the_longest_prefix_that_fits_with_its_note() {
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        for budget in [200, 1_000, 3_000] {
            let cut = list_platform(None, None, budget).unwrap();
            let body = structured(&cut);
            let shown = body["shown"].as_u64().unwrap() as usize;
            assert!(serialized_bytes(&cut) <= budget * 4, "{budget}");
            assert!(extract_text(&cut).contains(&format!("\n-- showing {shown} of ")));
            let entry = &super::platform_catalog(PlatformDataInner::instance()).entries[shown];
            let room = budget * 4 - serialized_bytes(&cut);
            assert!(entry.item_bytes + entry.line_bytes + 5 > room, "{budget}: one more fits");
        }
        let none = list_platform(None, Some("НетТакого_zz9"), 6_000).unwrap();
        assert_eq!(structured(&none)["total"], 0);
        assert_eq!(extract_text(&none), "No results found.");
    }

    #[test]
    fn list_platform_budget_keeps_a_stable_prefix_and_a_tiny_empty_envelope() {
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        let first = list_platform(None, None, 1_000).unwrap();
        let second = list_platform(None, None, 1_000).unwrap();
        let body = structured(&first);
        let items = body["items"].as_array().unwrap();
        assert!(!items.is_empty());
        assert!(body["shown"].as_u64().unwrap() < body["total"].as_u64().unwrap());
        assert_eq!(body["budget_exhausted"], true);
        assert!(body["budget_hint"].as_str().is_some_and(|hint| hint.contains("kind/name")));
        assert!(serialized_bytes(&first) <= 4_000);
        assert_eq!(body, structured(&second));
        assert_eq!(extract_text(&first), extract_text(&second));

        let tiny = list_platform(None, None, 1).unwrap();
        let tiny_body = structured(&tiny);
        assert_eq!(tiny_body["action"], "list_platform");
        assert_eq!(tiny_body["schema_version"], "1");
        assert_eq!(tiny_body["shown"], 0);
        assert!(tiny_body["items"].as_array().unwrap().is_empty());
        assert_eq!(tiny_body["budget_exhausted"], true);
        assert!(tiny_body["budget_hint"].is_string());
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn every_catalog_kind_round_trips_by_exact_reference_id() {
        let references = catalog_references();
        for (kind, expected) in [
            (PlatformReferenceKind::Type, "type"),
            (PlatformReferenceKind::Method, "method"),
            (PlatformReferenceKind::Property, "property"),
            (PlatformReferenceKind::Constructor, "constructor"),
            (PlatformReferenceKind::GlobalFunction, "global_function"),
        ] {
            let reference = references
                .iter()
                .find(|item| item.kind == kind)
                .unwrap_or_else(|| panic!("missing {expected} reference"));
            let result = bsl_syntax_help_by_reference_id(&reference.reference_id, 50_000).unwrap();
            assert_eq!(structured(&result)["kind"], expected, "{}", reference.reference_id);
            assert_eq!(structured(&result)["schema_version"], "3");
        }

        let missing = bsl_syntax_help_by_reference_id("type::missing~deadbeef", 6000).unwrap();
        assert_eq!(structured(&missing)["status"], "not_found");
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn homonymous_type_ids_open_distinct_exact_cards() {
        let references: Vec<_> = catalog_references()
            .into_iter()
            .filter(|item| item.kind == PlatformReferenceKind::Type && item.name == "ЭлементыФормы")
            .collect();
        assert_eq!(references.len(), 2);
        let first = bsl_syntax_help_by_reference_id(&references[0].reference_id, 50_000).unwrap();
        let second = bsl_syntax_help_by_reference_id(&references[1].reference_id, 50_000).unwrap();
        assert_ne!(structured(&first), structured(&second));
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn method_property_collisions_and_constructor_overloads_open_exact_cards() {
        let references = catalog_references();
        let property = references
            .iter()
            .find(|property| {
                property.kind == PlatformReferenceKind::Property
                    && references.iter().any(|method| {
                        method.kind == PlatformReferenceKind::Method
                            && method.owner == property.owner
                            && method.name == property.name
                    })
            })
            .expect("the real catalog must contain a method/property collision");
        let method = references
            .iter()
            .find(|method| {
                method.kind == PlatformReferenceKind::Method
                    && method.owner == property.owner
                    && method.name == property.name
            })
            .unwrap();
        assert_ne!(method.reference_id, property.reference_id);
        for (reference, kind) in [(method, "method"), (property, "property")] {
            let card = bsl_syntax_help_by_reference_id(&reference.reference_id, 50_000).unwrap();
            assert_eq!(structured(&card)["kind"], kind);
        }

        let mut constructors_by_owner = std::collections::BTreeMap::<_, Vec<_>>::new();
        for constructor in
            references.iter().filter(|item| item.kind == PlatformReferenceKind::Constructor)
        {
            constructors_by_owner.entry(&constructor.owner).or_default().push(constructor);
        }
        let variants = constructors_by_owner
            .into_values()
            .find(|variants| variants.len() > 1)
            .expect("the real catalog must contain constructor overloads");
        assert_ne!(variants[0].reference_id, variants[1].reference_id);
        let first = bsl_syntax_help_by_reference_id(&variants[0].reference_id, 50_000).unwrap();
        let second = bsl_syntax_help_by_reference_id(&variants[1].reference_id, 50_000).unwrap();
        assert_eq!(structured(&first)["kind"], "constructor");
        assert_eq!(structured(&second)["kind"], "constructor");
        assert_ne!(structured(&first), structured(&second));
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn reference_document_builder_is_deterministic_and_complete() {
        let documents = build_reference_documents();
        let fields = |items: Vec<bsl_search::Document>| {
            items.into_iter().map(|item| (item.kind, item.title, item.body)).collect::<Vec<_>>()
        };
        assert_eq!(fields(build_reference_documents()), fields(build_reference_documents()));
        assert!(documents.windows(2).all(|pair| {
            (&pair[0].kind, &pair[0].title, &pair[0].body)
                <= (&pair[1].kind, &pair[1].title, &pair[1].body)
        }));
        let kinds: std::collections::BTreeSet<_> =
            documents.iter().map(|document| document.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["constructor", "global_function", "method", "property", "type"].into_iter().collect()
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn reference_fingerprint_ignores_order_but_tracks_content() {
        let documents = build_reference_documents();
        let fingerprint = reference_documents_fingerprint(&documents);
        let mut reversed = build_reference_documents();
        reversed.reverse();
        assert_eq!(fingerprint, reference_documents_fingerprint(&reversed));

        let mut changed = build_reference_documents();
        changed[0].body.push_str(" changed");
        assert_ne!(fingerprint, reference_documents_fingerprint(&changed));
        assert_eq!(fingerprint.len(), 64);
    }

    fn extract_text(result: &CallToolResult) -> &str {
        result.content[0].as_text().expect("expected text content").text.as_str()
    }

    fn structured(result: &CallToolResult) -> &serde_json::Value {
        result.structured_content.as_ref().expect("expected structuredContent")
    }

    /// The dictionary's operational rule, for the one address class this tool
    /// owns: a published `syntax_help` reference has to open here.
    ///
    /// The round trip is the check, not a list of "which platform members are
    /// addressable" — such a list beside the code would be a second source of
    /// truth about this resolver and would drift from it in silence. It did:
    /// every property of every type was published with an address that resolved
    /// through the method table alone.
    #[test]
    fn every_published_platform_reference_opens_here() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }
        let db = ide::RootDatabaseImpl::new();

        let mut checked = 0usize;
        let mut kinds = std::collections::BTreeSet::new();
        for needle in ["Справочники", "Документы", "Массив", "СтрНайти", "ФоновыеЗадания"]
        {
            let query = ide::NameQuery::new(needle, 100)
                .with_categories(&[ide::NameCategory::PlatformMember]);
            for candidate in ide::lookup_names(&db, &query, &[]).candidates {
                let Some(reference) = &candidate.platform_ref else { continue };
                let (_, item) = syntax_help_card(&reference.name, reference.type_name.as_deref())
                    .unwrap_or_else(|error| {
                        panic!(
                            "`{}` (type {:?}) is published as a syntax_help address and this tool \
                             refuses it: {error:?}",
                            reference.name, reference.type_name,
                        )
                    });
                checked += 1;
                kinds.insert(match item {
                    SyntaxHelpItem::Type { .. } => "type",
                    SyntaxHelpItem::Method { .. } => "method",
                    SyntaxHelpItem::Constructor { .. } => "constructor",
                    SyntaxHelpItem::GlobalFunction { .. } => "global_function",
                    SyntaxHelpItem::Keyword { .. } => "keyword",
                    SyntaxHelpItem::Property { .. } => "property",
                });
            }
        }

        // Without these the loop is green on a stand that published nothing, or
        // only the easy class. A property is the class that used to be dead.
        assert!(checked >= 5, "too few references to prove anything: {checked}");
        assert!(kinds.contains("property"), "no property was published: {kinds:?}");
        assert!(kinds.len() >= 2, "only one kind of reference was exercised: {kinds:?}");
    }

    /// A wrong `type_name` is a miss, not a licence to answer about something
    /// else. `Справочники` is a property of the global context and of no other
    /// type; asked for on `Массив` it has to be refused, or a client with a typo
    /// gets a confident card about a different object.
    #[test]
    fn a_member_asked_for_on_the_wrong_type_is_refused() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }

        assert!(syntax_help_card("Справочники", Some("Массив")).is_err());
        // The premise: the same name on its own owner does answer, so the
        // refusal above is about the owner and not about the name being unknown.
        assert!(syntax_help_card("Справочники", Some("Global context")).is_ok());
    }

    #[test]
    fn test_syntax_help_type_lookup() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }

        let result = bsl_syntax_help("Массив", None, 6000).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("Массив"), "should find Array type");
        assert!(text.contains("Array"), "should show english name");
        let body = structured(&result);
        assert_eq!(body["schema_version"], "3");
        assert_eq!(body["kind"], "type");
        assert_eq!(body["name"], "Массив");
        assert!(body["constructors"].is_array());
        assert!(body["methods"].is_array());
    }

    #[test]
    fn test_syntax_help_type_english() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }

        let result = bsl_syntax_help("Array", None, 6000).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("Массив") || text.contains("Array"), "should find by english name");
    }

    #[test]
    fn test_syntax_help_constructor_only_type_renders_constructor() {
        let platform = PlatformDataInner::instance();
        // Skip only when no platform data is generated at all. Do NOT guard on the
        // constructor lookup itself — that would mask a bilingual-keying regression (the
        // RU type name `ОписаниеОповещения` must resolve to the constructor keyed under
        // the EN `CallbackDescription`), which is exactly what this test protects.
        if platform.all_constructors().is_empty() {
            return;
        }
        assert!(
            !platform.get_constructors("ОписаниеОповещения").is_empty(),
            "RU type name must resolve to the CallbackDescription constructor"
        );

        let result = bsl_syntax_help("ОписаниеОповещения", None, 6000).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("Конструктор"), "constructor-only type must show its constructor");
        assert!(
            text.contains("Новый") || text.contains("ИмяПроцедуры"),
            "should show the Новый syntax or its parameters"
        );
        assert!(
            !text.contains("Методов нет."),
            "must not claim no surface when a constructor exists"
        );
    }

    /// A client that hands the model only the text must still see the members of a type.
    #[test]
    fn a_type_text_lists_the_properties_of_its_card() {
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        for name in ["Запрос", "ТаблицаЗначений", "ВидСравнения"] {
            let result = bsl_syntax_help(name, None, 50_000).unwrap();
            let text = extract_text(&result);
            let properties = structured(&result)["properties"].as_array().unwrap();

            assert!(!properties.is_empty(), "{name} has properties in the catalog");
            assert!(text.contains(&format!("## Свойства ({})", properties.len())), "{text}");
            for property in properties {
                let row = format!(
                    "| {} | {} |",
                    property["name"].as_str().unwrap(),
                    property["english_name"].as_str().unwrap()
                );
                assert!(text.contains(&row), "{name}: no row {row} in {text}");
            }
            assert!(!text.contains("Методов нет."), "{name} has a surface: {text}");
        }
    }

    #[test]
    fn a_type_does_not_inherit_properties_whose_owner_matches_its_russian_name() {
        let src = r#"{"types":[{"name":"Товар","english_name":"Widget"},{"name":"Widget","english_name":"Other"}],"properties":[{"id":1,"type_name":"Widget","name":"Код","english_name":"Code","property_types":["Строка"]}]}"#;
        let mut help = bsl_platform::PlatformHelp::missing(
            bsl_platform::PlatformHelpRequest::Unselected,
            "fixture",
        );
        help.snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
            src.as_bytes(),
            r#"{"schema_version":1,"method_parameter_overrides":[],"global_function_parameter_overrides":[]}"#,
        )
        .expect("valid snapshot");
        let platform = PlatformDataInner::from_help(help);
        let other = platform.all_types().iter().find(|item| item.english_name == "Other").unwrap();
        let (text, card) = type_card(&platform, other);
        assert!(serde_json::to_value(card).unwrap()["properties"].as_array().unwrap().is_empty());
        assert!(!text.contains("| Код | Code |"), "{text}");
        assert!(text.contains("Методов нет."), "{text}");

        let widget =
            platform.all_types().iter().find(|item| item.english_name == "Widget").unwrap();
        let (widget_text, widget_card) = type_card(&platform, widget);
        assert_eq!(
            serde_json::to_value(widget_card).unwrap()["properties"].as_array().unwrap().len(),
            1
        );
        assert!(widget_text.contains("| Код | Code | Строка |"), "{widget_text}");

        let reverse_src = r#"{"types":[{"name":"Товар","english_name":"Widget"},{"name":"Widget","english_name":"Other"}],"properties":[{"id":1,"type_name":"Other","name":"Код","english_name":"Code"}]}"#;
        let mut reverse_help = bsl_platform::PlatformHelp::missing(
            bsl_platform::PlatformHelpRequest::Unselected,
            "fixture",
        );
        reverse_help.snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
            reverse_src.as_bytes(),
            r#"{"schema_version":1,"method_parameter_overrides":[],"global_function_parameter_overrides":[]}"#,
        )
        .expect("valid snapshot");
        let reverse_platform = PlatformDataInner::from_help(reverse_help);
        assert!(reverse_platform.get_type_properties("Товар").is_empty());
        assert!(reverse_platform.get_property("Товар", "Код").is_none());
        assert_eq!(reverse_platform.get_property("Widget", "Код").unwrap().id, 1);
    }

    #[test]
    fn a_type_keeps_its_own_properties_when_both_names_are_shadowed() {
        let src = r#"{"types":[{"name":"Тёзка","english_name":"Widget","xdto_name":"WidgetX"},{"name":"Тёзка","english_name":"Peer"},{"name":"Widget","english_name":"Other"}],"properties":[{"id":1,"type_name":"Widget","name":"Свой","english_name":"Own"},{"id":2,"type_name":"Peer","name":"Чужой","english_name":"Foreign"}]}"#;
        let mut help = bsl_platform::PlatformHelp::missing(
            bsl_platform::PlatformHelpRequest::Unselected,
            "fixture",
        );
        help.snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
            src.as_bytes(),
            r#"{"schema_version":1,"method_parameter_overrides":[],"global_function_parameter_overrides":[]}"#,
        )
        .expect("valid snapshot");
        let platform = PlatformDataInner::from_help(help);
        let (text, card) = super::syntax_help_card(&platform, "WidgetX", None).unwrap();
        let properties =
            serde_json::to_value(card).unwrap()["properties"].as_array().unwrap().clone();
        assert_eq!(properties.len(), 1);
        assert_eq!(properties[0]["english_name"], "Own");
        assert!(text.contains("| Свой | Own |"), "{text}");
        assert!(!text.contains("| Чужой | Foreign |"), "{text}");

        let docs = build_reference_documents_from(&platform);
        let doc = docs
            .iter()
            .find(|doc| doc.kind == "type" && doc.title == "Тёзка / Widget")
            .expect("Widget document");
        assert!(doc.body.contains("Свой / Own"), "{}", doc.body);
        assert!(!doc.body.contains("Чужой / Foreign"), "{}", doc.body);
    }

    #[test]
    fn truncated_property_only_type_suggests_property_lookup() {
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        let result = bsl_syntax_help("ВидСравнения", None, 300).unwrap();
        let text = extract_text(&result);
        assert_eq!(structured(&result)["text_truncated"], true);
        assert!(text.contains("## Свойства"), "{text}");
        assert!(text.contains("запросите одно свойство"), "{text}");
        assert!(!text.contains("запросите один метод"), "{text}");
    }

    #[test]
    fn member_name_collision_hint_points_to_reference_id() {
        let src = r#"{"types":[{"name":"Виджет","english_name":"Widget"}],"methods":[{"id":1,"type_name":"Widget","name":"Статус","english_name":"Status"}],"properties":[{"id":2,"type_name":"Widget","name":"Статус","english_name":"Status"}]}"#;
        let mut help = bsl_platform::PlatformHelp::missing(
            bsl_platform::PlatformHelpRequest::Unselected,
            "fixture",
        );
        help.snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
            src.as_bytes(),
            r#"{"schema_version":1,"method_parameter_overrides":[],"global_function_parameter_overrides":[]}"#,
        )
        .expect("valid snapshot");
        let platform = PlatformDataInner::from_help(help);
        let (text, _) = super::syntax_help_card(&platform, "Widget", None).unwrap();
        assert!(text.contains("reference_id"), "{text}");

        if !PlatformDataInner::instance().all_types().is_empty() {
            let table = bsl_syntax_help("ТаблицаЗначений", None, 50_000).unwrap();
            assert!(!extract_text(&table).contains("reference_id"));
        }
    }

    /// The hint is a call the reader repeats as written, so it names the published tool.
    #[test]
    fn a_type_text_points_at_the_published_tool() {
        if PlatformDataInner::instance().all_types().is_empty() {
            return;
        }
        let result = bsl_syntax_help("ТаблицаЗначений", None, 50_000).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("`syntax_help` с name="), "{text}");
        assert!(!text.contains("bsl_syntax_help"), "{text}");
    }

    #[test]
    fn test_syntax_help_method_with_type() {
        let platform = PlatformDataInner::instance();
        if platform.all_methods().is_empty() {
            return;
        }

        let method = &platform.all_methods()[0];
        let result = bsl_syntax_help(&method.name, Some(&method.type_name), 6000).unwrap();
        let text = extract_text(&result);
        assert!(text.contains(method.name.as_str()), "should contain method name");
        assert!(text.contains("```bsl"), "should have code block");
        let body = structured(&result);
        assert_eq!(body["kind"], "method");
        assert_eq!(body["matches"][0]["name"], method.name.as_str());
        assert_eq!(body["matches"][0]["owner_type"], method.type_name.as_str());
        assert!(body["matches"][0]["parameters"].is_array());
    }

    #[test]
    fn test_syntax_help_global_function() {
        let platform = PlatformDataInner::instance();
        if platform.all_global_functions().is_empty() {
            return;
        }

        let result = bsl_syntax_help("Сообщить", None, 6000).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("Сообщить") || text.contains("Message"), "should find global fn");
        let body = structured(&result);
        assert_eq!(body["kind"], "global_function");
        assert_eq!(body["function"]["name"], "Сообщить");
    }

    #[test]
    fn test_syntax_help_card_is_bounded_by_the_output_budget() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }

        let full = extract_text(&bsl_syntax_help("Массив", None, 6000).unwrap()).to_string();
        let clipped = bsl_syntax_help("Массив", None, 100).unwrap();
        let clipped_text = extract_text(&clipped);
        assert!(clipped_text.len() < full.len(), "a 100-token budget must clip the card");
        assert_eq!(structured(&clipped)["status"], "budget_exhausted");
        assert_eq!(structured(&clipped)["budget_exhausted"], true);
        assert!(structured(&clipped)["budget_hint"].is_string());
    }

    fn pair_bytes(result: &CallToolResult) -> usize {
        extract_text(result).len() + serde_json::to_string(structured(result)).unwrap().len()
    }

    /// The response carries the Markdown and the card, so the ceiling covers both. `ЧтениеДанных`
    /// is the input that shows it: charging the text alone shipped 76 KB against a declared
    /// budget of 6000 tokens, of which 60 KB was the card nobody bounded.
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn the_card_and_the_markdown_share_one_budget() {
        for name in ["ЧтениеДанных", "COMSafeArray", "Массив"] {
            let result = bsl_syntax_help(name, None, 6000).unwrap();

            assert!(pair_bytes(&result) <= 6000 * 4, "{name}: {} bytes", pair_bytes(&result));
        }
        assert_eq!(
            structured(&bsl_syntax_help("ЧтениеДанных", None, 6000).unwrap())["budget_exhausted"],
            true
        );
    }

    /// A budget smaller than the card identity returns the published minimal envelope instead of
    /// silently exceeding the ceiling with a partial entity.
    ///
    /// The control is the same lookup with room for the identity: it must still answer with the
    /// card. Without it the assertions below pass on an implementation that lets the Markdown
    /// spend the whole ceiling and then replaces every answer with the minimal envelope.
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn a_budget_below_the_cards_identity_overshoots_by_that_much_and_says_so() {
        let tiny = bsl_syntax_help("Массив", None, 1).unwrap();
        let minimal = structured(&tiny);

        assert_eq!(minimal["budget_exhausted"], true);
        assert_eq!(minimal["status"], "budget_exhausted");
        assert!(minimal["budget_hint"].is_string());

        let result = bsl_syntax_help("Массив", None, 600).unwrap();
        let card = structured(&result);

        assert_eq!(card["kind"], "type", "{card}");
        assert_eq!(card["name"], "Массив", "{card}");
        assert!(!extract_text(&result).is_empty(), "усечённый Markdown не пропадает");
        assert!(pair_bytes(&result) <= 600 * 4 + 1024, "{} bytes", pair_bytes(&result));
    }

    fn budget_exhausted_envelope() -> Value {
        json!({
            "schema_version": "3",
            "status": "budget_exhausted",
            "budget_exhausted": true,
            "budget_hint": "increase max_output_tokens or request one exact reference_id",
        })
    }

    fn listed_types(text: &str) -> Vec<&str> {
        text.lines().filter_map(|line| line.strip_prefix("- ")).collect()
    }

    /// A method many types share has more cards than the default budget holds. The answer has
    /// to name those types, and the call it suggests has to open that very method on every one
    /// of them: otherwise it would send the caller from one dead end to another.
    #[test]
    fn a_method_of_many_types_over_the_budget_names_types_that_open_its_card() {
        let platform = PlatformDataInner::instance();
        for name in ["Добавить", "Вставить", "Количество", "Add", "Insert", "Count", "Get"]
        {
            let result = bsl_syntax_help(name, None, 6000).unwrap();
            let text = extract_text(&result);

            assert_eq!(structured(&result), &budget_exhausted_envelope(), "{name}");
            assert!(pair_bytes(&result) <= 6000 * 4, "{name}: {} bytes", pair_bytes(&result));
            let (suggested, _) = text
                .split_once("name=\"")
                .and_then(|(_, tail)| tail.split_once("\", type_name="))
                .unwrap_or_else(|| panic!("{name}: no call to follow in {text}"));

            let mut owners: Vec<_> = platform
                .all_methods()
                .iter()
                .filter(|method| method.name == name || method.english_name == name)
                .map(|method| display_type_name(&method.type_name))
                .collect();
            let mut opened: Vec<_> = listed_types(text)
                .into_iter()
                .map(|listed| {
                    let (_, item) = syntax_help_card(suggested, Some(listed))
                        .unwrap_or_else(|error| panic!("{listed}.{suggested}: {error:?}"));
                    let SyntaxHelpItem::Method { matches } = item else {
                        panic!("{listed}.{suggested} is not a method");
                    };
                    matches[0].owner_type.clone().unwrap()
                })
                .collect();
            owners.sort();
            opened.sort();
            assert_eq!(opened, owners, "{name}");
            assert!(listed_types(text).contains(&"Массив"), "{name}: {text}");
        }
        let result = bsl_syntax_help("Добавить", None, 6000).unwrap();
        assert!(listed_types(extract_text(&result))
            .contains(&"РегистрНакопленияНаборЗаписей.<Имя регистра накопления>"));
    }

    /// The control for the listing above: one type's card fits and is served as before.
    #[test]
    fn a_method_of_a_named_type_is_served_whole_under_the_same_budget() {
        let result = bsl_syntax_help("Добавить", Some("Массив"), 6000).unwrap();

        assert!(extract_text(&result).starts_with("# Array.Добавить / Array.Add\n"));
        assert_eq!(structured(&result)["kind"], "method");
        assert_eq!(structured(&result)["budget_exhausted"], false);
    }

    #[test]
    fn a_list_of_types_cut_by_the_budget_says_how_many_are_missing() {
        let whole = bsl_syntax_help("Добавить", None, 6000).unwrap();
        let total = listed_types(extract_text(&whole)).len();

        let result = bsl_syntax_help("Добавить", None, 300).unwrap();
        let text = extract_text(&result);
        let shown = listed_types(text);

        assert!(pair_bytes(&result) <= 300 * 4, "{} bytes", pair_bytes(&result));
        assert!(!shown.is_empty() && shown.len() < total, "{text}");
        assert_eq!(shown, listed_types(extract_text(&whole))[..shown.len()]);
        assert!(
            text.ends_with(&format!(
                "-- показаны типы: {} из {total}; повысьте бюджет --\n",
                shown.len()
            )),
            "{text}"
        );
    }

    #[test]
    fn a_budget_too_small_for_any_type_still_says_how_to_ask_for_one() {
        let methods = PlatformDataInner::instance().all_methods();
        let total = methods.iter().filter(|method| method.name == "Добавить").count();

        let result = bsl_syntax_help("Добавить", None, 90).unwrap();

        assert!(pair_bytes(&result) <= 90 * 4, "{} bytes", pair_bytes(&result));
        assert_eq!(
            extract_text(&result),
            format!(
                "Метод Добавить найден у нескольких типов ({total}), в бюджет не помещается. \
                 Уточните: name=\"Добавить\", type_name=\"ИмяТипа\".\n"
            )
        );
    }

    /// The text and the envelope share the ceiling, down to the size of the smallest answer
    /// there is; below it the answer stays that one instead of losing its text.
    #[test]
    fn no_budget_empties_the_text_or_lets_the_pair_over_the_ceiling() {
        let platform = PlatformDataInner::instance();
        let id = |name: &str, kind| {
            let listing = list_platform(Some(kind), Some(name), usize::MAX).unwrap();
            let items = structured(&listing)["items"].as_array().unwrap().clone();
            let item = items.iter().find(|item| item["name"] == name).unwrap();
            item["reference_id"].as_str().unwrap().to_owned()
        };
        let method = id("Добавить", PlatformReferenceKind::Method);
        let array = id("Массив", PlatformReferenceKind::Type);
        assert!(platform.get_method("Массив", "Добавить").is_some());

        let floor = CardRefusal::FLOOR.len() + serialized_bytes(&budget_exhausted_envelope());
        let around_the_floor = floor / 4 - 2..=floor / 4 + 12;
        for budget in around_the_floor.chain([0, 1, 20, 80, 120, 200, 400, 3000, 5999, 6000]) {
            for (label, result) in [
                ("Добавить", bsl_syntax_help("Добавить", None, budget)),
                ("Insert", bsl_syntax_help("Insert", None, budget)),
                ("Массив.Добавить", bsl_syntax_help("Добавить", Some("Массив"), budget)),
                ("Массив", bsl_syntax_help("Массив", None, budget)),
                ("Сообщить", bsl_syntax_help("Сообщить", None, budget)),
                ("Если", bsl_syntax_help("Если", None, budget)),
                ("Справочники", bsl_syntax_help("Справочники", None, budget)),
                ("method id", bsl_syntax_help_by_reference_id(&method, budget)),
                ("type id", bsl_syntax_help_by_reference_id(&array, budget)),
            ] {
                let result = result.unwrap();
                let text = extract_text(&result);
                assert!(!text.trim().is_empty(), "{label}, budget {budget}");
                assert!(
                    pair_bytes(&result) <= (budget * 4).max(floor),
                    "{label}, budget {budget}: {} bytes",
                    pair_bytes(&result)
                );
            }
        }
    }

    /// Both sides of the smallest budget that holds an answer: under it every request gets one
    /// constant phrase and the same 185 bytes, from it on not a byte goes over.
    #[test]
    fn the_smallest_answer_goes_over_the_budget_only_below_47_tokens() {
        const SMALLEST_BUDGET: usize = 47;
        const SMALLEST_ANSWER: usize = 185;

        for budget in 0..=SMALLEST_BUDGET + 13 {
            for (name, owner) in [
                ("Добавить", None),
                ("Insert", None),
                ("Добавить", Some("Массив")),
                ("Массив", None),
                ("Сообщить", None),
            ] {
                let result = bsl_syntax_help(name, owner, budget).unwrap();
                let bytes = pair_bytes(&result);
                assert_eq!(structured(&result), &budget_exhausted_envelope(), "{name}, {budget}");
                assert_eq!(structured(&result)["budget_exhausted"], true);
                if budget < SMALLEST_BUDGET {
                    assert_eq!(extract_text(&result), "Повысьте max_output_tokens");
                    assert_eq!(bytes, SMALLEST_ANSWER, "{name}, budget {budget}");
                    assert!(bytes > budget * 4, "{name}, budget {budget}");
                } else {
                    assert!(bytes <= budget * 4, "{name}, budget {budget}: {bytes} bytes");
                }
            }
        }
    }

    #[test]
    fn a_single_card_over_the_budget_is_named_in_the_text() {
        let listing =
            list_platform(Some(PlatformReferenceKind::Constructor), Some("Массив"), usize::MAX)
                .unwrap();
        let constructors = structured(&listing)["items"].as_array().unwrap();
        let constructor = constructors.iter().find(|item| item["owner"] == "Массив").unwrap();
        let constructor = constructor["reference_id"].as_str().unwrap();

        for (title, result) in [
            ("Array.Добавить", bsl_syntax_help("Добавить", Some("Массив"), 100)),
            ("Сообщить", bsl_syntax_help("Сообщить", None, 100)),
            ("Если", bsl_syntax_help("Если", None, 100)),
            ("Global context.Справочники", bsl_syntax_help("Справочники", None, 80)),
            ("конструктора Array", bsl_syntax_help_by_reference_id(constructor, 100)),
            ("ВидДвиженияНакопления", bsl_syntax_help("ВидДвиженияНакопления", None, 100)),
        ] {
            let result = result.unwrap();
            assert_eq!(structured(&result), &budget_exhausted_envelope(), "{title}");
            assert_eq!(
                extract_text(&result),
                format!("Карточка {title} не помещается в max_output_tokens. Повысьте бюджет.\n")
            );
        }
        for (name, shown) in [
            ("Массив", "Массив"),
            (
                "РегистрНакопленияНаборЗаписей.&lt;Имя регистра накопления&gt;",
                "РегистрНакопленияНаборЗаписей.<Имя регистра накопления>",
            ),
        ] {
            assert_eq!(
                extract_text(&bsl_syntax_help(name, None, 140).unwrap()),
                format!(
                    "Карточка {shown} не помещается в max_output_tokens. Повысьте бюджет или \
                     запросите один метод: name=\"ИмяМетода\", type_name=\"{shown}\".\n"
                )
            );
        }
    }

    #[test]
    fn homonym_type_refusal_keeps_unambiguous_english_owner() {
        for owner in ["Controls", "FormItems"] {
            let result = bsl_syntax_help(owner, None, 100).unwrap();
            let text = extract_text(&result);
            assert_eq!(structured(&result), &budget_exhausted_envelope(), "{owner}");
            assert!(pair_bytes(&result) <= 100 * 4, "{owner}: {} bytes", pair_bytes(&result));
            assert_eq!(
                text,
                format!(
                    "Карточка {owner} не помещается в max_output_tokens. Повысьте бюджет или \
                     запросите один метод: name=\"ИмяМетода\", type_name=\"{owner}\".\n"
                )
            );
            let follow_up = bsl_syntax_help("Количество", Some(owner), 6000).unwrap();
            assert_eq!(structured(&follow_up)["matches"][0]["owner_type"], owner);
        }

        let platform = PlatformDataInner::instance();
        let methodless = platform.get_type("EmptyNDEFRecord").unwrap();
        let (_, methodless_homonym) = type_card(platform, methodless);
        assert_eq!(
            CardRefusal::new(platform, &methodless_homonym).text(400),
            "Карточка EmptyNDEFRecord не помещается в max_output_tokens. Повысьте бюджет.\n"
        );
    }

    #[test]
    fn a_type_that_shares_its_russian_name_is_shown_with_its_own_methods() {
        let platform = PlatformDataInner::instance();
        let documents = build_reference_documents_from(platform);
        for (owner, has_add) in [("Controls", true), ("FormItems", false)] {
            let card = bsl_syntax_help(owner, None, 50_000).unwrap();
            let mut listed: Vec<_> = structured(&card)["methods"]
                .as_array()
                .unwrap()
                .iter()
                .map(|method| method["english_name"].as_str().unwrap())
                .collect();
            listed.sort_unstable();
            let mut own: Vec<_> = platform
                .all_methods()
                .iter()
                .filter(|method| method.type_name == owner)
                .map(|method| method.english_name.as_str())
                .collect();
            own.sort_unstable();
            assert_eq!(listed, own, "{owner}");
            assert_eq!(own.contains(&"Add"), has_add, "{owner}");

            let text = extract_text(&card);
            assert_eq!(text.contains("| Добавить | Add |"), has_add, "{text}");
            assert!(text.contains(&format!("type_name=\"{owner}\"")), "{text}");

            let title = format!("ЭлементыФормы / {owner}");
            let document = documents
                .iter()
                .find(|document| document.kind == "type" && document.title == title)
                .unwrap();
            assert_eq!(document.body.contains("Добавить / Add"), has_add, "{}", document.body);
        }
    }

    #[test]
    fn only_a_type_with_a_shared_russian_name_is_addressed_in_english() {
        let platform = PlatformDataInner::instance();
        for (ru, en, expected) in [
            ("Массив", "Array", "Массив"),
            ("ЭлементыФормы", "Controls", "Controls"),
            ("ЭлементыФормы", "FormItems", "FormItems"),
            ("ПустаяЗаписьNDEF", "EmptyNDEFRecord", "EmptyNDEFRecord"),
            ("ПустаяЗаписьNDEF", "EmptyRecordNDEF", "EmptyRecordNDEF"),
            ("ЭлементыФормы", "", "ЭлементыФормы"),
        ] {
            assert_eq!(type_lookup_name(platform, ru, en), expected, "{ru} / {en}");
        }
        let card = bsl_syntax_help("Array", None, 50_000).unwrap();
        assert!(extract_text(&card).contains("type_name=\"Массив\""));
    }

    #[test]
    fn type_lookup_keeps_russian_name_when_english_key_points_to_another_type() {
        let cases = [
            (
                r#"{"types":[{"name":"Тёзка","english_name":"Peer"},{"name":"Тёзка","english_name":"Widget"},{"name":"Widget","english_name":"Other"}],"methods":[{"id":1,"type_name":"Widget","name":"Свой","english_name":"Own"},{"id":2,"type_name":"Other","name":"Чужой","english_name":"Foreign"}]}"#,
                "Тёзка",
            ),
            (
                r#"{"types":[{"name":"Widget","english_name":"Other"},{"name":"Тёзка","english_name":"Widget"},{"name":"Тёзка","english_name":"Peer"}],"methods":[{"id":1,"type_name":"Widget","name":"Свой","english_name":"Own"},{"id":2,"type_name":"Other","name":"Чужой","english_name":"Foreign"}]}"#,
                "Widget",
            ),
        ];
        for (src, expected_lookup) in cases {
            let mut help = bsl_platform::PlatformHelp::missing(
                bsl_platform::PlatformHelpRequest::Unselected,
                "fixture",
            );
            help.snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
                src.as_bytes(),
                r#"{"schema_version":1,"method_parameter_overrides":[],"global_function_parameter_overrides":[]}"#,
            )
            .expect("valid snapshot");
            let platform = PlatformDataInner::from_help(help);
            let widget = platform
                .all_types()
                .iter()
                .find(|item| item.english_name == "Widget")
                .expect("Widget type");
            assert_eq!(
                type_lookup_name(&platform, &widget.name, &widget.english_name),
                expected_lookup
            );
            let (text, card) = type_card(&platform, widget);
            assert_eq!(serde_json::to_value(card).unwrap()["methods"][0]["english_name"], "Own");
            assert!(text.contains(&format!("type_name=\"{expected_lookup}\"")), "{text}");

            let docs = build_reference_documents_from(&platform);
            let doc = docs
                .iter()
                .find(|doc| doc.kind == "type" && doc.title == "Тёзка / Widget")
                .expect("Widget document");
            assert!(doc.body.contains("Свой / Own"), "{}", doc.body);
            assert!(!doc.body.contains("Чужой / Foreign"), "{}", doc.body);
        }
    }

    #[test]
    fn refusal_falls_back_to_short_named_message_before_floor() {
        let long_type = bsl_syntax_help(
            "РегистрНакопленияНаборЗаписей.&lt;Имя регистра накопления&gt;",
            None,
            100,
        )
        .unwrap();
        assert!(pair_bytes(&long_type) <= 100 * 4, "{} bytes", pair_bytes(&long_type));
        assert_eq!(
            extract_text(&long_type),
            "Карточка РегистрНакопленияНаборЗаписей.<Имя регистра накопления> \
             не помещается в max_output_tokens. Повысьте бюджет.\n"
        );

        let long_method = bsl_syntax_help("ПроверитьЗаполнение", None, 90).unwrap();
        assert!(pair_bytes(&long_method) <= 90 * 4, "{} bytes", pair_bytes(&long_method));
        assert_eq!(
            extract_text(&long_method),
            "Метод ПроверитьЗаполнение не помещается в max_output_tokens. Повысьте бюджет.\n"
        );
    }

    #[test]
    fn shared_name_matches_case_insensitively_and_refusal_deduplicates_owners() {
        let method = |owner: &str, name: &str, english_name: &str| SyntaxCallable {
            name: name.to_owned(),
            english_name: Some(english_name.to_owned()),
            owner_type: Some(owner.to_owned()),
            variant_name: None,
            return_type: None,
            parameters: Vec::new(),
            variants: Vec::new(),
            min_version: None,
            contexts: Vec::new(),
            documentation: None,
        };

        let mixed_case = [method("Dialog", "Выбрать", "Choose"), method("Mail", "ВЫБРАТЬ", "Get")];
        assert_eq!(shared_name(&mixed_case), Some("Выбрать"));

        let platform = PlatformDataInner::instance();
        let same_owner = SyntaxHelpItem::Method {
            matches: vec![method("Stream", "Читать", "Read"), method("Stream", "Читать", "Read")],
        };
        let refusal = CardRefusal::new(platform, &same_owner);
        assert!(refusal.owners.is_empty());
        assert_eq!(
            refusal.text(400),
            "Карточка Stream.Читать не помещается в max_output_tokens. Повысьте бюджет.\n"
        );

        let duplicate_among_many = SyntaxHelpItem::Method {
            matches: vec![
                method("Stream", "Читать", "Read"),
                method("Stream", "Читать", "Read"),
                method("TextReader", "Читать", "Read"),
            ],
        };
        let refusal = CardRefusal::new(platform, &duplicate_among_many);
        assert_eq!(refusal.owners.len(), 2);
        assert!(refusal.text(400).contains("найден у нескольких типов (2)"));
    }

    /// A budget below one exact match returns the minimal envelope rather than an empty `matches`
    /// array that could be mistaken for not-found.
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn a_matched_lookup_keeps_one_entry_at_any_budget() {
        let platform = PlatformDataInner::instance();
        let method = &platform.all_methods()[0];

        let result = bsl_syntax_help(&method.name, Some(&method.type_name), 1).unwrap();
        let card = structured(&result);

        assert_eq!(card["budget_exhausted"], true);
        assert_eq!(card["status"], "budget_exhausted");
    }

    /// The syntax helper marks availability only where the platform limits it, so an unmarked
    /// entry is available everywhere. Not hypothetical: every constructor in the data is
    /// unmarked, and an empty list would tell a machine consumer the exact opposite.
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn an_unmarked_availability_reads_as_every_context() {
        let card = structured(&bsl_syntax_help("Граница", None, 6000).unwrap()).clone();

        assert_eq!(
            card["constructors"][0]["contexts"],
            json!([
                "thick_client",
                "thin_client",
                "web_client",
                "server",
                "mobile_client",
                "external_connection"
            ])
        );
    }

    /// Nothing was cut, so nothing may claim it was: a flag that is true either way tells a
    /// consumer nothing about whether the card it holds is complete.
    #[test]
    fn a_card_within_the_budget_is_not_flagged() {
        let card = structured(&bsl_syntax_help("Если", None, 6000).unwrap()).clone();

        assert_eq!(card["budget_exhausted"], false);
        assert_eq!(card["text_truncated"], false);
    }

    #[test]
    fn test_syntax_help_not_found() {
        let result = bsl_syntax_help("НесуществующийТипМетодФункция", None, 6000).unwrap();
        assert_eq!(structured(&result)["status"], "not_found");
        assert_eq!(structured(&result)["schema_version"], "3");
    }

    #[test]
    fn test_syntax_help_method_not_found_on_type() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }

        let result = bsl_syntax_help("НесуществующийМетод", Some("Массив"), 6000).unwrap();
        assert_eq!(structured(&result)["status"], "not_found");
    }

    #[test]
    fn a_miss_names_the_parameter_that_leads_nowhere() {
        for (name, type_name, unresolved, reason) in [
            ("НетТакого", None, "name", ""),
            ("НетТакого", Some("Массив"), "name", ". У типа Массив нет такого"),
            ("НетТакого", Some("Array"), "name", ". У типа Array нет такого"),
            ("НетТакого", Some("Global context"), "name", ". У типа Global context нет такого"),
            ("НетТакого", Some("СправочникОбъект.Валюты"), "name", ". У типа Справочник"),
            ("Добавить", Some("НетТакогоТипа"), "type_name", ". Тип НетТакогоТипа неизвестен"),
            ("Добавить", Some("НетТакогоТипа.Имя"), "type_name", ". Тип НетТакогоТипа.Имя"),
            ("Добавить", Some(""), "type_name", ". Тип не указан"),
            ("Добавить", Some("   "), "type_name", ". Тип не указан"),
        ] {
            let result = bsl_syntax_help(name, type_name, 6000).unwrap();
            let body = structured(&result);
            assert_eq!(body["status"], "not_found", "{name} on {type_name:?}");
            assert_eq!(body["unresolved"], unresolved, "{name} on {type_name:?}");
            let text = extract_text(&result);
            let expected = format!("Сущность платформы не найдена: {name}{reason}");
            assert!(text.starts_with(&expected), "{text}");
        }
        let missing = bsl_syntax_help_by_reference_id("type::missing~deadbeef", 6000).unwrap();
        assert_eq!(structured(&missing)["unresolved"], "reference_id");
    }

    /// A member lookup on a legacy or XDTO alias opens the same card as on the canonical type
    /// instead of claiming the member does not exist.
    #[test]
    fn a_member_lookup_resolves_type_aliases_consistently() {
        let alias = bsl_syntax_help("Module", Some("NotifyDescription"), 6000).unwrap();
        let canonical = bsl_syntax_help("Module", Some("CallbackDescription"), 6000).unwrap();
        assert_eq!(structured(&alias)["kind"], "property");
        assert_eq!(structured(&alias), structured(&canonical));

        let xdto = bsl_syntax_help("Print", Some("FlowchartContextType"), 6000).unwrap();
        let schema = bsl_syntax_help("Print", Some("GraphicalSchema"), 6000).unwrap();
        assert_eq!(structured(&xdto)["kind"], "method");
        assert_eq!(structured(&xdto), structured(&schema));

        // `FormItems` shares its Russian name `ЭлементыФормы` with `Controls`; a member that
        // belongs only to `Controls` must not leak onto `FormItems`.
        for method in ["Add", "Добавить"] {
            let missing = bsl_syntax_help(method, Some("FormItems"), 6000).unwrap();
            assert_eq!(structured(&missing)["status"], "not_found", "{method}");
            assert_eq!(structured(&missing)["unresolved"], "name", "{method}");
        }

        // Surrounding spaces in `type_name` must not be silently stripped from the error text.
        let padded = bsl_syntax_help("Add", Some(" Array "), 6000).unwrap();
        assert_eq!(structured(&padded)["status"], "not_found");
        assert_eq!(structured(&padded)["unresolved"], "type_name");
        assert_ne!(
            extract_text(&padded),
            "Сущность платформы не найдена: Add. Тип Array неизвестен"
        );
    }

    /// A `not_found` response drops its optional reason suffix to stay inside `max_output_tokens`,
    /// and sets `budget_exhausted` when even the minimal response exceeds the ceiling.
    #[test]
    fn a_not_found_answer_respects_max_output_tokens() {
        let tight = bsl_syntax_help("X", Some("Array"), 60).unwrap();
        assert!(
            pair_bytes(&tight) <= 240,
            "{} bytes: {:?}",
            pair_bytes(&tight),
            structured(&tight)
        );
        assert_eq!(structured(&tight)["status"], "not_found");
        assert_eq!(structured(&tight)["unresolved"], "name");
        assert_eq!(structured(&tight)["budget_exhausted"], false);

        let tiny = bsl_syntax_help("X", Some("Array"), 10).unwrap();
        assert_eq!(structured(&tiny)["status"], "not_found");
        assert_eq!(structured(&tiny)["unresolved"], "name");
        assert_eq!(structured(&tiny)["budget_exhausted"], true);
    }

    /// A record set, an object, a manager of an application object: the catalog keeps such
    /// a type only as a pattern over the object's name, and nobody asks for the pattern.
    /// The head in either language and a concrete object name in place of the placeholder
    /// all reach it, and the card names the member as the analyzer resolves it, not by the
    /// truncated `<Имя` the catalog keeps.
    #[test]
    fn a_member_of_a_pattern_type_is_found_by_the_pattern_s_head() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }
        for owner in [
            "РегистрБухгалтерииНаборЗаписей",
            "AccountingRegisterRecordSet",
            "РегистрБухгалтерииНаборЗаписей.РегистрБухгалтерии1",
        ] {
            for member in ["Прочитать", "Read"] {
                let (text, item) = syntax_help_card(member, Some(owner))
                    .unwrap_or_else(|error| panic!("{member} on {owner}: {error:?}"));
                let SyntaxHelpItem::Method { matches } = item else {
                    panic!("{member} on {owner} must be a method card")
                };
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0].name, "Прочитать");
                assert_eq!(matches[0].english_name.as_deref(), Some("Read"));
                assert_eq!(
                    matches[0].owner_type.as_deref(),
                    Some("AccountingRegisterRecordSet.<Accounting register name>")
                );
                assert!(
                    !text.contains("&lt;"),
                    "the card shows the placeholder as written: {text}"
                );
            }
        }
        let (text, property) = syntax_help_card("Отбор", Some("РегистрБухгалтерииНаборЗаписей"))
            .expect("a property of the pattern answers too");
        let SyntaxHelpItem::Property { owner_type, .. } = property else {
            panic!("Отбор must be a property card")
        };
        assert_eq!(
            owner_type.as_deref(),
            Some("AccountingRegisterRecordSet.<Accounting register name>")
        );
        assert!(!text.contains("&lt;"), "the card shows the placeholder as written: {text}");
    }

    /// Without a type, both names of a method have to reach the same types. The catalog writes
    /// the owner into the English name of a pattern type's method, so such types are the ones
    /// that go missing; `Add` checks that they are not lost behind the ordinary ones.
    #[test]
    fn a_method_without_a_type_is_found_by_either_name() {
        let ask = |name: &str| {
            let (text, item) =
                syntax_help_card(name, None).unwrap_or_else(|error| panic!("{name}: {error:?}"));
            let SyntaxHelpItem::Method { matches } = item else {
                panic!("{name} is not a method card")
            };
            (text, matches)
        };
        // One Russian name can stand for several English ones: `СоздатьЭлемент` is `CreateItem`
        // of a catalog and `CreateElement` of a DOM document.
        let owners = |matches: &[SyntaxCallable], english: &str| {
            let named = matches.iter().filter(|m| m.english_name.as_deref() == Some(english));
            named.filter_map(|method| method.owner_type.clone()).collect::<Vec<_>>()
        };
        for (russian, english, owner) in [
            ("НайтиПоКоду", "FindByCode", "CatalogManager.<Catalog name>"),
            ("НайтиПоНаименованию", "FindByDescription", "CatalogManager.<Catalog name>"),
            ("СоздатьЭлемент", "CreateItem", "CatalogManager.<Catalog name>"),
            (
                "ДобавитьПриход",
                "AddReceipt",
                "AccumulationRegisterRecordSet.<Accumulation register name>",
            ),
            ("Добавить", "Add", "AccumulationRegisterRecordSet.<Accumulation register name>"),
        ] {
            let (text, matches) = ask(english);
            let found = owners(&matches, english);

            assert_eq!(found.len(), matches.len(), "{english}: a method of another name");
            assert_eq!(found, owners(&ask(russian).1, english), "{english}");
            assert!(found.iter().any(|found| found == owner), "{english}: {found:?}");
            assert_eq!(owners(&ask(&english.to_uppercase()).1, english), found, "{english}");
            let title = format!("## {owner}.{russian} / {owner}.{english}\n");
            assert!(text.contains(&title), "{english}: no `{title}`");
        }
    }

    /// `list_platform` publishes bare English method names even for pattern types; partial names
    /// and legacy placeholder-prefixed spellings are refused while a full `Owner.Member` opens.
    #[test]
    fn list_platform_publishes_bare_english_method_names_and_parts_are_refused() {
        let listed = list_platform(Some(PlatformReferenceKind::Method), Some("FindByCode"), 6000)
            .expect("list_platform for FindByCode");
        let items = structured(&listed)["items"].as_array().expect("items array");
        assert!(!items.is_empty(), "FindByCode must appear in list_platform");
        assert!(
            items.iter().all(|item| item["english_name"] == "FindByCode"),
            "list_platform must publish bare english_name without owner placeholder: {items:?}"
        );

        let (_, item) = syntax_help_card("CatalogManager.<Catalog name>.FindByCode", None)
            .expect("full Owner.Member spelling opens");
        let SyntaxHelpItem::Method { matches } = item else { panic!("not a method card") };
        assert_eq!(matches[0].owner_type.as_deref(), Some("CatalogManager.<Catalog name>"));

        for part in [
            "ByCode",
            ".FindByCode",
            "FindByCod",
            "&lt;Catalog name&gt;",
            "&lt;Catalog name&gt;.FindByCode",
        ] {
            assert!(syntax_help_card(part, None).is_err(), "{part}");
        }
    }

    /// A pattern type is listed the way it is written in code, and what is listed opens.
    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn list_platform_publishes_pattern_types_without_html_entities() {
        let listed = list_platform(None, None, usize::MAX).unwrap();
        let text = extract_text(&listed);
        assert!(!text.contains("&lt;") && !text.contains("&gt;"), "an entity is left in the text");

        let items = structured(&listed)["items"].as_array().unwrap();
        let shown = |item: &serde_json::Value| {
            ["name", "english_name", "owner"]
                .iter()
                .filter_map(|key| item[*key].as_str())
                .any(|value| value.contains("&lt;") || value.contains("&gt;"))
        };
        assert!(!items.iter().any(shown), "an entity is left in the items");

        // A member may be stored under either name of its type.
        let english_names: std::collections::BTreeMap<_, _> = items
            .iter()
            .filter(|item| item["kind"] == "type")
            .map(|item| (item["name"].as_str().unwrap(), item["english_name"].as_str().unwrap()))
            .collect();
        let mut opened = std::collections::BTreeMap::<&str, usize>::new();
        for item in items {
            let text = |key: &str| item[key].as_str().unwrap();
            let kind = text("kind");
            let owner = match kind {
                "type" if text("name").contains(".<") => None,
                "method" | "property" if text("owner").contains(".<") => Some(text("owner")),
                _ => continue,
            };
            *opened.entry(kind).or_default() += 1;
            // A method hides a property of the same English name, as in any other type.
            let hidden = kind == "property"
                && items.iter().any(|other| {
                    other["kind"] == "method"
                        && other["owner"] == item["owner"]
                        && other["english_name"] == item["english_name"]
                });
            let spellings = [text("name"), text("english_name")];
            for spelling in &spellings[..if hidden { 1 } else { 2 }] {
                let help = bsl_syntax_help(spelling, owner, 50_000).unwrap();
                let card = structured(&help);
                assert_eq!(card["kind"], kind, "{owner:?} {spelling}: {card}");
                for answer in [extract_text(&help), &card.to_string()] {
                    assert!(!answer.contains("&lt;"), "{owner:?} {spelling}: {answer}");
                }
                let card = if kind == "method" { &card["matches"][0] } else { card };
                assert_eq!(card["name"], item["name"], "{owner:?} {spelling}");
                if let Some(owner) = owner {
                    let shown = card["owner_type"].as_str().unwrap();
                    let same_type = shown == owner || english_names.get(owner) == Some(&shown);
                    assert!(same_type, "{owner} {spelling} is answered for {shown}");
                }
            }
        }
        assert_eq!(opened.len(), 3, "types, methods and properties were opened: {opened:?}");

        let pattern = items
            .iter()
            .find(|item| item["kind"] == "type" && item["name"].as_str().unwrap().contains(".<"))
            .unwrap();
        let by_id =
            bsl_syntax_help_by_reference_id(pattern["reference_id"].as_str().unwrap(), 50_000)
                .unwrap();
        assert_eq!(structured(&by_id)["name"], pattern["name"]);

        let escaped = list_platform(
            Some(PlatformReferenceKind::Type),
            Some("AccountingRegisterManager.&lt;Accounting register name&gt;"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&escaped)["total"], 1, "escaped query must keep matching");
        let decoded = list_platform(
            Some(PlatformReferenceKind::Type),
            Some("AccountingRegisterManager.<Accounting register name>"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&decoded)["total"], 1, "decoded query must match");
        let entity_fragment =
            list_platform(Some(PlatformReferenceKind::Type), Some("LT;DOCUMENT NAME"), 6_000)
                .unwrap();
        assert_eq!(
            structured(&entity_fragment)["total"],
            5,
            "substring inside an HTML entity must keep matching"
        );
    }

    #[test]
    fn syntax_help_preserves_exact_property_owner_for_decoded_template_type() {
        let corpus = serde_json::json!({
            "types": [
                {
                    "name": "ДокументОбъект.&lt;Имя документа&gt;",
                    "english_name": "DocumentObject.&lt;Document name&gt;"
                },
                {
                    "name": "ДокументОбъект.&lt;Другой документ&gt;",
                    "english_name": "DocumentObject.&lt;Other document&gt;"
                }
            ],
            "properties": [
                {
                    "id": 1,
                    "type_name": "DocumentObject.&lt;Document name&gt;",
                    "name": "Код",
                    "english_name": "Code"
                },
                {
                    "id": 2,
                    "type_name": "DocumentObject.&lt;Other document&gt;",
                    "name": "Код",
                    "english_name": "Code"
                }
            ]
        });
        let snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
            corpus.to_string().as_bytes(),
            r#"{"schema_version":1,"method_parameter_overrides":[]}"#,
        )
        .unwrap();
        let mut help = bsl_platform::PlatformHelp::missing(
            bsl_platform::PlatformHelpRequest::Unselected,
            "fixture",
        );
        help.snapshot = snapshot;
        let platform: &'static PlatformDataInner =
            Box::leak(Box::new(PlatformDataInner::from_help(help)));
        let second = reference_for_property(platform, &platform.all_properties()[1]);
        let opened =
            super::bsl_syntax_help(platform, &second.name, Some(&second.owner), 6_000).unwrap();
        assert_eq!(structured(&opened)["owner_type"], "DocumentObject.<Other document>");

        let escaped = super::list_platform(
            platform,
            Some(PlatformReferenceKind::Type),
            Some("DocumentObject.&lt;Other document&gt;"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&escaped)["total"], 1);
        let decoded = super::list_platform(
            platform,
            Some(PlatformReferenceKind::Type),
            Some("DocumentObject.<Other document>"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&decoded)["total"], 1);
        let uppercase_escaped = super::list_platform(
            platform,
            Some(PlatformReferenceKind::Type),
            Some("DOCUMENTOBJECT.&LT;OTHER DOCUMENT&GT;"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&uppercase_escaped)["total"], 1);
        let partial_escaped = super::list_platform(
            platform,
            Some(PlatformReferenceKind::Type),
            Some("DOCUMENTOBJECT.&LT"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&partial_escaped)["total"], 2);
        let entity_fragment = super::list_platform(
            platform,
            Some(PlatformReferenceKind::Type),
            Some("LT;OTHER DOCUMENT"),
            6_000,
        )
        .unwrap();
        assert_eq!(structured(&entity_fragment)["total"], 1);
        let entity_suffix =
            super::list_platform(platform, Some(PlatformReferenceKind::Type), Some("gt;"), 6_000)
                .unwrap();
        assert_eq!(structured(&entity_suffix)["total"], 2);
    }

    #[test]
    fn syntax_help_does_not_cross_ambiguous_template_english_name() {
        let corpus = serde_json::json!({
            "types": [
                {
                    "name": "ДокументОбъект.&lt;Имя документа&gt;",
                    "english_name": "DocumentObject.&lt;Document name&gt;"
                },
                {
                    "name": "DocumentObject.&lt;Document name&gt;",
                    "english_name": "DocumentObject.&lt;Other document&gt;"
                }
            ],
            "properties": [
                {
                    "id": 1,
                    "type_name": "DocumentObject.&lt;Document name&gt;",
                    "name": "Код",
                    "english_name": "Code"
                },
                {
                    "id": 2,
                    "type_name": "DocumentObject.&lt;Other document&gt;",
                    "name": "Код",
                    "english_name": "Code"
                }
            ]
        });
        for swap_properties in [false, true] {
            let mut snapshot = bsl_platform::PlatformSnapshot::from_corpus_json_with_overlays(
                corpus.to_string().as_bytes(),
                r#"{"schema_version":1,"method_parameter_overrides":[]}"#,
            )
            .unwrap();
            if swap_properties {
                snapshot.properties.swap(0, 1);
            }
            let mut help = bsl_platform::PlatformHelp::missing(
                bsl_platform::PlatformHelpRequest::Unselected,
                "fixture",
            );
            help.snapshot = snapshot;
            let platform: &'static PlatformDataInner =
                Box::leak(Box::new(PlatformDataInner::from_help(help)));

            let first_owner = "ДокументОбъект.<Имя документа>";
            assert_eq!(platform.get_type_properties(first_owner)[0].id, 1);
            assert_eq!(platform.get_property(first_owner, "Код").unwrap().id, 1);
            let first = super::bsl_syntax_help(platform, "Код", Some(first_owner), 6_000).unwrap();
            assert_eq!(structured(&first)["owner_type"], "DocumentObject.<Document name>");

            let second_owner = "DocumentObject.<Document name>";
            assert_eq!(platform.get_type_properties(second_owner)[0].id, 2);
            assert_eq!(platform.get_property(second_owner, "Код").unwrap().id, 2);
            let second =
                super::bsl_syntax_help(platform, "Код", Some(second_owner), 6_000).unwrap();
            assert_eq!(structured(&second)["owner_type"], "DocumentObject.<Other document>");
        }
    }

    #[test]
    fn xdto_alias_lookup_keeps_method_priority_over_same_named_property() {
        let result = bsl_syntax_help("Write", Some("AccountingRegisterRecordSet"), 6_000).unwrap();
        let card = structured(&result);
        assert_eq!(card["kind"], "method");
        assert_eq!(card["matches"][0]["name"], "Записать");
    }

    /// The pattern is no licence to answer anything: a member the record set does not
    /// have, and a head that is not a pattern's, are still refused.
    #[test]
    fn a_pattern_type_still_refuses_a_member_it_does_not_have() {
        let platform = PlatformDataInner::instance();
        if platform.all_types().is_empty() {
            return;
        }
        assert!(syntax_help_card("Читать", Some("РегистрБухгалтерииНаборЗаписей")).is_err());
        assert!(syntax_help_card("Прочитать", Some("НетТакогоТипа.Имя")).is_err());
        assert!(syntax_help_card("Прочитать", Some("Массив")).is_err());
    }

    #[test]
    fn template_member_lookup_respects_injected_platform_snapshot() {
        let mut help =
            bsl_platform::PlatformHelp::bundled(bsl_platform::PlatformHelpRequest::Auto, None);
        help.snapshot.methods.retain(|m| m.english_name != "FindByCode");
        let custom: &'static PlatformDataInner =
            Box::leak(Box::new(PlatformDataInner::from_help(help)));
        assert!(custom.find_prefixed_method("CatalogManager", "FindByCode").is_none());
        let card =
            super::bsl_syntax_help(custom, "FindByCode", Some("CatalogManager.Товары"), 6000)
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(card["status"], "not_found");
    }
}

/// The cached catalog against the implementation it replaced: `owner_identity` scanning
/// `all_types()`, `platform_references()` rebuilt per call, `list_platform` measuring prefixes by
/// serializing them, and `reference_id` lookup scanning the whole catalog. The `legacy_*`
/// functions are those implementations as they were, so an answer that differs from them is a
/// changed answer.
#[cfg(test)]
mod catalog_equivalence {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn platform_catalog() -> &'static PlatformCatalog {
        super::platform_catalog(PlatformDataInner::instance())
    }

    fn owner_index() -> &'static OwnerIndex {
        super::owner_index(PlatformDataInner::instance())
    }

    fn list_platform(
        kind: Option<PlatformReferenceKind>,
        name: Option<&str>,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        super::list_platform(PlatformDataInner::instance(), kind, name, max_output_tokens)
    }

    fn bsl_syntax_help_by_reference_id(
        reference_id: &str,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        super::bsl_syntax_help_by_reference_id(
            PlatformDataInner::instance(),
            reference_id,
            max_output_tokens,
        )
    }

    fn syntax_help_result(
        text: String,
        item: SyntaxHelpItem,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        super::syntax_help_result(PlatformDataInner::instance(), text, item, max_output_tokens)
    }

    fn legacy_owner_identity(platform: &PlatformDataInner, owner: &str) -> (String, Value) {
        let owner_type = platform
            .all_types()
            .iter()
            .find(|item| item.english_name == owner)
            .or_else(|| platform.all_types().iter().find(|item| item.name == owner));
        match owner_type {
            Some(item) => (
                item.name.to_string(),
                json!([
                    item.name.as_str(),
                    non_empty(item.english_name.as_str()),
                    item.xdto_name.as_deref()
                ]),
            ),
            None => (owner.to_owned(), json!([owner, null, null])),
        }
    }

    fn legacy_reference_for_method(
        platform: &PlatformDataInner,
        item: &bsl_platform::PlatformMethod,
    ) -> PlatformReference {
        let (owner, owner_identity) = legacy_owner_identity(platform, item.type_name.as_str());
        let english_name = non_empty(item.english_name.as_str());
        let signature = callable_identity(
            item.return_type.as_deref(),
            &item.parameters,
            item.variants
                .iter()
                .map(|variant| (variant.variant_name.as_deref(), variant.parameters.as_slice())),
        );
        reference(
            PlatformReferenceKind::Method,
            owner,
            item.name.as_str(),
            english_name.clone(),
            platform.get_method_docs(item.id).and_then(|docs| non_empty(&docs.description)),
            json!(["method", owner_identity, item.name.as_str(), english_name, signature]),
        )
    }

    fn legacy_reference_for_property(
        platform: &PlatformDataInner,
        item: &bsl_platform::PlatformProperty,
    ) -> PlatformReference {
        let (owner, owner_identity) = legacy_owner_identity(platform, item.type_name.as_str());
        let english_name = non_empty(item.english_name.as_str());
        reference(
            PlatformReferenceKind::Property,
            owner,
            item.name.as_str(),
            english_name.clone(),
            platform.get_property_docs(item.id).and_then(|docs| non_empty(&docs.description)),
            json!([
                "property",
                owner_identity,
                item.name.as_str(),
                english_name,
                item.property_types.iter().map(|value| value.as_str()).collect::<Vec<_>>(),
                item.is_readonly
            ]),
        )
    }

    fn legacy_reference_for_constructor(
        platform: &PlatformDataInner,
        item: &bsl_platform::PlatformConstructor,
    ) -> PlatformReference {
        let (owner, owner_identity) = legacy_owner_identity(platform, item.type_name.as_str());
        let signature = callable_identity(
            None,
            &item.parameters,
            std::iter::empty::<(Option<&str>, &[bsl_platform::MethodParam])>(),
        );
        let name = item.variant_name.as_deref().unwrap_or(&signature);
        reference(
            PlatformReferenceKind::Constructor,
            owner,
            name,
            None,
            platform.get_constructor_docs(item.id).and_then(|docs| non_empty(&docs.description)),
            json!(["constructor", owner_identity, name, signature]),
        )
    }

    fn legacy_sort_platform_references(references: &mut [PlatformReference]) {
        references.sort_by_cached_key(|item| {
            (
                item.kind,
                item.owner.to_lowercase(),
                item.name.to_lowercase(),
                item.reference_id.clone(),
            )
        });
    }

    /// Every catalog item with the reference the old code built for it, in construction order.
    fn legacy_targets() -> Vec<(PlatformReference, CatalogTarget)> {
        let platform = PlatformDataInner::instance();
        let mut targets = Vec::new();
        targets.extend(
            platform
                .all_types()
                .iter()
                .enumerate()
                .map(|(index, item)| (reference_for_type(item), CatalogTarget::Type(index))),
        );
        targets.extend(platform.all_methods().iter().enumerate().map(|(index, item)| {
            (legacy_reference_for_method(platform, item), CatalogTarget::Method(index))
        }));
        targets.extend(platform.all_properties().iter().enumerate().map(|(index, item)| {
            (legacy_reference_for_property(platform, item), CatalogTarget::Property(index))
        }));
        targets.extend(platform.all_constructors().iter().enumerate().map(|(index, item)| {
            (legacy_reference_for_constructor(platform, item), CatalogTarget::Constructor(index))
        }));
        targets.extend(platform.all_global_functions().iter().enumerate().map(|(index, item)| {
            (reference_for_global_function(platform, item), CatalogTarget::GlobalFunction(index))
        }));
        targets
    }

    fn legacy_platform_references() -> Vec<PlatformReference> {
        let mut references: Vec<_> =
            legacy_targets().into_iter().map(|(reference, _)| reference).collect();
        legacy_sort_platform_references(&mut references);
        references
    }

    struct Legacy {
        targets: Vec<(PlatformReference, CatalogTarget)>,
        sorted: Vec<PlatformReference>,
    }

    fn legacy() -> &'static Legacy {
        static LEGACY: OnceLock<Legacy> = OnceLock::new();
        LEGACY.get_or_init(|| Legacy {
            targets: legacy_targets(),
            sorted: legacy_platform_references(),
        })
    }

    /// The old `list_platform` over `references` in place of `platform_references()`, so that a
    /// sweep of many arguments does not rebuild the catalog for each.
    fn legacy_list_platform(
        references: &[PlatformReference],
        kind: Option<PlatformReferenceKind>,
        name: Option<&str>,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        let needle = name.map(|q| display_type_name(q).to_lowercase());
        let mut items: Vec<_> = references
            .iter()
            .filter(|item| kind.is_none_or(|kind| item.kind == kind))
            .filter(|item| {
                needle.as_deref().is_none_or(|needle| {
                    item.name.to_lowercase().contains(needle)
                        || item
                            .english_name
                            .as_deref()
                            .is_some_and(|name| name.to_lowercase().contains(needle))
                })
            })
            .cloned()
            .collect();
        legacy_sort_platform_references(&mut items);
        let total = items.len();
        let lines: Vec<_> = items
            .iter()
            .map(|item| {
                if item.owner.is_empty() {
                    format!("{}: {} [{}]", item.kind.as_str(), item.name, item.reference_id)
                } else {
                    format!(
                        "{}: {}.{} [{}]",
                        item.kind.as_str(),
                        item.owner,
                        item.name,
                        item.reference_id
                    )
                }
            })
            .collect();
        let build = |shown: usize| -> Result<CallToolResult, McpError> {
            let exhausted = shown < total;
            let body = serde_json::to_value(ListPlatformResponse {
                action: ListPlatformAction::ListPlatform,
                schema_version: ListPlatformSchemaVersion::V1,
                shown,
                total,
                items: items[..shown].to_vec(),
                budget_exhausted: exhausted,
                budget_hint: exhausted
                    .then(|| "narrow kind/name or increase max_output_tokens".to_owned()),
            })
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            let text = super::listing_text::listing_text(lines[..shown].join("\n"), shown, total);
            Ok(structured_with_text(text, body))
        };
        let full = build(total)?;
        let ceiling = max_output_tokens.saturating_mul(4);
        if serialized_bytes(&full) <= ceiling {
            return Ok(full);
        }
        let (mut low, mut high) = (0usize, total);
        while low < high {
            let mid = (low + high).div_ceil(2);
            if serialized_bytes(&build(mid)?) <= ceiling {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        build(low)
    }

    fn legacy_bsl_syntax_help_by_reference_id(
        reference_id: &str,
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        let platform = PlatformDataInner::instance();
        let card = platform
            .all_types()
            .iter()
            .find(|item| reference_for_type(item).reference_id == reference_id)
            .map(|item| type_card(platform, item))
            .or_else(|| {
                platform
                    .all_methods()
                    .iter()
                    .find(|item| {
                        legacy_reference_for_method(platform, item).reference_id == reference_id
                    })
                    .map(|item| method_card(platform, item))
            })
            .or_else(|| {
                platform
                    .all_properties()
                    .iter()
                    .find(|item| {
                        legacy_reference_for_property(platform, item).reference_id == reference_id
                    })
                    .map(|item| property_card(platform, item))
            })
            .or_else(|| {
                platform
                    .all_constructors()
                    .iter()
                    .find(|item| {
                        legacy_reference_for_constructor(platform, item).reference_id
                            == reference_id
                    })
                    .map(|item| constructor_card(platform, item))
            })
            .or_else(|| {
                platform
                    .all_global_functions()
                    .iter()
                    .find(|item| {
                        reference_for_global_function(platform, item).reference_id == reference_id
                    })
                    .map(|item| {
                        (
                            format_global_function(platform, item),
                            SyntaxHelpItem::GlobalFunction {
                                function: callable_from_global_function(platform, item),
                            },
                        )
                    })
            });
        match card {
            Some((text, item)) => syntax_help_result(text, item, max_output_tokens),
            None => syntax_help_not_found(
                SyntaxHelpUnresolved::ReferenceId,
                Some(reference_id),
                None,
                None,
                max_output_tokens,
            ),
        }
    }

    /// The answer as a client receives it: text block and `structuredContent` together.
    fn wire(result: Result<CallToolResult, McpError>) -> String {
        serde_json::to_string(&result.expect("the call answers")).expect("a result serializes")
    }

    fn structured_field<'a>(result: &'a CallToolResult, field: &str) -> &'a Value {
        &result.structured_content.as_ref().expect("structured content")[field]
    }

    #[test]
    fn the_legacy_catalog_is_the_cached_one_in_order_and_content() {
        let cached: Vec<_> =
            platform_catalog().entries.iter().map(|entry| &entry.reference).collect();
        let legacy = &legacy().sorted;
        assert!(!legacy.is_empty(), "the built-in catalog is not empty");
        assert_eq!(cached.len(), legacy.len());
        for (position, (cached, legacy)) in cached.iter().zip(legacy).enumerate() {
            assert_eq!(*cached, legacy, "catalog position {position}");
        }
    }

    /// Owners are resolved by an exact index, first type wins. Its cells are owners the catalog
    /// has: every name a member carries, every type's own two names, an unknown name and the
    /// empty one.
    #[test]
    fn owner_identity_matches_the_scan_for_every_owner_the_catalog_names() {
        let platform = PlatformDataInner::instance();
        let mut owners: HashSet<&str> = ["", "НетТакогоТипа", "NoSuchType"].into_iter().collect();
        owners.extend(platform.all_methods().iter().map(|item| item.type_name.as_str()));
        owners.extend(platform.all_properties().iter().map(|item| item.type_name.as_str()));
        owners.extend(platform.all_constructors().iter().map(|item| item.type_name.as_str()));
        for item in platform.all_types() {
            owners.insert(item.name.as_str());
            owners.insert(item.english_name.as_str());
        }
        assert!(owners.len() > 1_000, "the sweep reaches the catalog, not a corner of it");
        for owner in owners {
            assert_eq!(
                owner_identity(platform, owner),
                legacy_owner_identity(platform, owner),
                "owner {owner:?}",
            );
        }
    }

    /// The members whose owner's English name is shared by two types are where the scan and a
    /// case-folding `get_type()` part ways, so the equality below is only worth something when
    /// they exist and the folded lookup really answers them differently.
    #[test]
    fn every_member_keeps_its_reference_id_including_owners_with_a_shared_english_name() {
        let platform = PlatformDataInner::instance();
        let mut types_per_english_name: HashMap<&str, usize> = HashMap::new();
        for item in platform.all_types() {
            *types_per_english_name.entry(item.english_name.as_str()).or_default() += 1;
        }
        let shared: HashSet<&str> = types_per_english_name
            .into_iter()
            .filter_map(|(name, count)| (count >= 2).then_some(name))
            .collect();
        if !shared.is_empty() {
            let members_of_shared_owner = platform
                .all_methods()
                .iter()
                .map(|item| item.type_name.as_str())
                .chain(platform.all_properties().iter().map(|item| item.type_name.as_str()))
                .chain(platform.all_constructors().iter().map(|item| item.type_name.as_str()))
                .filter(|owner| shared.contains(owner))
                .count();
            assert!(
                members_of_shared_owner > 0,
                "the catalog has members of a shared English name"
            );

            let folded_lookup_differs = shared.iter().any(|owner| {
                let scanned = platform.all_types().iter().find(|item| item.english_name == *owner);
                let folded = platform.get_type(owner);
                scanned.map(|item| &item.name) != folded.map(|item| &item.name)
            });
            assert!(folded_lookup_differs, "a lookup through get_type() would name another owner");
        }

        let cached = &platform_catalog().entries;
        let legacy = &legacy().sorted;
        assert_eq!(cached.len(), legacy.len());
        let differing: Vec<_> = cached
            .iter()
            .zip(legacy)
            .filter(|(cached, legacy)| cached.reference.reference_id != legacy.reference_id)
            .map(|(_, legacy)| legacy.reference_id.as_str())
            .take(5)
            .collect();
        assert!(differing.is_empty(), "reference ids changed: {differing:?}");
    }

    #[test]
    fn the_catalog_is_derived_once_per_process() {
        assert!(std::ptr::eq(platform_catalog(), platform_catalog()));
        assert!(std::ptr::eq(owner_index(), owner_index()));
    }

    #[test]
    fn the_first_target_of_a_repeated_reference_id_wins() {
        let index = index_reference_ids([
            ("a".to_owned(), CatalogTarget::Method(3)),
            ("b".to_owned(), CatalogTarget::Type(0)),
            ("a".to_owned(), CatalogTarget::Method(1)),
            ("a".to_owned(), CatalogTarget::Property(2)),
            ("b".to_owned(), CatalogTarget::Type(7)),
        ]);
        assert_eq!(index.len(), 2);
        assert_eq!(index["a"], CatalogTarget::Method(3));
        assert_eq!(index["b"], CatalogTarget::Type(0));
    }

    /// For every `reference_id` the old code could be asked, the index names the item a scan of
    /// the catalog finds first. An id repeated inside one kind is the case where "first" and
    /// "last" differ; the kinds cannot repeat each other's ids (the id starts with its kind).
    #[test]
    fn the_index_names_the_item_a_linear_scan_finds_for_every_reference_id() {
        let targets = &legacy().targets;
        let index = &platform_catalog().by_reference_id;
        let mut seen: HashSet<&str> = HashSet::new();
        for (position, (reference, target)) in targets.iter().enumerate() {
            let id = reference.reference_id.as_str();
            assert!(id.starts_with(&format!("{}:", reference.kind.as_str())), "{id}");
            let first = if seen.insert(id) {
                *target
            } else {
                targets[..position]
                    .iter()
                    .find(|(earlier, _)| earlier.reference_id == id)
                    .map(|(_, earlier)| *earlier)
                    .expect("a repeated id has an earlier holder")
            };
            assert_eq!(index.get(id), Some(&first), "{id}");
        }
        assert_eq!(index.len(), seen.len(), "the index holds no id the catalog lacks");
    }

    #[test]
    fn syntax_help_by_reference_id_matches_the_scan() {
        let platform = PlatformDataInner::instance();
        let targets = &legacy().targets;
        let mut shared_english_name: HashMap<&str, usize> = HashMap::new();
        for item in platform.all_types() {
            *shared_english_name.entry(item.english_name.as_str()).or_default() += 1;
        }
        let owned_by_shared_name =
            |type_name: &str| shared_english_name.get(type_name).is_some_and(|&count| count >= 2);
        let owner_of = |target: &CatalogTarget| match *target {
            CatalogTarget::Method(index) => Some(platform.all_methods()[index].type_name.as_str()),
            CatalogTarget::Property(index) => {
                Some(platform.all_properties()[index].type_name.as_str())
            }
            CatalogTarget::Constructor(index) => {
                Some(platform.all_constructors()[index].type_name.as_str())
            }
            CatalogTarget::Type(_) | CatalogTarget::GlobalFunction(_) => None,
        };

        let mut ids: Vec<&str> = vec!["type::missing~deadbeef", "method:Нет:Нет~00"];
        for kind in [
            PlatformReferenceKind::Type,
            PlatformReferenceKind::Method,
            PlatformReferenceKind::Property,
            PlatformReferenceKind::Constructor,
            PlatformReferenceKind::GlobalFunction,
        ] {
            let of_kind: Vec<_> =
                targets.iter().filter(|(reference, _)| reference.kind == kind).collect();
            ids.push(of_kind.first().expect("every kind has an item").0.reference_id.as_str());
            ids.push(of_kind.last().expect("every kind has an item").0.reference_id.as_str());
        }
        let homonyms = targets
            .iter()
            .filter(|(reference, _)| {
                reference.kind == PlatformReferenceKind::Type && reference.name == "ЭлементыФормы"
            })
            .count();
        assert!(homonyms >= 2, "ЭлементыФормы is the type name two types share");
        ids.extend(
            targets
                .iter()
                .filter(|(reference, _)| {
                    reference.kind == PlatformReferenceKind::Type
                        && reference.name == "ЭлементыФормы"
                })
                .map(|(reference, _)| reference.reference_id.as_str()),
        );
        let of_shared_owner: Vec<_> = targets
            .iter()
            .filter(|(_, target)| owner_of(target).is_some_and(owned_by_shared_name))
            .map(|(reference, _)| reference.reference_id.as_str())
            .collect();
        ids.extend(of_shared_owner);

        for id in ids {
            for budget in [6_000, 100] {
                assert_eq!(
                    wire(bsl_syntax_help_by_reference_id(id, budget)),
                    wire(legacy_bsl_syntax_help_by_reference_id(id, budget)),
                    "{id} at {budget} tokens",
                );
            }
        }
    }

    fn list_platform_matches_for(
        legacy: &[PlatformReference],
        kind: Option<PlatformReferenceKind>,
        name: Option<&str>,
        budget: usize,
    ) {
        assert_eq!(
            wire(list_platform(kind, name, budget)),
            wire(legacy_list_platform(legacy, kind, name, budget)),
            "kind {kind:?}, name {name:?}, {budget} tokens",
        );
    }

    #[test]
    fn list_platform_matches_legacy() {
        let legacy = &legacy().sorted;
        for kind in [None, Some(PlatformReferenceKind::Method), Some(PlatformReferenceKind::Type)] {
            for name in [None, Some("добав"), Some("array"), Some("\"")] {
                for budget in [0, 1, 100, 1_000, 6_000, 50_000, usize::MAX] {
                    list_platform_matches_for(legacy, kind, name, budget);
                }
            }
        }
    }

    /// The unfiltered catalog does not fit the default budget, so the default answer is a
    /// cut one; and the budgets that separate a prefix from the whole are met in the sweep.
    #[test]
    fn list_platform_matrix_reaches_both_a_cut_and_a_whole_answer() {
        let cut = list_platform(None, None, 6_000).unwrap();
        assert_eq!(structured_field(&cut, "budget_exhausted"), &json!(true));
        assert!(structured_field(&cut, "shown").as_u64().unwrap() > 0);
        let whole =
            list_platform(Some(PlatformReferenceKind::Type), Some("массив"), usize::MAX).unwrap();
        assert_eq!(structured_field(&whole, "budget_exhausted"), &json!(false));
        assert!(structured_field(&whole, "total").as_u64().unwrap() > 0);
    }

    /// Every budget from nothing to the whole answer, over a slice of the real catalog small
    /// enough to run the old search at each of them.
    #[test]
    fn list_platform_matches_legacy_at_every_budget_over_a_real_slice() {
        let legacy = &legacy().sorted;
        let kind = Some(PlatformReferenceKind::GlobalFunction);
        let name = Some("сообщ");
        let whole = legacy_list_platform(legacy, kind, name, usize::MAX).unwrap();
        let total = structured_field(&whole, "total").as_u64().unwrap();
        assert!((2..=40).contains(&total), "the slice stays sweepable: {total} items");
        let mut shown_values = HashSet::new();
        for budget in 0..=serialized_bytes(&whole) / 4 + 1 {
            let expected = legacy_list_platform(legacy, kind, name, budget).unwrap();
            shown_values.insert(structured_field(&expected, "shown").as_u64().unwrap());
            assert_eq!(
                wire(list_platform(kind, name, budget)),
                serde_json::to_string(&expected).unwrap(),
                "{budget} tokens",
            );
        }
        assert_eq!(shown_values.len() as u64, total + 1, "the sweep cuts the slice at every size");
    }

    /// Items whose escaped text is not its raw text: quotes, backslashes, controls that JSON
    /// writes as two bytes and as six, and characters it leaves alone.
    const AWKWARD: &[&str] = &[
        "plain",
        "кавычки \"внутри\"",
        "back\\slash",
        "tab\tand\nnewline",
        "cr\rlf",
        "bell\u{7}",
        "low\u{1}\u{1f}controls",
        "bs\u{8}ff\u{c}",
        "del\u{7f}",
        "sep\u{2028}\u{2029}",
        "эмодзи😀",
        "mixed \"\\\n\t\u{0}",
    ];

    fn awkward(seed: usize) -> &'static str {
        AWKWARD[seed % AWKWARD.len()]
    }

    fn synthetic_references(count: usize) -> Vec<PlatformReference> {
        let kinds = [
            PlatformReferenceKind::Type,
            PlatformReferenceKind::Method,
            PlatformReferenceKind::Property,
            PlatformReferenceKind::Constructor,
            PlatformReferenceKind::GlobalFunction,
        ];
        let mut references: Vec<_> = (0..count)
            .map(|index| {
                let kind = kinds[index % kinds.len()];
                let owner = match kind {
                    PlatformReferenceKind::Type | PlatformReferenceKind::GlobalFunction => {
                        String::new()
                    }
                    _ => awkward(index).to_owned(),
                };
                let name = format!("{}{index:02}", awkward(index * 7 + 3));
                let english_name = (index % 3 != 0).then(|| awkward(index * 5 + 1).to_owned());
                let description = (index % 2 == 0).then(|| awkward(index * 11 + 2).repeat(3));
                let mut item = reference(
                    kind,
                    owner.clone(),
                    &name,
                    english_name.clone(),
                    description,
                    json!([index, owner, name, english_name]),
                );
                if index % 4 == 1 {
                    item.reference_id = format!("{}~\"\\{index}\n", awkward(index));
                }
                item
            })
            .collect();
        legacy_sort_platform_references(&mut references);
        references
    }

    /// `list_platform` after the catalog is chosen: the shown count from sizes measured once, the
    /// answer assembled once.
    fn list_over(
        entries: &[CatalogEntry],
        max_output_tokens: usize,
    ) -> Result<CallToolResult, McpError> {
        let entries: Vec<&CatalogEntry> = entries.iter().collect();
        let shown = shown_within_budget(&entries, max_output_tokens.saturating_mul(4))?;
        list_platform_response(
            entries[..shown].iter().map(|entry| entry.reference.clone()).collect(),
            shown,
            entries.len(),
            entries[..shown].iter().map(|entry| entry.line.as_str()).collect::<Vec<_>>().join("\n"),
        )
    }

    /// The shown count of an answer is the one the old search over real serializations picks, at
    /// every budget, over items that JSON escapes unevenly.
    #[test]
    fn shown_within_budget_matches_the_search_over_serializations_at_every_budget() {
        let escaped_longer =
            |text: &str| serde_json::to_string(text).unwrap().len() - 2 > text.len();
        let sample = synthetic_references(40);
        assert!(
            sample.iter().any(|item| escaped_longer(&item.name))
                && sample.iter().any(|item| escaped_longer(&item.owner))
                && sample.iter().any(|item| item.reference_id.contains('"'))
                && sample.iter().any(|item| item.reference_id.contains('\\')),
            "the sample has text that escaping lengthens, in the names, owners and ids",
        );
        for count in [0, 1, 2, 3, 40] {
            let references = synthetic_references(count);
            let entries: Vec<_> =
                references.iter().cloned().map(|r| CatalogEntry::new(r, Vec::new())).collect();
            let whole = legacy_list_platform(&references, None, None, usize::MAX).unwrap();
            let mut shown_values = HashSet::new();
            for budget in 0..=serialized_bytes(&whole) / 4 + 1 {
                let expected = legacy_list_platform(&references, None, None, budget).unwrap();
                shown_values.insert(structured_field(&expected, "shown").as_u64().unwrap());
                assert_eq!(
                    wire(list_over(&entries, budget)),
                    serde_json::to_string(&expected).unwrap(),
                    "{count} items at {budget} tokens",
                );
            }
            assert_eq!(
                shown_values.len(),
                count + 1,
                "{count} items: the sweep stops the old search at every prefix length",
            );
        }
    }

    // The three tests below ask the built-in catalog what the corpus-gated tests of
    // `tests` ask the help corpus: every kind opens by its exact id, homonymous types open
    // different cards, a method and a property of one name and overloaded constructors open
    // the cards of their own kind. They run without the corpus.

    fn card_of(reference: &PlatformReference) -> CallToolResult {
        bsl_syntax_help_by_reference_id(&reference.reference_id, 50_000).unwrap()
    }

    #[test]
    fn every_catalog_kind_opens_by_exact_reference_id_on_the_built_in_catalog() {
        let entries = &platform_catalog().entries;
        for (kind, expected) in [
            (PlatformReferenceKind::Type, "type"),
            (PlatformReferenceKind::Method, "method"),
            (PlatformReferenceKind::Property, "property"),
            (PlatformReferenceKind::Constructor, "constructor"),
            (PlatformReferenceKind::GlobalFunction, "global_function"),
        ] {
            let reference = entries
                .iter()
                .map(|entry| &entry.reference)
                .find(|item| item.kind == kind)
                .unwrap_or_else(|| panic!("missing {expected} reference"));
            let result = card_of(reference);
            assert_eq!(structured_field(&result, "kind"), expected, "{}", reference.reference_id);
            assert_eq!(structured_field(&result, "schema_version"), "3");
        }

        let missing = bsl_syntax_help_by_reference_id("type::missing~deadbeef", 6000).unwrap();
        assert_eq!(structured_field(&missing, "status"), "not_found");
    }

    #[test]
    fn homonymous_type_ids_open_distinct_cards_on_the_built_in_catalog() {
        let references: Vec<_> = platform_catalog()
            .entries
            .iter()
            .map(|entry| &entry.reference)
            .filter(|item| item.kind == PlatformReferenceKind::Type && item.name == "ЭлементыФормы")
            .collect();
        assert_eq!(references.len(), 2);
        let first = card_of(references[0]);
        let second = card_of(references[1]);
        assert_ne!(first.structured_content, second.structured_content);
    }

    #[test]
    fn method_property_collisions_and_constructor_overloads_open_their_own_cards_on_the_built_in_catalog(
    ) {
        let references: Vec<_> =
            platform_catalog().entries.iter().map(|entry| &entry.reference).collect();
        let property = references
            .iter()
            .find(|property| {
                property.kind == PlatformReferenceKind::Property
                    && references.iter().any(|method| {
                        method.kind == PlatformReferenceKind::Method
                            && method.owner == property.owner
                            && method.name == property.name
                    })
            })
            .expect("the built-in catalog contains a method/property collision");
        let method = references
            .iter()
            .find(|method| {
                method.kind == PlatformReferenceKind::Method
                    && method.owner == property.owner
                    && method.name == property.name
            })
            .unwrap();
        assert_ne!(method.reference_id, property.reference_id);
        for (reference, kind) in [(method, "method"), (property, "property")] {
            assert_eq!(structured_field(&card_of(reference), "kind"), kind);
        }

        let mut constructors_by_owner = std::collections::BTreeMap::<_, Vec<_>>::new();
        for constructor in
            references.iter().filter(|item| item.kind == PlatformReferenceKind::Constructor)
        {
            constructors_by_owner.entry(&constructor.owner).or_default().push(constructor);
        }
        let variants = constructors_by_owner
            .into_values()
            .find(|variants| variants.len() > 1)
            .expect("the built-in catalog contains constructor overloads");
        assert_ne!(variants[0].reference_id, variants[1].reference_id);
        let first = card_of(variants[0]);
        let second = card_of(variants[1]);
        assert_eq!(structured_field(&first, "kind"), "constructor");
        assert_eq!(structured_field(&second, "kind"), "constructor");
        assert_ne!(first.structured_content, second.structured_content);
    }
}
