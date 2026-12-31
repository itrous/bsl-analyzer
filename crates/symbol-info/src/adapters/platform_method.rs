use bsl_platform::{PlatformDataInner, PlatformMethod};
use ide_db::RootDatabase;
use smol_str::SmolStr;

use crate::adapters::params::build_platform_params;
use crate::domain::{MethodKind, SignatureSource, SymbolSignature, TypeRef};

pub(super) fn build(
    db: &dyn RootDatabase,
    type_name: &str,
    method_name: &str,
) -> Option<Vec<SymbolSignature>> {
    let platform = db.platform_data();
    let method = platform.get_method(type_name, method_name)?;
    let docs = platform.get_method_docs(method.id);
    Some(from_platform_method(platform, method, docs.as_ref()))
}

pub fn from_platform_method(
    platform: &PlatformDataInner,
    method: &PlatformMethod,
    docs: Option<&bsl_platform::MethodDocs>,
) -> Vec<SymbolSignature> {
    let mut signatures = Vec::new();
    signatures.push(build_signature_from_params(platform, method, &method.parameters, docs, None));
    for (candidate_ordinal, variant) in method.variants.iter().enumerate() {
        signatures.push(build_signature_from_params(
            platform,
            method,
            &variant.parameters,
            docs,
            Some(candidate_ordinal),
        ));
    }
    signatures
}

fn build_signature_from_params(
    platform: &PlatformDataInner,
    method: &PlatformMethod,
    parameters: &[bsl_platform::MethodParam],
    docs: Option<&bsl_platform::MethodDocs>,
    candidate_ordinal: Option<usize>,
) -> SymbolSignature {
    let kind =
        if method.return_type.is_some() { MethodKind::Function } else { MethodKind::Procedure };

    let display_name = docs
        .and_then(|d| d.syntax.split('(').next())
        .filter(|n| !n.is_empty() && !n.starts_with('<'))
        .map(SmolStr::new)
        .unwrap_or_else(|| method.name.clone());

    let english_name = method
        .english_name
        .rsplit_once('.')
        .map(|(_, n)| SmolStr::new(n))
        .unwrap_or_else(|| method.english_name.clone());

    let returns: Vec<TypeRef> = method
        .return_type
        .as_ref()
        .map(|r| {
            vec![TypeRef {
                russian: r.clone(),
                english: None,
                description: None,
                is_hyperlink: false,
            }]
        })
        .unwrap_or_default();

    let russian_type_name = platform
        .get_type(&method.type_name)
        .map(|ty| ty.name.clone())
        .unwrap_or_else(|| method.type_name.clone());

    SymbolSignature {
        candidate_ordinal,
        kind,
        name_russian: display_name,
        name_english: Some(english_name),
        qualifier: Some(SmolStr::from(format!("{}.", russian_type_name))),
        prefix: None,
        params: build_platform_params(parameters, docs),
        returns,
        purpose: docs.map(|d| d.description.clone()).filter(|s| !s.is_empty()),
        description: docs.map(|d| d.description.clone()).filter(|s| !s.is_empty()),
        examples: docs
            .map(|d| {
                d.examples
                    .iter()
                    .map(|e| crate::domain::CodeExample {
                        code: e.code.clone(),
                        description: e.description.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        notes: docs.and_then(|d| d.notes.clone()),
        deprecation: None,
        is_export: true,
        source: SignatureSource::Platform,
        method_id: None,
        platform_id: Some(method.id),
    }
}
