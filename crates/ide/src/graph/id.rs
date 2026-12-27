//! Durable graph node ID grammar and parser.
//!
//! Keeps [`GraphIdKind`] and [`classify_graph_id`] in one place so both the
//! in-memory [`crate::Analysis::graph_node`] resolver and the SQLite serving
//! path agree on every valid ID shape and [`GraphError::BadId`] rule.

use bsl_metadata::MdoType;
use hir::ModuleKey;

use super::GraphError;

/// The parsed shape of a durable graph id, independent of any database. Drives
/// both the in-memory [`crate::Analysis::graph_node`] resolver and the SQLite serving
/// path, so the id grammar — and its [`GraphError::BadId`] rules — live in one
/// place. Resolving a kind to an actual node needs the graph; that is the caller's
/// job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphIdKind {
    /// `method/[ext/<Ext>/]<scope>/<name>` — a method addressed by module scope.
    Method { extension: Option<String>, scope: ModuleKey, name: String },
    /// `module/[ext/<Ext>/]<scope>` — a module body addressed by scope.
    Module { extension: Option<String>, scope: ModuleKey },
    /// `method/file/<rel>::<name>` — a method in a non-standard file path.
    MethodFile { rel: String, name: String },
    /// `module/file/<rel>` — a module body in a non-standard file path.
    ModuleFile { rel: String },
    /// `mdo/<MdoEnglish>/<Object>`.
    Mdo { mdo_type: MdoType, object: String },
    /// `attribute/<MdoEnglish>/<Object>/<Attr>`.
    Attribute { mdo_type: MdoType, object: String, attr: String },
    /// `form/<MdoEnglish>/<Object>/<Form>` or `form/common/<Form>`.
    Form { owner: Option<(MdoType, String)>, form_name: String },
    /// `form_item/<MdoEnglish>/<Object>/<Form>/<Item>` or
    /// `form_item/common/<Form>/<Item>`.
    FormItem { owner: Option<(MdoType, String)>, form_name: String, item_name: String },
    /// `form_attr/<MdoEnglish>/<Object>/<Form>/<Attr>` or
    /// `form_attr/common/<Form>/<Attr>`.
    FormAttribute { owner: Option<(MdoType, String)>, form_name: String, attr_name: String },
    /// `tabular_section/<MdoEnglish>/<Object>/<Section>`.
    TabularSection { mdo_type: MdoType, object: String, section: String },
    /// `ts_attr/<MdoEnglish>/<Object>/<Section>/<Attr>`.
    TabularSectionAttribute { mdo_type: MdoType, object: String, section: String, attr: String },
}

/// A form's owner: `None` for a common form, `Some((type, object))` for an
/// object-owned form.
type FormOwner = Option<(MdoType, String)>;

/// Split a form id's segments (after the `form/`/`form_item/` prefix) into the owner
/// — `None` for a `common/…` form, `Some((type, object))` otherwise — and the
/// trailing segments (form name, then item name for a form item).
fn split_form_owner<'a>(parts: &'a [&'a str]) -> Option<(FormOwner, &'a [&'a str])> {
    match parts.first().copied()? {
        "common" => Some((None, &parts[1..])),
        eng => {
            let mdo_type = eng.parse().ok()?;
            let object = (*parts.get(1)?).to_string();
            Some((Some((mdo_type, object)), &parts[2..]))
        }
    }
}

/// Parse a durable graph id into its [`GraphIdKind`] without touching a database,
/// returning [`GraphError::BadId`] for a malformed id (unknown prefix, missing
/// `::<method>`, unknown metadata type, malformed scope).
pub fn classify_graph_id(id: &str) -> Result<GraphIdKind, GraphError> {
    let bad = |reason: &str| GraphError::BadId { id: id.to_string(), reason: reason.to_string() };

    if let Some(rest) = id.strip_prefix("method/file/") {
        let (rel, name) = rest
            .rsplit_once("::")
            .ok_or_else(|| bad("path method id must contain '::<method>'"))?;
        return Ok(GraphIdKind::MethodFile { rel: rel.to_string(), name: name.to_string() });
    }
    if let Some(rel) = id.strip_prefix("module/file/") {
        return Ok(GraphIdKind::ModuleFile { rel: rel.to_string() });
    }
    if let Some(rest) = id.strip_prefix("mdo/") {
        let (mdo_eng, object) =
            rest.split_once('/').ok_or_else(|| bad("mdo id must be 'mdo/<MdoType>/<Object>'"))?;
        let mdo_type =
            mdo_eng.parse().map_err(|_| bad(&format!("unknown metadata type '{mdo_eng}'")))?;
        return Ok(GraphIdKind::Mdo { mdo_type, object: object.to_string() });
    }
    if let Some(rest) = id.strip_prefix("attribute/") {
        let mut parts = rest.splitn(3, '/');
        let structure = || bad("attribute id must be 'attribute/<MdoType>/<Object>/<Attr>'");
        let mdo_eng = parts.next().ok_or_else(structure)?;
        let object = parts.next().ok_or_else(structure)?;
        let attr = parts.next().ok_or_else(structure)?;
        let mdo_type =
            mdo_eng.parse().map_err(|_| bad(&format!("unknown metadata type '{mdo_eng}'")))?;
        return Ok(GraphIdKind::Attribute {
            mdo_type,
            object: object.to_string(),
            attr: attr.to_string(),
        });
    }
    // `ts_attr/` before `tabular_section/`: distinct prefixes, but keep the more
    // specific column id alongside its section id for readability.
    if let Some(rest) = id.strip_prefix("ts_attr/") {
        let mut parts = rest.splitn(4, '/');
        let structure =
            || bad("ts attribute id must be 'ts_attr/<MdoType>/<Object>/<Section>/<Attr>'");
        let mdo_eng = parts.next().ok_or_else(structure)?;
        let object = parts.next().ok_or_else(structure)?;
        let section = parts.next().ok_or_else(structure)?;
        let attr = parts.next().ok_or_else(structure)?;
        let mdo_type =
            mdo_eng.parse().map_err(|_| bad(&format!("unknown metadata type '{mdo_eng}'")))?;
        return Ok(GraphIdKind::TabularSectionAttribute {
            mdo_type,
            object: object.to_string(),
            section: section.to_string(),
            attr: attr.to_string(),
        });
    }
    if let Some(rest) = id.strip_prefix("tabular_section/") {
        let mut parts = rest.splitn(3, '/');
        let structure =
            || bad("tabular section id must be 'tabular_section/<MdoType>/<Object>/<Section>'");
        let mdo_eng = parts.next().ok_or_else(structure)?;
        let object = parts.next().ok_or_else(structure)?;
        let section = parts.next().ok_or_else(structure)?;
        let mdo_type =
            mdo_eng.parse().map_err(|_| bad(&format!("unknown metadata type '{mdo_eng}'")))?;
        return Ok(GraphIdKind::TabularSection {
            mdo_type,
            object: object.to_string(),
            section: section.to_string(),
        });
    }
    if let Some(rest) = id.strip_prefix("form_attr/") {
        let parts: Vec<&str> = rest.split('/').collect();
        let structure = || {
            bad("form attribute id must be 'form_attr/<scope>/<Form>/<Attr>' (scope = <MdoType>/<Object> or 'common')")
        };
        let (owner, tail) = split_form_owner(&parts).ok_or_else(structure)?;
        let [form_name, attr_name] = tail else { return Err(structure()) };
        return Ok(GraphIdKind::FormAttribute {
            owner,
            form_name: form_name.to_string(),
            attr_name: attr_name.to_string(),
        });
    }
    // `form_item/` must be tested before `form/` (the latter is a prefix of the former).
    if let Some(rest) = id.strip_prefix("form_item/") {
        let parts: Vec<&str> = rest.split('/').collect();
        let structure = || {
            bad("form item id must be 'form_item/<scope>/<Form>/<Item>' (scope = <MdoType>/<Object> or 'common')")
        };
        let (owner, tail) = split_form_owner(&parts).ok_or_else(structure)?;
        let [form_name, item_name] = tail else { return Err(structure()) };
        return Ok(GraphIdKind::FormItem {
            owner,
            form_name: form_name.to_string(),
            item_name: item_name.to_string(),
        });
    }
    if let Some(rest) = id.strip_prefix("form/") {
        let parts: Vec<&str> = rest.split('/').collect();
        let structure = || {
            bad("form id must be 'form/<scope>/<Form>' (scope = <MdoType>/<Object> or 'common')")
        };
        let (owner, tail) = split_form_owner(&parts).ok_or_else(structure)?;
        let [form_name] = tail else { return Err(structure()) };
        return Ok(GraphIdKind::Form { owner, form_name: form_name.to_string() });
    }

    let parts: Vec<&str> = id.split('/').collect();
    let (is_method, rest) = match parts.first().copied() {
        Some("method") => (true, &parts[1..]),
        Some("module") => (false, &parts[1..]),
        _ => {
            return Err(bad(
                "unknown id prefix; expected one of: method/, module/, mdo/, attribute/, \
                 ts_attr/, tabular_section/, form/, form_attr/, form_item/",
            ))
        }
    };
    let (extension, scope, method) =
        decode_scope(rest, is_method).ok_or_else(|| bad("malformed scope"))?;
    Ok(match method {
        Some(name) => GraphIdKind::Method { extension, scope, name },
        None => GraphIdKind::Module { extension, scope },
    })
}

fn decode_scope(
    rest: &[&str],
    is_method: bool,
) -> Option<(Option<String>, ModuleKey, Option<String>)> {
    // For a method id the trailing segment is the method name; module ids end at
    // the scope.
    let (scope, method) = if is_method {
        let (method, scope) = rest.split_last()?;
        if method.is_empty() {
            return None;
        }
        (scope, Some((*method).to_string()))
    } else {
        (rest, None)
    };
    let (extension, scope) = match scope {
        ["ext", ext, tail @ ..] => {
            let decoded = hir::graph_index::decode_ext_segment(ext)?;
            (Some(decoded), tail)
        }
        _ => (None, scope),
    };

    let key = match scope {
        ["common", name] if !name.is_empty() => ModuleKey::Common { name: name.to_string() },
        ["manager", mdo, name] if !name.is_empty() => {
            ModuleKey::Manager { mdo_type: parse_mdo(mdo)?, name: name.to_string() }
        }
        ["object", mdo, name] if !name.is_empty() => {
            ModuleKey::Object { mdo_type: parse_mdo(mdo)?, name: name.to_string() }
        }
        ["recordset", mdo, name] if !name.is_empty() => {
            ModuleKey::RecordSet { mdo_type: parse_mdo(mdo)?, name: name.to_string() }
        }
        _ => return None,
    };
    Some((extension, key, method))
}

fn parse_mdo(s: &str) -> Option<MdoType> {
    // Bilingual `MdoType: FromStr` accepts the English folder names we encode.
    s.parse().ok()
}
