//! The optional description of an ORDINARY form's dialog - `Ext/Form/Form.json`.
//!
//! An ordinary (non-managed) form has no `Ext/Form.xml`: its dialog lives in the
//! binary `Ext/Form.bin`, and the configurator export writes nothing readable next
//! to it. A tool that can read that container may describe the dialog in a JSON
//! file next to the extracted module: the named controls, the form attributes and
//! the procedures the form binds to events. The format is documented in
//! `docs/configuration/ordinary-form-sidecar.md`; this module is its only reader.
//!
//! The reader takes only what the analyzer uses and ignores every other key, so a
//! producer may add fields freely. The format only grows: a newer `schema` adds
//! fields and never changes the meaning of one the reader uses (a breaking change
//! needs a different file name), so any valid version is read. What the reader will
//! not do is guess: an invalid version, an unparsable file, or one older than
//! `Form.bin` is left unread, and the form falls back to what its descriptor alone
//! says (see [`Form::ordinary_without_dialog`]). A fingerprinted sidecar must match
//! the container's bytes. Legacy sidecars retain their modification-time check.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use stdx::case::CaseExt;

use crate::enums::FormType;
use crate::error::{MetadataError, Result};
use crate::form::{Form, FormAttribute, FormElement, FormElementKind, FormEventHandler};
use crate::metadata_object::{AttributeType, MdoType};

/// The `event_type` given to a `boundHandlers` entry no event map names: the
/// sidecar says the procedure is bound, not to which event.
pub const BOUND_HANDLER_EVENT: &str = "Привязка";

/// Why a sidecar next to an ordinary form module was left unread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarRejection {
    /// The file could not be read.
    Unreadable(String),
    /// The text is not JSON of the expected shape.
    Malformed(String),
    /// `schema` is not an integer from 1 (as written in the file).
    InvalidSchema(String),
    /// `Ext/Form.bin` was modified after the sidecar was written.
    Stale,
    Fingerprint(String),
}

impl std::fmt::Display for SidecarRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SidecarRejection::Unreadable(e) => write!(f, "cannot read the file: {e}"),
            SidecarRejection::Malformed(e) => write!(f, "invalid JSON: {e}"),
            SidecarRejection::InvalidSchema(v) => {
                write!(f, "schema {v} is not a version (an integer from 1)")
            }
            SidecarRejection::Stale => write!(f, "binary form dialog is newer than the sidecar"),
            SidecarRejection::Fingerprint(reason) => write!(f, "source fingerprint: {reason}"),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Sidecar {
    /// Version of the format; absent = 1. Kept raw so that an invalid value is
    /// reported as such rather than as malformed JSON.
    #[serde(deserialize_with = "deserialize_schema")]
    schema: Option<serde_json::Value>,
    form: SidecarForm,
    attributes: Vec<SidecarAttribute>,
    controls: Vec<SidecarControl>,
    #[serde(rename = "inspectionLimitations")]
    inspection_limitations: Vec<String>,
}

// A present null is an invalid version, not the absent version's default.
fn deserialize_schema<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SidecarForm {
    name: String,
    /// Events of the form itself and of its extension, event -> procedure. `None`
    /// in version 1 means the version predates the key, not that nothing is bound.
    handlers: Option<BTreeMap<String, String>>,
    /// Every procedure the form binds anywhere (version 2+): a superset of the
    /// event maps that also covers command-bar and menu buttons, which have no
    /// name in the dialog and so are not controls.
    #[serde(rename = "boundHandlers")]
    bound_handlers: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SidecarAttribute {
    name: String,
    /// The readable 1C type (`ОтчетОбъект.ОтчетДиаграмма`), schema 14+; absent before.
    #[serde(rename = "type")]
    type_name: Option<String>,
    /// Set on the form's main attribute only, schema 14+.
    main: bool,
    /// The type already structured by the producer, where it emits one. Preferred
    /// over `type_name`: it needs no mapping, so it cannot lose a case the mapping
    /// does not know.
    attr_type: Option<AttributeType>,
    /// The producer's own spelling of `main`. Either spelling marks the main attribute.
    is_main: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SidecarControl {
    kind: String,
    id: u32,
    name: Option<String>,
    #[serde(rename = "dataPath")]
    data_path: Option<String>,
    handlers: Option<BTreeMap<String, String>>,
    children: Vec<SidecarControl>,
    columns: Vec<SidecarColumn>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SidecarColumn {
    handlers: Option<BTreeMap<String, String>>,
}

fn is_designer_sidecar_layout(sidecar_path: &Path) -> bool {
    use bsl_conventions::{conventional_of, ConventionalName};
    let Some(form_dir) = sidecar_path.parent() else {
        return false;
    };
    let form_name = form_dir.file_name().and_then(|n| n.to_str());
    let ext_name = form_dir.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str());
    form_name.is_some_and(|n| conventional_of(n) == Some(ConventionalName::Form))
        && ext_name.is_some_and(|n| conventional_of(n) == Some(ConventionalName::Ext))
}

/// Reads the sidecar at `sidecar_path` for the ordinary form `form_name`, unless
/// its paired binary dialog (`Ext/Form.bin` in Designer or `Form.oform` in EDT)
/// is newer than it or fails fingerprint verification.
pub fn read_ordinary_form_sidecar(
    sidecar_path: &Path,
    form_name: &str,
) -> std::result::Result<Form, SidecarRejection> {
    let is_edt = !is_designer_sidecar_layout(sidecar_path);
    read_ordinary_form_sidecar_in(
        sidecar_path,
        form_name,
        is_edt,
        &bsl_conventions::RealFs,
        &mut |p| stdx::read_gate::read_to_string(p),
        None,
    )
}

/// Whether the binary dialog paired with `sidecar_path` (`Ext/Form.bin` in Designer
/// or sibling `Form.oform` in EDT) has a modification time strictly newer than
/// `sidecar_mtime_ns`. Used by workspace drift fingerprinting.
pub fn ordinary_sidecar_is_stale_at(sidecar_path: &Path, sidecar_mtime_ns: u128) -> bool {
    let is_edt = !is_designer_sidecar_layout(sidecar_path);
    let Some(binary) = find_ordinary_form_binary_in(sidecar_path, is_edt, &bsl_conventions::RealFs)
    else {
        return false;
    };
    std::fs::metadata(binary)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|age| age.as_nanos() > sidecar_mtime_ns)
}

/// Return the companion `Form.json` sidecar path for a binary ordinary form dialog
/// (`Ext/Form.bin` -> `Ext/Form/Form.json` in Designer, `Form.oform` -> sibling `Form.json`
/// in EDT), or `None` if `path` is not an ordinary form binary.
pub fn ordinary_binary_companion_sidecar(path: &Path) -> Option<std::path::PathBuf> {
    use bsl_conventions::{conventional_of, ConventionalName};
    let file = path.file_name().and_then(|n| n.to_str())?;
    let parent = path.parent()?;
    match conventional_of(file)? {
        ConventionalName::FormBin => {
            let ext = parent.file_name().and_then(|n| n.to_str())?;
            (conventional_of(ext) == Some(ConventionalName::Ext)).then(|| {
                parent
                    .join(ConventionalName::Form.canonical())
                    .join(ConventionalName::FormJson.canonical())
            })
        }
        ConventionalName::FormOform => Some(parent.join(ConventionalName::FormJson.canonical())),
        _ => None,
    }
}

/// Locate the actual on-disk companion `Form.json` sidecar for a binary ordinary form
/// dialog (`Ext/Form.bin` -> `Ext/Form/Form.json`, `Form.oform` -> sibling `Form.json`),
/// preserving the stored filename spelling on disk (e.g. `FORM.JSON` on Linux).
pub fn find_ordinary_binary_companion_sidecar(path: &Path) -> Option<std::path::PathBuf> {
    find_ordinary_binary_companion_sidecar_in(path, &bsl_conventions::RealFs)
}

pub fn find_ordinary_binary_companion_sidecar_in(
    path: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<std::path::PathBuf> {
    use bsl_conventions::{conventional_of, ConventionalName};
    let file = path.file_name().and_then(|n| n.to_str())?;
    let parent = path.parent()?;
    match conventional_of(file)? {
        ConventionalName::FormBin => {
            let ext = parent.file_name().and_then(|n| n.to_str())?;
            (conventional_of(ext) == Some(ConventionalName::Ext)).then(|| {
                bsl_conventions::resolve_stored_chain_ci_in(
                    tree,
                    parent,
                    &[ConventionalName::Form.canonical(), ConventionalName::FormJson.canonical()],
                )
            })?
        }
        ConventionalName::FormOform => bsl_conventions::find_stored_child_ci_in(
            tree,
            parent,
            ConventionalName::FormJson.canonical(),
        ),
        _ => None,
    }
}

#[allow(clippy::type_complexity, reason = "borrowed reader callbacks, spelled once per signature")]
pub(crate) fn read_ordinary_form_sidecar_in(
    sidecar_path: &Path,
    form_name: &str,
    is_edt: bool,
    tree: &dyn bsl_conventions::DirTree,
    read_text: &mut dyn FnMut(&Path) -> std::io::Result<String>,
    binary_fp: Option<
        &dyn Fn(&Path) -> Option<Option<crate::inspection_sources::BinaryFingerprint>>,
    >,
) -> std::result::Result<Form, SidecarRejection> {
    let json = read_text(sidecar_path).map_err(|e| SidecarRejection::Unreadable(e.to_string()))?;
    let source: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}'))
        .map_err(|e| SidecarRejection::Malformed(e.to_string()))?;
    if source.pointer("/source/sha256").is_some() {
        let binary_label = if is_edt {
            bsl_conventions::ConventionalName::FormOform.canonical()
        } else {
            bsl_conventions::ConventionalName::FormBin.canonical()
        };
        let binary = find_ordinary_form_binary_in(sidecar_path, is_edt, tree)
            .ok_or_else(|| SidecarRejection::Fingerprint(format!("{binary_label} unavailable")))?;
        let snapshot_fp = binary_fp.and_then(|lookup| lookup(&binary));
        let sha256 = match snapshot_fp {
            Some(Some(fp)) if !fp.sha256.is_empty() => fp.sha256,
            Some(_) => {
                return Err(SidecarRejection::Fingerprint(format!("{binary_label} unavailable")))
            }
            None => {
                let fp = crate::inspection_sources::binary_fingerprint(&binary)
                    .map_err(|e| SidecarRejection::Fingerprint(e.to_string()))?;
                if fp.sha256.is_empty() {
                    return Err(SidecarRejection::Fingerprint(format!(
                        "{binary_label} unavailable"
                    )));
                }
                fp.sha256
            }
        };
        super::form_inspection::validate_sidecar_fingerprint(&source, Some(&sha256))
            .map_err(|e| SidecarRejection::Fingerprint(e.to_string()))?;
    } else {
        let stale = if let Some(lookup) = binary_fp {
            find_ordinary_form_binary_in(sidecar_path, is_edt, tree).is_some_and(|binary| {
                match lookup(&binary) {
                    Some(Some(fp)) => fp.legacy_sidecar_stale.unwrap_or(false),
                    Some(None) => false,
                    None => is_stale_in(sidecar_path, is_edt, tree),
                }
            })
        } else {
            is_stale_in(sidecar_path, is_edt, tree)
        };
        if stale {
            return Err(SidecarRejection::Stale);
        }
    }
    let mut form = parse_sidecar(&json, form_name)?;
    form.edt_layout = is_edt;
    Ok(form)
}

/// Locate the binary ordinary form dialog paired with `sidecar_path` for its exact format:
/// EDT places `Form.oform` beside `Form.json`; Designer places `Form.bin` in the parent `Ext/`.
fn find_ordinary_form_binary_in(
    sidecar_path: &Path,
    is_edt: bool,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<std::path::PathBuf> {
    let dir = sidecar_path.parent()?;
    if is_edt {
        bsl_conventions::find_child_ci_in(
            tree,
            dir,
            bsl_conventions::ConventionalName::FormOform.canonical(),
        )
    } else {
        dir.parent().and_then(|ext| {
            bsl_conventions::find_child_ci_in(
                tree,
                ext,
                bsl_conventions::ConventionalName::FormBin.canonical(),
            )
        })
    }
}

/// Whether the dialog the sidecar describes changed after the sidecar was written.
/// A missing `Form.bin`/`Form.oform` or an unavailable modification time proves nothing, and
/// equal times count as fresh: a producer writes both files in one pass.
fn is_stale_in(sidecar_path: &Path, is_edt: bool, tree: &dyn bsl_conventions::DirTree) -> bool {
    let Some(form_bin) = find_ordinary_form_binary_in(sidecar_path, is_edt, tree) else {
        return false;
    };
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    match (modified(&form_bin), modified(sidecar_path)) {
        (Some(dialog), Some(sidecar)) => dialog > sidecar,
        _ => false,
    }
}

/// Parses the sidecar text into an ordinary [`Form`]. `form_name` is the name
/// from the path (`Forms/<Name>/...`), used when the file carries none.
pub fn parse_ordinary_form_sidecar(json: &str, form_name: &str) -> Result<Form> {
    parse_sidecar(json, form_name)
        .map_err(|e| MetadataError::InvalidFormat(format!("form sidecar: {e}")))
}

fn parse_sidecar(json: &str, form_name: &str) -> std::result::Result<Form, SidecarRejection> {
    let _span = tracing::debug_span!("parse_ordinary_form_sidecar").entered();

    let sidecar: Sidecar = serde_json::from_str(json.trim_start_matches('\u{feff}'))
        .map_err(|e| SidecarRejection::Malformed(e.to_string()))?;

    let schema = match &sidecar.schema {
        None => 1,
        Some(value) => match value.as_u64() {
            Some(version) if version >= 1 => version,
            _ => return Err(SidecarRejection::InvalidSchema(value.to_string())),
        },
    };

    let name = if sidecar.form.name.is_empty() { form_name.to_string() } else { sidecar.form.name };
    let mut form = Form::new(name, FormType::Ordinary, uuid::Uuid::nil());
    form.ordinary_dialog_known = true;
    form.ordinary_bindings_known =
        !sidecar.inspection_limitations.iter().any(|reason| reason == "event_bindings_unread");
    let attribute_types_unread =
        sidecar.inspection_limitations.iter().any(|reason| reason == "attribute_types_unread");

    form.attributes = sidecar
        .attributes
        .into_iter()
        .filter(|attr| !attr.name.is_empty())
        .map(|attr| {
            let is_main = attr.is_main || attr.main;
            let object_type = attr.type_name.as_deref().and_then(object_type_of);
            // `object_type_of` accepts only applied-object prefixes (`<Вид>Объект.<Имя>`),
            // so `is_object` distinguishes an object from a reference even on non-main
            // attributes. Other sidecar `type` fallbacks (e.g. `<Регистр>НаборЗаписей`)
            // remain main-only because their `Ref` encoding has no separate non-main flag.
            let (attr_type, is_object) = match attr.attr_type {
                Some(explicit) => {
                    let is_object = matches!(
                        (&explicit, &object_type),
                        (
                            AttributeType::Ref { mdo_type: em, name: en },
                            Some(AttributeType::Ref { mdo_type: om, name: on }),
                        ) if em == om && stdx::case::eq_ignore_case(en, on)
                    );
                    (explicit, is_object)
                }
                None => {
                    let parsed = if is_main {
                        attr.type_name.as_deref().and_then(sidecar_type_of)
                    } else {
                        object_type.clone()
                    };
                    (parsed.unwrap_or(AttributeType::Unknown), object_type.is_some())
                }
            };
            let mut attribute = FormAttribute::new(attr.name, attr_type);
            attribute.is_main = is_main;
            attribute.is_object = is_object;
            attribute
        })
        .collect();
    form.ordinary_main_attribute_known = !attribute_types_unread
        && (schema >= 14 || form.attributes.iter().any(|attr| attr.is_main));

    let mut event_handlers = match sidecar.form.handlers {
        Some(handlers) => handlers_of(handlers),
        // Version 1 never wrote the form's own events: the configurator's default
        // handler names stand in for them, as for a form without a sidecar.
        None if schema < 2 => crate::form::ordinary_form_default_handlers(),
        None => Vec::new(),
    };

    let mut elements = Vec::new();
    for control in sidecar.controls {
        collect_control(control, None, &mut elements, &mut event_handlers);
    }

    // The flat list repeats what the maps name; keep each procedure once.
    let mut known: rustc_hash::FxHashSet<String> =
        event_handlers.iter().map(|h| h.handler_name.fold_lower()).collect();
    for handler_name in sidecar.form.bound_handlers {
        let handler_name = handler_name.trim().to_string();
        if handler_name.is_empty() || !known.insert(handler_name.fold_lower()) {
            continue;
        }
        event_handlers
            .push(FormEventHandler { event_type: BOUND_HANDLER_EVENT.to_string(), handler_name });
    }

    form.elements = elements;
    form.event_handlers = event_handlers;

    tracing::debug!(
        form_name = %form.name(),
        elements_count = form.elements().len(),
        event_handlers_count = form.event_handlers().len(),
        attributes_count = form.attributes().len(),
        "parsed ordinary form sidecar"
    );

    Ok(form)
}

/// `<Вид>Объект.<Имя>` as `AttributeType::Ref`; any other spelling is `None`, so the
/// attribute keeps `Unknown` rather than a guess. Only object prefixes are accepted so a
/// reference spelling (`СправочникСсылка.X`) is never mistaken for the object itself.
fn object_type_of(type_name: &str) -> Option<AttributeType> {
    let (prefix, name) = split_type_name(type_name)?;
    let mdo_type = MdoType::from_object_type_prefix_ru(prefix)?;
    Some(AttributeType::Ref { mdo_type, name: name.to_string() })
}

/// A sidecar `type` as the attribute type this reader can name: an object type, a
/// register's record manager or record set, a platform LIST type, or a scalar primitive
/// value. Anything else is `None`, so the attribute keeps `Unknown` rather than a guess.
fn sidecar_type_of(type_name: &str) -> Option<AttributeType> {
    object_type_of(type_name)
        .or_else(|| register_type_of(type_name))
        .or_else(|| list_type_of(type_name))
        .or_else(|| primitive_type_of(type_name))
}

/// Scalar primitive types in either notation (with optional numeric/string/date qualifiers),
/// which carry no implicit properties onto an ordinary form's bare-name surface.
fn primitive_type_of(type_name: &str) -> Option<AttributeType> {
    let trimmed = type_name.trim();
    if trimmed.is_empty() || trimmed.contains('.') {
        return None;
    }
    let (head, qualifier) = match trimmed.find('(') {
        Some(open) => {
            let close = trimmed.rfind(')')?;
            if close + 1 != trimmed.len() || close <= open {
                return None;
            }
            let inner = trimmed[open + 1..close].trim();
            if inner.is_empty() || inner.contains('(') || inner.contains(')') {
                return None;
            }
            (trimmed[..open].trim(), Some(inner))
        }
        None if trimmed.contains(')') => return None,
        None => (trimmed, None),
    };
    let head_lower = head.fold_lower();
    match head_lower.as_str() {
        "строка" | "string" => match qualifier {
            None => Some(AttributeType::String { length: None }),
            Some(inner) => inner
                .parse::<u32>()
                .ok()
                .map(|length| AttributeType::String { length: (length > 0).then_some(length) }),
        },
        "число" | "number" => match qualifier {
            None => Some(AttributeType::Number { precision: 10, scale: 0 }),
            Some(inner) => {
                let mut parts = inner.split(',').map(str::trim);
                let precision = parts.next()?.parse::<u8>().ok()?;
                let scale = match parts.next() {
                    Some(s) => s.parse::<u8>().ok()?,
                    None => 0,
                };
                if parts.next().is_some() {
                    return None;
                }
                Some(AttributeType::Number { precision, scale })
            }
        },
        "булево" | "boolean" if qualifier.is_none() => Some(AttributeType::Boolean),
        "дата" | "date" => match qualifier {
            None => Some(AttributeType::DateTime),
            Some(inner) => match inner.fold_lower().as_str() {
                "дата" | "date" => Some(AttributeType::Date),
                "датавремя" | "datetime" | "время" | "time" => {
                    Some(AttributeType::DateTime)
                }
                _ => None,
            },
        },
        "уникальныйидентификатор" | "uuid" if qualifier.is_none() => {
            Some(AttributeType::Uuid)
        }
        "хранилищезначения" | "valuestorage" if qualifier.is_none() => {
            Some(AttributeType::ValueStorage)
        }
        _ => None,
    }
}

/// `<Регистр>МенеджерЗаписи.<Имя>` and `<Регистр>НаборЗаписей.<Имя>` in either notation.
/// The heads are built from the metadata kind's own names, so no spelling is listed here;
/// a register has one `Ref` shape (no object/reference split), which is its record set.
fn register_type_of(type_name: &str) -> Option<AttributeType> {
    let (prefix, name) = split_type_name(type_name)?;
    MdoType::all().iter().filter(|mdo| mdo.is_register()).find_map(|mdo| {
        let is = |ru: &str, en: &str| {
            stdx::case::eq_ignore_case(&format!("{}{ru}", mdo.russian_name()), prefix)
                || stdx::case::eq_ignore_case(&format!("{}{en}", mdo.english_name()), prefix)
        };
        if is("НаборЗаписей", "RecordSet") {
            Some(AttributeType::Ref { mdo_type: *mdo, name: name.to_string() })
        } else if *mdo == MdoType::InformationRegister && is("МенеджерЗаписи", "RecordManager")
        {
            Some(AttributeType::InformationRegisterRecordManager { name: name.to_string() })
        } else {
            None
        }
    })
}

/// `<Вид>Список.<Имя>` in either notation, as `PlatformNamed("<русское имя>.<Имя>")`.
fn list_type_of(type_name: &str) -> Option<AttributeType> {
    let (prefix, name) = split_type_name(type_name)?;
    let (ru, _) = bsl_platform::PlatformDataInner::instance().platform_list_heads(prefix)?;
    Some(AttributeType::PlatformNamed(format!("{ru}.{name}")))
}

fn split_type_name(type_name: &str) -> Option<(&str, &str)> {
    let (prefix, name) = type_name.trim().split_once('.')?;
    let name = name.trim();
    (!name.is_empty() && !name.contains('.')).then_some((prefix, name))
}

fn handlers_of(handlers: BTreeMap<String, String>) -> Vec<FormEventHandler> {
    handlers
        .into_iter()
        .filter(|(_, handler)| !handler.trim().is_empty())
        .map(|(event_type, handler_name)| FormEventHandler {
            event_type,
            handler_name: handler_name.trim().to_string(),
        })
        .collect()
}

fn collect_control(
    control: SidecarControl,
    parent_id: Option<u32>,
    elements: &mut Vec<FormElement>,
    event_handlers: &mut Vec<FormEventHandler>,
) {
    let id = control.id;
    let name = control.name.filter(|name| !name.is_empty());
    let named = name.is_some();
    if let Some(name) = name {
        elements.push(FormElement::with_kind(
            name,
            id,
            control.data_path,
            kind_of(&control.kind),
            parent_id,
        ));
    }
    if let Some(handlers) = control.handlers {
        event_handlers.extend(handlers_of(handlers));
    }
    for column in control.columns {
        if let Some(handlers) = column.handlers {
            event_handlers.extend(handlers_of(handlers));
        }
    }
    // A nameless container (the dialog's root node) is transparent for the parent
    // chain: its children hang off whatever it hangs off.
    let child_parent = if named { Some(id) } else { parent_id };
    for child in control.children {
        collect_control(child, child_parent, elements, event_handlers);
    }
}

/// The sidecar's control kinds in the vocabulary of the managed-form element
/// kinds the rest of the analyzer speaks. Several ordinary controls have no exact
/// counterpart; the mapping picks the closest role, and an unknown kind is `Other`.
fn kind_of(kind: &str) -> FormElementKind {
    match kind {
        "list" => FormElementKind::Table,
        "input" | "choice" | "checkbox" | "radio" | "listbox" | "textDoc" | "spreadsheet"
        | "html" | "picture" | "calendar" | "indicator" | "chart" | "graphScheme" => {
            FormElementKind::Field
        }
        "button" => FormElementKind::Button,
        "label" | "separator" => FormElementKind::Decoration,
        "commandPanel" => FormElementKind::CommandBar,
        "panel" => FormElementKind::Pages,
        "group" => FormElementKind::Group,
        _ => FormElementKind::Other,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const SIDECAR: &str = r#"{
 "schema": 2,
 "form": {
  "name": "ФормаСписка",
  "handlers": {"ПередОткрытием": "ПередОткрытием", "ОбновлениеОтображения": "ОбновитьОтображение"},
  "boundHandlers": ["ДействияФормыПодбор", "ПередОткрытием", "СписокПриАктивизацииСтроки", " ", "передоткрытием"]
 },
 "attributes": [
  {"id": 0, "name": "Список"},
  {"id": 4, "name": "ТекстПодсказки"}
 ],
 "controls": [
  {
   "kind": "list", "id": 1, "name": "Список", "dataPath": "Список",
   "handlers": {"ПриАктивизацииСтроки": "СписокПриАктивизацииСтроки"},
   "columns": [
    {"name": "Код", "handlers": {"ПриИзменении": "КодПриИзменении"}},
    {"name": "Наименование"}
   ]
  },
  {"kind": "commandPanel", "id": 3, "name": "ДействияФормы"},
  {
   "kind": "panel", "id": 7, "name": "Панель1",
   "children": [
    {"kind": "input", "id": 8, "name": "Поле1", "page": 0,
     "handlers": {"ПриИзменении": "Поле1ПриИзменении", "НачалоВыбора": ""}}
   ]
  },
  {"kind": "generic", "id": 0}
 ]
}"#;

    #[test]
    fn reads_form_element_and_column_handlers() {
        let form = parse_ordinary_form_sidecar(SIDECAR, "ИмяИзПути").unwrap();
        assert_eq!(form.name(), "ФормаСписка");
        assert!(form.is_ordinary());
        assert!(form.ordinary_dialog_known);

        assert!(form.is_handler("ПередОткрытием"));
        assert!(form.is_handler("ОбновитьОтображение"));
        assert!(form.is_handler("СписокПриАктивизацииСтроки"));
        assert!(form.is_handler("КодПриИзменении"));
        assert!(form.is_handler("Поле1ПриИзменении"));
        // The sidecar names the bindings: an event the form does not bind is no handler.
        assert!(!form.is_handler("ПриОткрытии"));
        assert!(form.event_handlers().iter().all(|h| !h.handler_name.trim().is_empty()));
    }

    #[test]
    fn bound_handlers_cover_nameless_buttons_once() {
        let form = parse_ordinary_form_sidecar(SIDECAR, "ФормаСписка").unwrap();
        assert!(form.is_handler("ДействияФормыПодбор"));
        let bound = form
            .event_handlers()
            .iter()
            .filter(|h| h.event_type == BOUND_HANDLER_EVENT)
            .map(|h| h.handler_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(bound, vec!["ДействияФормыПодбор"], "{bound:?}");
        let opens = form
            .event_handlers()
            .iter()
            .filter(|h| stdx::case::eq_ignore_case(&h.handler_name, "ПередОткрытием"))
            .count();
        assert_eq!(opens, 1);
    }

    #[test]
    fn preserves_declared_ordinary_attribute_types_and_legacy_unknowns() {
        let json = r#"{"attributes":[
            {"name":"ОбработкаОбъект","is_main":true,
             "attr_type":{"Ref":{"mdo_type":"ExternalDataProcessor","name":"Проба"}}},
            {"name":"БезТипа"}
        ]}"#;
        let form = parse_ordinary_form_sidecar(json, "Форма").unwrap();
        let main = form.find_attribute("ОбработкаОбъект").unwrap();
        assert!(main.is_main);
        assert_eq!(
            main.attr_type,
            AttributeType::Ref {
                mdo_type: crate::MdoType::ExternalDataProcessor,
                name: "Проба".into()
            }
        );
        let legacy = form.find_attribute("БезТипа").unwrap();
        assert!(!legacy.is_main);
        assert_eq!(legacy.attr_type, AttributeType::Unknown);
        let inspection = crate::xml_parser::form_inspection::parse_ordinary_form_inspection(
            json,
            "Форма",
            None,
            "base",
        )
        .unwrap();
        let attributes = inspection.attributes.unwrap();
        assert_eq!(attributes[0].attr_type.as_ref(), Some(&main.attr_type));
        assert_eq!(attributes[0].type_origin.as_deref(), Some("base"));
        assert_eq!(attributes[1].attr_type, None);
        assert!(parse_ordinary_form_sidecar(
            r#"{"attributes":[{"name":"Объект","attr_type":"InvalidType"}]}"#,
            "Форма"
        )
        .is_err());
    }

    #[test]
    fn reads_attributes_and_nested_elements() {
        let form = parse_ordinary_form_sidecar(SIDECAR, "ФормаСписка").unwrap();
        assert!(form.find_attribute("ТекстПодсказки").is_some());
        assert!(form.find_attribute("список").is_some());

        let list = form.find_element("Список").unwrap();
        assert_eq!(list.kind, FormElementKind::Table);
        assert_eq!(list.data_path.as_deref(), Some("Список"));
        assert_eq!(list.parent_id, None);

        let field = form.find_element("Поле1").unwrap();
        assert_eq!(field.kind, FormElementKind::Field);
        assert_eq!(field.parent_id, Some(7));
        assert_eq!(form.find_element("Панель1").unwrap().kind, FormElementKind::Pages);
        // Columns and the nameless root node are not controls.
        assert_eq!(form.elements().len(), 4);
    }

    #[test]
    fn version_2_without_form_handlers_binds_no_form_event() {
        let json = r#"{"schema": 2, "form": {"name": "Ф"}, "controls": []}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        assert!(!form.is_handler("ПередОткрытием"));
    }

    #[test]
    fn version_1_falls_back_to_default_event_handler_names() {
        let json = r#"{"form": {"name": "Ф"}, "attributes": [], "controls": []}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        assert!(form.is_handler("ПередОткрытием"));
        assert!(form.is_handler("BeforeOpen"));
        assert!(!form.is_handler("ПриАктивизацииСтроки"));
    }

    #[test]
    fn invalid_versions_are_rejected() {
        for schema in ["0", "-1", "1.5", "\"2\"", "null", "true", "{}", "[]"] {
            let json = format!(r#"{{"schema": {schema}, "form": {{"name": "Ф"}}}}"#);
            assert_eq!(
                parse_sidecar(&json, "Ф").unwrap_err(),
                SidecarRejection::InvalidSchema(schema.to_string()),
                "{schema}"
            );
        }
    }

    #[test]
    fn a_future_version_is_read_as_the_fields_it_shares() {
        let json = r#"{"schema": 99, "newKey": {"x": 1},
            "form": {"name": "Ф", "handlers": {}, "boundHandlers": ["Ф1Нажатие"]},
            "controls": [{"kind": "button", "id": 1, "name": "Кнопка1"}]}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        assert!(form.find_element("Кнопка1").is_some());
        assert!(form.is_handler("Ф1Нажатие"));
        // Version 2+ semantics: the form binds no event of its own.
        assert!(!form.is_handler("ПередОткрытием"));
    }

    #[test]
    fn a_bom_and_unknown_keys_are_tolerated_and_the_path_name_fills_in() {
        let json = "\u{feff}{\"whatever\": 1, \"controls\": [{\"kind\": \"weird\", \"id\": 1, \"name\": \"Э\", \"extra\": true}]}";
        let form = parse_ordinary_form_sidecar(json, "ИзПути").unwrap();
        assert_eq!(form.name(), "ИзПути");
        assert_eq!(form.find_element("Э").unwrap().kind, FormElementKind::Other);
    }

    #[test]
    fn a_typed_main_attribute_is_read_and_everything_else_stays_unknown() {
        let json = r#"{"schema": 14, "attributes": [
            {"id": 0, "name": "ОбщийОтчет", "type": "ОтчетОбъект.ОтчетДиаграмма", "main": true},
            {"id": 1, "name": "А", "type": "СправочникСсылка.Валюты"},
            {"id": 2, "name": "Б", "type": "Строка(50)"},
            {"id": 3, "name": "В", "type": "Произвольный"},
            {"id": 4, "name": "Г", "type": "ОтчетОбъект.A.B"},
            {"id": 5, "name": "Д"},
            {"id": 6, "name": "Копия", "type": "СправочникОбъект.Валюты"}
        ]}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        let main = form.main_attribute().unwrap();
        assert_eq!(main.name, "ОбщийОтчет");
        assert!(main.is_object);
        assert_eq!(
            main.attr_type,
            AttributeType::Ref {
                mdo_type: MdoType::Report, name: "ОтчетДиаграмма".to_string()
            }
        );
        let copy = form.find_attribute("Копия").unwrap();
        assert!(!copy.is_main);
        assert!(copy.is_object);
        assert_eq!(
            copy.attr_type,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".to_string() }
        );
        for name in ["А", "Б", "В", "Г", "Д"] {
            let attr = form.find_attribute(name).unwrap();
            assert_eq!(attr.attr_type, AttributeType::Unknown, "{name}");
            assert!(!attr.is_main, "{name}");
            assert!(!attr.is_object, "{name}");
        }
    }

    #[test]
    fn non_main_object_attributes_in_sidecar_set_is_object_with_and_without_attr_type() {
        let json = r#"{"schema":14,"attributes":[
            {"name":"СОбъектомИТипом","type":"ДокументОбъект.Заказ","attr_type":{"Ref":{"mdo_type":"Document","name":"Заказ"}}},
            {"name":"ТолькоТип","type":"ДокументОбъект.Заказ"},
            {"name":"Ссылка","type":"СправочникСсылка.Валюты","attr_type":{"Ref":{"mdo_type":"Catalog","name":"Валюты"}}},
            {"name":"Конфликт","type":"ОтчетОбъект.А","attr_type":{"Ref":{"mdo_type":"Catalog","name":"Валюты"}}},
            {"name":"НаборНеОсновной","type":"РегистрСведенийНаборЗаписей.Курсы"}
        ],"controls":[]}"#;
        let form = parse_ordinary_form_sidecar(json, "Форма").unwrap();

        let with_both = form.find_attribute("СОбъектомИТипом").unwrap();
        assert!(with_both.is_object);
        assert_eq!(
            with_both.attr_type,
            AttributeType::Ref { mdo_type: MdoType::Document, name: "Заказ".into() }
        );

        let type_only = form.find_attribute("ТолькоТип").unwrap();
        assert!(type_only.is_object);
        assert_eq!(
            type_only.attr_type,
            AttributeType::Ref { mdo_type: MdoType::Document, name: "Заказ".into() }
        );

        let reference = form.find_attribute("Ссылка").unwrap();
        assert!(!reference.is_object);
        assert_eq!(
            reference.attr_type,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".into() }
        );

        let conflict = form.find_attribute("Конфликт").unwrap();
        assert!(!conflict.is_object);
        assert_eq!(
            conflict.attr_type,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".into() }
        );

        let record_set = form.find_attribute("НаборНеОсновной").unwrap();
        assert!(!record_set.is_object);
        assert_eq!(record_set.attr_type, AttributeType::Unknown);

        let blank_name = parse_ordinary_form_sidecar(
            r#"{"schema":14,"attributes":[{"name":"Пустой","type":"ДокументОбъект.   "}],"controls":[]}"#,
            "Ф",
        )
        .unwrap();
        let blank = blank_name.find_attribute("Пустой").unwrap();
        assert_eq!(blank.attr_type, AttributeType::Unknown);
        assert!(!blank.is_object);
    }

    #[test]
    fn a_sidecar_without_type_and_main_has_no_main_attribute() {
        let json = r#"{"schema": 13, "attributes": [{"id": 0, "name": "ОбщийОтчет"}]}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        assert!(form.main_attribute().is_none());
        assert_eq!(form.find_attribute("ОбщийОтчет").unwrap().attr_type, AttributeType::Unknown);
    }

    fn main_type_of(type_name: &str) -> AttributeType {
        let json = format!(
            r#"{{"schema": 14, "attributes": [{{"id": 0, "name": "А", "type": "{type_name}", "main": true}}]}}"#
        );
        parse_ordinary_form_sidecar(&json, "Ф").unwrap().main_attribute().unwrap().attr_type.clone()
    }

    /// Every platform list spelling, in both notations, names the platform list type;
    /// the stored name is the Russian one whichever was written.
    #[test]
    fn a_list_type_is_read_in_both_notations() {
        let pairs = [
            ("СправочникСписок", "CatalogList"),
            ("ДокументСписок", "DocumentList"),
            ("РегистрСведенийСписок", "InformationRegisterList"),
            ("РегистрНакопленияСписок", "AccumulationRegisterList"),
            ("РегистрБухгалтерииСписок", "AccountingRegisterList"),
            ("РегистрРасчетаСписок", "CalculationRegisterList"),
            ("ПланВидовХарактеристикСписок", "ChartOfCharacteristicTypesList"),
            ("ПланСчетовСписок", "ChartOfAccountsList"),
            ("ПланВидовРасчетаСписок", "ChartOfCalculationTypesList"),
            ("ПланОбменаСписок", "ExchangePlanList"),
            ("БизнесПроцессСписок", "BusinessProcessList"),
            ("ЗадачаСписок", "TaskList"),
            ("ЖурналДокументовСписок", "DocumentJournalList"),
            ("КритерийОтбораСписок", "FilterCriterionList"),
            ("ПеречислениеСписок", "EnumList"),
        ];
        let platform = bsl_platform::PlatformDataInner::instance();
        for (ru, en) in pairs {
            let expected = AttributeType::PlatformNamed(format!("{ru}.Имя"));
            assert_eq!(main_type_of(&format!("{ru}.Имя")), expected, "{ru}");
            assert_eq!(main_type_of(&format!("{en}.Имя")), expected, "{en}");
            assert_eq!(platform.platform_list_heads(en).map(|(ru, _)| ru), Some(ru));
            assert_eq!(platform.platform_list_heads(ru).map(|(_, en)| en), Some(en));
        }
    }

    /// The control of the list reading: spellings that look alike but are not a list
    /// type keep `Unknown`.
    #[test]
    fn a_type_that_is_not_a_list_keeps_unknown() {
        for spelling in [
            "СправочникМенеджер.Имя",
            "СправочникСсылка.Имя",
            "СписокЗначений.Имя",
            "СправочникСписок",
            "СправочникСписок.",
            "СправочникСписок.А.Б",
            "НесуществующийСписок.Имя",
            "Список.Имя",
        ] {
            assert_eq!(main_type_of(spelling), AttributeType::Unknown, "{spelling}");
        }
    }

    #[test]
    fn a_register_record_set_and_record_manager_are_read_in_both_notations() {
        let set = |mdo_type| AttributeType::Ref { mdo_type, name: "Имя".to_string() };
        assert_eq!(
            main_type_of("РегистрСведенийНаборЗаписей.Имя"),
            set(MdoType::InformationRegister)
        );
        assert_eq!(
            main_type_of("InformationRegisterRecordSet.Имя"),
            set(MdoType::InformationRegister)
        );
        assert_eq!(
            main_type_of("РегистрНакопленияНаборЗаписей.Имя"),
            set(MdoType::AccumulationRegister)
        );
        assert_eq!(
            main_type_of("CalculationRegisterRecordSet.Имя"),
            set(MdoType::CalculationRegister)
        );
        let manager =
            AttributeType::InformationRegisterRecordManager { name: "Имя".to_string() };
        assert_eq!(main_type_of("РегистрСведенийМенеджерЗаписи.Имя"), manager);
        assert_eq!(main_type_of("InformationRegisterRecordManager.Имя"), manager);
        // Only an information register has a record manager.
        assert_eq!(main_type_of("РегистрНакопленияМенеджерЗаписи.Имя"), AttributeType::Unknown);
        assert_eq!(main_type_of("РегистрСведенийМенеджер.Имя"), AttributeType::Unknown);
    }

    #[test]
    fn a_structured_attr_type_alone_gives_the_attribute_type() {
        let json = r#"{"attributes": [
            {"name": "Объект",
             "attr_type": {"Ref": {"mdo_type": "Catalog", "name": "Валюты"}}}
        ]}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        assert_eq!(
            form.find_attribute("Объект").unwrap().attr_type,
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".to_string() }
        );
    }

    #[test]
    fn the_structured_attr_type_wins_over_the_type_name_when_both_are_present() {
        // The name maps to a Report, the structured field says Catalog: Catalog must win.
        let json = r#"{"schema": 14, "attributes": [
            {"name": "А", "main": true, "type": "ОтчетОбъект.ОтчетДиаграмма",
             "attr_type": {"Ref": {"mdo_type": "Catalog", "name": "Валюты"}}}
        ]}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        let attr_type = &form.find_attribute("А").unwrap().attr_type;
        assert_eq!(
            attr_type,
            &AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Валюты".to_string() }
        );
        assert_ne!(
            attr_type,
            &AttributeType::Ref {
                mdo_type: MdoType::Report, name: "ОтчетДиаграмма".to_string()
            }
        );
    }

    #[test]
    fn either_spelling_of_main_marks_the_main_attribute() {
        let json = r#"{"attributes": [
            {"name": "ПоИмени", "main": true},
            {"name": "ПоСтруктуре", "is_main": true},
            {"name": "Обычный"}
        ]}"#;
        let form = parse_ordinary_form_sidecar(json, "Ф").unwrap();
        assert!(form.find_attribute("ПоИмени").unwrap().is_main);
        assert!(form.find_attribute("ПоСтруктуре").unwrap().is_main);
        assert!(!form.find_attribute("Обычный").unwrap().is_main);
    }

    #[test]
    fn malformed_json_is_rejected() {
        assert!(matches!(parse_sidecar("{not json", "Ф"), Err(SidecarRejection::Malformed(_))));
    }

    #[test]
    fn primitive_main_attribute_types_are_parsed_and_malformed_qualifiers_stay_unknown() {
        assert_eq!(main_type_of("Строка(50)"), AttributeType::String { length: Some(50) });
        assert_eq!(main_type_of("Строка(0)"), AttributeType::String { length: None });
        assert_eq!(main_type_of("String"), AttributeType::String { length: None });
        assert_eq!(main_type_of("Число(15, 2)"), AttributeType::Number { precision: 15, scale: 2 });
        assert_eq!(main_type_of("Number(10)"), AttributeType::Number { precision: 10, scale: 0 });
        assert_eq!(main_type_of("Булево"), AttributeType::Boolean);
        assert_eq!(main_type_of("Boolean"), AttributeType::Boolean);
        assert_eq!(main_type_of("Дата"), AttributeType::DateTime);
        assert_eq!(main_type_of("Дата(Дата)"), AttributeType::Date);
        assert_eq!(main_type_of("УникальныйИдентификатор"), AttributeType::Uuid);
        assert_eq!(main_type_of("ХранилищеЗначения"), AttributeType::ValueStorage);
        for opaque in [
            "Строка()",
            "Строка(abc)",
            "Булево(1)",
            "Число(1,2,3)",
            "Произвольный",
            "КонстантыНабор",
        ] {
            assert_eq!(main_type_of(opaque), AttributeType::Unknown, "{opaque}");
        }
    }

    #[test]
    fn ordinary_main_attribute_known_respects_schema_and_inspection_limitations() {
        let s14 = parse_ordinary_form_sidecar(
            r#"{"schema": 14, "attributes": [{"name": "Реквизит1"}]}"#,
            "Ф",
        )
        .unwrap();
        assert!(s14.ordinary_main_attribute_known());

        let s13 = parse_ordinary_form_sidecar(
            r#"{"schema": 13, "attributes": [{"name": "Реквизит1"}]}"#,
            "Ф",
        )
        .unwrap();
        assert!(!s13.ordinary_main_attribute_known());

        let s2_explicit_main = parse_ordinary_form_sidecar(
            r#"{"schema": 2, "attributes": [{"name": "А", "is_main": true, "attr_type": "Boolean"}]}"#,
            "Ф",
        )
        .unwrap();
        assert!(s2_explicit_main.ordinary_main_attribute_known());

        let unread = parse_ordinary_form_sidecar(
            r#"{"schema": 14, "attributes": [{"name": "Реквизит1"}], "inspectionLimitations": ["attribute_types_unread"]}"#,
            "Ф",
        )
        .unwrap();
        assert!(!unread.ordinary_main_attribute_known());
    }

    #[test]
    fn public_edt_sidecar_reader_and_staleness_check_sibling_oform() {
        use std::time::{Duration, UNIX_EPOCH};

        let dir = stdx::test_temp::tempdir().unwrap();
        let form_dir = dir.path().join("CommonForms/F");
        std::fs::create_dir_all(&form_dir).unwrap();
        let json = form_dir.join("Form.json");
        let oform = form_dir.join("Form.oform");
        std::fs::write(&json, r#"{"schema":2,"form":{"boundHandlers":["Old"]}}"#).unwrap();
        std::fs::write(&oform, b"binary").unwrap();

        let t100 = UNIX_EPOCH + Duration::from_secs(100);
        let t200 = UNIX_EPOCH + Duration::from_secs(200);
        let t300 = UNIX_EPOCH + Duration::from_secs(300);
        std::fs::File::options().write(true).open(&json).unwrap().set_modified(t100).unwrap();
        std::fs::File::options().write(true).open(&oform).unwrap().set_modified(t200).unwrap();

        assert!(matches!(read_ordinary_form_sidecar(&json, "F"), Err(SidecarRejection::Stale)));
        assert!(ordinary_sidecar_is_stale_at(&json, Duration::from_secs(100).as_nanos()));

        std::fs::File::options().write(true).open(&json).unwrap().set_modified(t300).unwrap();
        let form = read_ordinary_form_sidecar(&json, "F").unwrap();
        assert!(form.is_handler("Old"));
        assert_eq!(form.ordinary_sidecar_display_path(), "Form.json");
        assert!(!ordinary_sidecar_is_stale_at(&json, Duration::from_secs(300).as_nanos()));
        assert_eq!(ordinary_binary_companion_sidecar(&oform), Some(json));
    }
}
