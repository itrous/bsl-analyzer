//! How a constructor of a platform type is named and shown.

use std::fmt::Write;

use bsl_platform::{MethodParam, PlatformConstructor, PlatformDataInner};

use super::{
    callable_identity, context_names, display_type_name, doc_parameter, example, format_doc_body,
    parameter, SyntaxCallable, SyntaxDocumentation, SyntaxHelpItem,
};

/// A constructor's signature as its reference identity spells it.
pub(super) fn constructor_signature(item: &PlatformConstructor) -> String {
    callable_identity(None, &item.parameters, std::iter::empty::<(Option<&str>, &[MethodParam])>())
}

/// The one name of a constructor in the catalog, a search document and a card: its variant's,
/// or its signature where the help names no variant, so that two overloads never share a name.
pub(super) fn constructor_name(item: &PlatformConstructor) -> String {
    item.variant_name.as_ref().map_or_else(|| constructor_signature(item), ToString::to_string)
}

/// The title a constructor's search document carries. A hit is matched back to it.
pub(super) fn constructor_title(item: &PlatformConstructor) -> String {
    format!("Новый {} ({})", item.type_name, constructor_name(item))
}

pub(super) fn constructor_card(
    platform: &PlatformDataInner,
    constructor: &PlatformConstructor,
) -> (String, SyntaxHelpItem) {
    let owner = display_type_name(&constructor.type_name);
    let mut out = format!("# Конструктор: Новый {owner}\n\n");
    format_constructor(&mut out, platform, &owner, constructor);
    let constructor = callable_from_constructor(platform, constructor);
    (out, SyntaxHelpItem::Constructor { constructor })
}

pub(super) fn callable_from_constructor(
    platform: &PlatformDataInner,
    constructor: &PlatformConstructor,
) -> SyntaxCallable {
    let owner = display_type_name(&constructor.type_name);
    SyntaxCallable {
        name: "Новый".to_owned(),
        english_name: Some("New".to_owned()),
        owner_type: Some(owner.clone()),
        variant_name: Some(constructor_name(constructor)),
        return_type: Some(owner),
        parameters: constructor.parameters.iter().map(parameter).collect(),
        variants: Vec::new(),
        min_version: constructor.min_version.as_ref().map(ToString::to_string),
        contexts: context_names(constructor.context),
        documentation: platform.get_constructor_docs(constructor.id).as_ref().map(|docs| {
            SyntaxDocumentation {
                syntax: docs.syntax.clone(),
                description: docs.description.clone(),
                parameters: docs.params.iter().map(doc_parameter).collect(),
                examples: docs.examples.iter().map(example).collect(),
                notes: docs.notes.clone(),
                see_also: docs.see_also.clone(),
            }
        }),
    }
}

/// The documented syntax and description of one constructor. The signature is put together
/// from the parameters only where the help has no syntax of its own.
pub(super) fn format_constructor(
    out: &mut String,
    platform: &PlatformDataInner,
    type_name: &str,
    constructor: &PlatformConstructor,
) {
    let docs = platform.get_constructor_docs(constructor.id);
    match docs.as_ref().filter(|docs| !docs.syntax.is_empty()) {
        Some(docs) => {
            let _ = writeln!(out, "```bsl\n{}\n```\n", docs.syntax);
        }
        None => format_constructor_signature(
            out,
            &display_type_name(type_name),
            &constructor.parameters,
        ),
    }
    if let Some(docs) = docs.as_ref() {
        let notes = docs.notes.as_deref();
        format_doc_body(out, &docs.description, &docs.params, &docs.examples, notes);
    }
}

fn format_constructor_signature(out: &mut String, type_name: &str, params: &[MethodParam]) {
    let _ = write!(out, "```bsl\nНовый {type_name}(");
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
    let _ = writeln!(out, ")\n```\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The structured card always carried the documented syntax; the text beside it showed one
    /// put together from the parameters.
    #[test]
    fn the_text_of_a_constructor_card_shows_the_documented_syntax() {
        let platform = PlatformDataInner::instance();
        let constructor = &platform.get_constructors("Массив")[0];
        let (text, item) = constructor_card(platform, constructor);
        let SyntaxHelpItem::Constructor { constructor } = item else {
            panic!("a constructor opens a constructor card")
        };
        let syntax = constructor.documentation.expect("the constructor is documented").syntax;
        assert!(syntax.starts_with("Новый Массив("), "{syntax}");
        assert!(text.contains(&format!("```bsl\n{syntax}\n```")), "{text}");
    }

    #[test]
    fn overloads_without_a_variant_name_do_not_share_a_name() {
        let platform = PlatformDataInner::instance();
        let mut plain = platform.get_constructors("Массив")[0].clone();
        assert!(!plain.parameters.is_empty(), "the premise: this overload takes a parameter");
        assert_eq!(Some(constructor_name(&plain).as_str()), plain.variant_name.as_deref());

        plain.variant_name = None;
        let mut empty = plain.clone();
        empty.parameters.clear();
        assert_ne!(constructor_title(&plain), constructor_title(&empty));
        for item in [&plain, &empty] {
            let name = constructor_name(item);
            assert_eq!(super::super::reference_for_constructor(platform, item).name, name);
            assert!(constructor_title(item).contains(&name), "{name}");
            let card = callable_from_constructor(platform, item);
            assert_eq!(card.variant_name, Some(name));
        }
    }
}
