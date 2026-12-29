use smol_str::SmolStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformType {
    pub name: SmolStr,
    pub english_name: SmolStr,
    pub min_version: Option<SmolStr>,
    pub removed_in: Option<SmolStr>,
    pub context: Option<ContextAvailability>,
    pub iter_element_types: Vec<SmolStr>,
    /// XDTO type name declared by the type's help page, when present. Some
    /// configuration XML serializes attribute types by this name rather than
    /// the class name (e.g. `ГрафическаяСхема` ↔ `FlowchartContextType`).
    pub xdto_name: Option<SmolStr>,
}

/// The base platform types that corpus extension families widen, each paired
/// with the family that widens it (English canonical names).
///
/// The list lives here as the single source of truth shared by the attestation
/// curating tests and `hir-ty`'s standalone receiver gate: a corpus type in
/// this list may have its own platform methods attested for composite checks
/// (such as a form module's implicit receiver), but a standalone
/// `PlatformObject` of that type is not a closed receiver because extensions
/// (and, for forms, module exports) add members at run time.
pub const FORM_EXTENSION_TARGETS: &[(&str, &str)] = &[
    // 13 `Client application form extension for ...` / `Managed form extension for ...` types.
    ("ClientApplicationForm", "client application / managed form extensions"),
    // 31 thick-client `<owner> form extension` types (`Catalog item form extension`, ...).
    ("Form", "<owner> form extensions of the ordinary form"),
    // 18 `Form field extension for a ...`, 11 `Tested form field extension for a ...`.
    ("FormField", "form field extensions"),
    // 7 `Form group extension for a ...`.
    ("FormGroup", "form group extensions"),
    // 8 `Form table extension for ...`.
    ("FormTable", "form table extensions"),
    // 2 `Form decoration extension for ...`.
    ("FormDecoration", "form decoration extensions"),
    // 3 `Form item addition extension for ...`.
    ("FormItemAddition", "form item addition extensions"),
    // `Form extension for a HTML document field` (12 properties) widens this field type.
    // The PDF counterpart has no field type of its own in the corpus to list.
    ("HTMLDocumentField", "form extension for a HTML document field"),
    // `<owner> table box extension` types of the ordinary form widen one table box.
    ("TableBox", "<owner> table box extensions of the ordinary form"),
];

impl PlatformType {
    /// Whether this corpus type is a placeholder-suffixed metadata family
    /// (`СправочникОбъект.<Имя справочника>` / `CatalogObject.<Catalog name>`)
    /// rather than a concrete standalone platform type.
    pub fn is_templated(&self) -> bool {
        self.name.contains('.') || self.english_name.contains('.')
    }

    /// Whether this corpus type is a base type widened at run time by a
    /// platform extension family (see [`FORM_EXTENSION_TARGETS`]).
    pub fn is_extension_target(&self) -> bool {
        FORM_EXTENSION_TARGETS
            .iter()
            .any(|(target, _)| self.english_name.as_str().eq_ignore_ascii_case(target))
    }

    /// Whether this corpus type is itself an extension type that widens another
    /// type (`Client application form extension for documents`,
    /// `Catalog item form extension`, `Filter table box extension`).
    ///
    /// Matched by whole alphanumeric words (`extension` / `расширение`), so
    /// standalone types whose name embeds the word (`ConfigurationExtension`)
    /// are excluded.
    pub fn is_extension_type(&self) -> bool {
        self.english_name
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.eq_ignore_ascii_case("extension"))
            || self
                .name
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| stdx::case::eq_ignore_case(word, "расширение"))
    }

    /// Heap bytes owned by this type, memoised by `bsl-platform`'s
    /// `platform_type_query` for Salsa's `heap_size` hook: its name/version/XDTO
    /// `SmolStr`s (spilled ones only) plus the element-type vec. `context` is
    /// `Copy` and owns no heap. New heap-owning fields must be added here too.
    pub fn is_removed_in(&self, target: Option<&str>) -> bool {
        crate::PlatformVersion::is_removed_in_target(self.removed_in.as_deref(), target)
    }

    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::smol_str_bytes(self.name.len())
            + stdx::heap::smol_str_bytes(self.english_name.len())
            + self.min_version.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + self.removed_in.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + self.xdto_name.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + stdx::heap::vec_bytes::<SmolStr>(self.iter_element_types.len())
            + self
                .iter_element_types
                .iter()
                .map(|s| stdx::heap::smol_str_bytes(s.len()))
                .sum::<usize>()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformMethod {
    pub id: u32,
    pub type_name: SmolStr,
    pub name: SmolStr,
    pub english_name: SmolStr,
    pub return_type: Option<SmolStr>,
    pub parameters: Vec<MethodParam>,
    pub variants: Vec<MethodVariant>,
    pub min_version: Option<SmolStr>,
    pub removed_in: Option<SmolStr>,
    pub context: Option<ContextAvailability>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodVariant {
    pub variant_name: Option<SmolStr>,
    pub parameters: Vec<MethodParam>,
}

impl PlatformMethod {
    pub fn is_removed_in(&self, target: Option<&str>) -> bool {
        crate::PlatformVersion::is_removed_in_target(self.removed_in.as_deref(), target)
    }

    /// Heap bytes owned by this method, memoised by `bsl-platform`'s
    /// `platform_method_query`/`type_methods_query`/`manager_methods_query`/
    /// `prefixed_method_query`/`global_member_method_query` for Salsa's
    /// `heap_size` hook: its name/version `SmolStr`s plus the parameter and
    /// overload-variant vecs. `id`/`context` are `Copy` and own no heap. New
    /// heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::smol_str_bytes(self.type_name.len())
            + stdx::heap::smol_str_bytes(self.name.len())
            + stdx::heap::smol_str_bytes(self.english_name.len())
            + self.return_type.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + stdx::heap::vec_bytes::<MethodParam>(self.parameters.len())
            + self.parameters.iter().map(MethodParam::estimated_heap_size).sum::<usize>()
            + stdx::heap::vec_bytes::<MethodVariant>(self.variants.len())
            + self.variants.iter().map(MethodVariant::estimated_heap_size).sum::<usize>()
            + self.min_version.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + self.removed_in.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
    }
}

impl MethodVariant {
    /// Heap bytes owned by this overload variant: its name plus the parameter
    /// vec and each parameter's own owned payload.
    pub fn estimated_heap_size(&self) -> usize {
        self.variant_name.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + stdx::heap::vec_bytes::<MethodParam>(self.parameters.len())
            + self.parameters.iter().map(MethodParam::estimated_heap_size).sum::<usize>()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalFunction {
    pub id: u32,
    pub name: SmolStr,
    pub english_name: SmolStr,
    pub return_type: Option<SmolStr>,
    pub parameters: Vec<MethodParam>,
    pub variants: Vec<GlobalFunctionVariant>,
    pub min_version: Option<SmolStr>,
    pub removed_in: Option<SmolStr>,
    pub context: Option<ContextAvailability>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalFunctionVariant {
    pub variant_name: Option<SmolStr>,
    pub parameters: Vec<MethodParam>,
}

impl GlobalFunction {
    pub fn is_removed_in(&self, target: Option<&str>) -> bool {
        crate::PlatformVersion::is_removed_in_target(self.removed_in.as_deref(), target)
    }

    /// Zero-based index of the source-path parameter when this global function moves a file
    /// (leaving the destination path as a created file rather than a deleted one).
    pub fn move_source_param_index(&self) -> Option<usize> {
        if self.english_name.eq_ignore_ascii_case("MoveFile")
            || self.english_name.eq_ignore_ascii_case("MoveFileAsync")
            || stdx::case::eq_ignore_case(&self.name, "ПереместитьФайл")
            || stdx::case::eq_ignore_case(&self.name, "ПереместитьФайлАсинх")
        {
            Some(0)
        } else if self.english_name.eq_ignore_ascii_case("BeginMovingFile")
            || stdx::case::eq_ignore_case(&self.name, "НачатьПеремещениеФайла")
        {
            Some(1)
        } else {
            None
        }
    }

    /// Heap bytes owned by this global function, memoised by `bsl-platform`'s
    /// `global_function_query` for Salsa's `heap_size` hook: its name/version
    /// `SmolStr`s plus the parameter and overload-variant vecs. New
    /// heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::smol_str_bytes(self.name.len())
            + stdx::heap::smol_str_bytes(self.english_name.len())
            + self.return_type.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + stdx::heap::vec_bytes::<MethodParam>(self.parameters.len())
            + self.parameters.iter().map(MethodParam::estimated_heap_size).sum::<usize>()
            + stdx::heap::vec_bytes::<GlobalFunctionVariant>(self.variants.len())
            + self.variants.iter().map(GlobalFunctionVariant::estimated_heap_size).sum::<usize>()
            + self.min_version.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + self.removed_in.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
    }
}

impl GlobalFunctionVariant {
    /// Heap bytes owned by this overload variant: its name plus the parameter
    /// vec and each parameter's own owned payload.
    pub fn estimated_heap_size(&self) -> usize {
        self.variant_name.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + stdx::heap::vec_bytes::<MethodParam>(self.parameters.len())
            + self.parameters.iter().map(MethodParam::estimated_heap_size).sum::<usize>()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformConstructor {
    pub id: u32,
    pub type_name: SmolStr,
    pub variant_name: Option<SmolStr>,
    pub parameters: Vec<MethodParam>,
    pub min_version: Option<SmolStr>,
    pub context: Option<ContextAvailability>,
}

impl PlatformConstructor {
    /// Heap bytes owned by this constructor overload, memoised by
    /// `bsl-platform`'s `platform_constructors_query` for Salsa's `heap_size`
    /// hook: its name/version `SmolStr`s plus the parameter vec. New
    /// heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::smol_str_bytes(self.type_name.len())
            + self.variant_name.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + stdx::heap::vec_bytes::<MethodParam>(self.parameters.len())
            + self.parameters.iter().map(MethodParam::estimated_heap_size).sum::<usize>()
            + self.min_version.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformProperty {
    pub id: u32,
    pub type_name: SmolStr,
    pub name: SmolStr,
    pub english_name: SmolStr,
    /// Additional English lookup names the platform recognizes for this property.
    pub english_aliases: Vec<SmolStr>,
    pub property_types: Vec<SmolStr>,
    pub is_readonly: bool,
    pub min_version: Option<SmolStr>,
    pub removed_in: Option<SmolStr>,
    pub context: Option<ContextAvailability>,
}

impl PlatformProperty {
    pub fn is_removed_in(&self, target: Option<&str>) -> bool {
        crate::PlatformVersion::is_removed_in_target(self.removed_in.as_deref(), target)
    }
    /// Heap bytes owned by this property, memoised by `bsl-platform`'s
    /// `platform_property_query`/`type_properties_query`/`global_property_query`
    /// for Salsa's `heap_size` hook: its name/version `SmolStr`s plus the
    /// property-type vec. `id`/`is_readonly`/`context` are `Copy` and own no
    /// heap. New heap-owning fields must be added here too.
    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::smol_str_bytes(self.type_name.len())
            + stdx::heap::smol_str_bytes(self.name.len())
            + stdx::heap::smol_str_bytes(self.english_name.len())
            + stdx::heap::vec_bytes::<SmolStr>(self.english_aliases.len())
            + self
                .english_aliases
                .iter()
                .map(|s| stdx::heap::smol_str_bytes(s.len()))
                .sum::<usize>()
            + stdx::heap::vec_bytes::<SmolStr>(self.property_types.len())
            + self.property_types.iter().map(|s| stdx::heap::smol_str_bytes(s.len())).sum::<usize>()
            + self.min_version.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + self.removed_in.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
    }
}

/// How a parameter is passed: `ByVal` copies the argument, `ByRef` can write back into the
/// caller's variable. One notion for both the `Знач` of a user method in the source and the
/// curated fact about a platform parameter, so the two sides cannot drift into two enums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ParamPassing {
    ByVal,
    ByRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodParam {
    pub name: SmolStr,
    pub param_type: Option<SmolStr>,
    pub is_optional: bool,
    pub is_variadic: bool,
    /// How the platform passes this parameter. `None` means unknown: the corpus states nothing
    /// about it and no attestation covers it. That is not the same as `ByVal`.
    pub passing: Option<ParamPassing>,
    /// The call's result is the text of this argument, or text derived from it by a transformation
    /// that preserves what the text says. Curated, additive: `false` means "not known to", never
    /// "known not to", so a missing record cannot produce a finding that is not there.
    pub result_follows_argument_text: bool,
    /// The platform release in which this parameter first appeared, as the curated overlay
    /// states it (`8.3.21`); `None` is unknown, which says nothing about its age. The extract
    /// carries a version per function, never per parameter.
    pub min_version: Option<SmolStr>,
}

impl MethodParam {
    /// Heap bytes owned by this parameter: its name/type/version `SmolStr`s (spilled
    /// ones only). `is_optional`/`is_variadic`/`passing` are `Copy` and own no heap.
    pub fn estimated_heap_size(&self) -> usize {
        stdx::heap::smol_str_bytes(self.name.len())
            + self.param_type.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
            + self.min_version.as_ref().map_or(0, |s| stdx::heap::smol_str_bytes(s.len()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextAvailability {
    pub thick_client: bool,
    pub thin_client: bool,
    pub web_client: bool,
    pub server: bool,
    pub mobile_client: bool,
    pub external_connection: bool,
}

impl ContextAvailability {
    /// Availability of an entry the syntax helper leaves unmarked. The helper writes a
    /// "Доступность" list only where the platform restricts an entry, so a missing list means
    /// "everywhere" — the opposite of an entry marked available in no context at all.
    pub const UNRESTRICTED: Self = Self {
        thick_client: true,
        thin_client: true,
        web_client: true,
        server: true,
        mobile_client: true,
        external_connection: true,
    };

    /// Availability of an entry whose markup may be absent, with [`Self::UNRESTRICTED`]
    /// standing in for the missing one. Every consumer must read a missing markup the same
    /// way, so the rule lives here rather than in each of them. A card of a property takes
    /// the markup from `PlatformDataInner::property_availability` first: a value of an
    /// enumeration has none of its own and follows its type.
    pub fn effective(context: Option<&Self>) -> Self {
        context.copied().unwrap_or(Self::UNRESTRICTED)
    }
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawPlatformGlobalKind {
    Function,
    Property,
    SystemEnum,
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct RawPlatformGlobalSymbol {
    pub canonical_ru: &'static str,
    pub canonical_en: &'static str,
    pub kind: RawPlatformGlobalKind,
    /// Bit layout is attested in `data/global_catalog.json`.
    pub environment_mask: u8,
    pub writable: bool,
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct RawPlatformGlobalCatalogMetadata {
    pub schema_version: u32,
    pub platform_version: &'static str,
    pub edt_version: &'static str,
    pub global_context_sha256: &'static str,
    pub system_enums_sha256: &'static str,
    pub complete_global_context: bool,
    pub complete_system_enums: bool,
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct RawPlatformGlobalCatalogRelease {
    pub metadata: RawPlatformGlobalCatalogMetadata,
    pub symbols: &'static [RawPlatformGlobalSymbol],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodDocs {
    pub method_id: u32,
    pub syntax: String,
    pub description: String,
    pub params: Vec<ParamDocs>,
    pub examples: Vec<CodeExample>,
    pub notes: Option<String>,
    pub see_also: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamDocs {
    pub name: SmolStr,
    pub description: String,
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeExample {
    pub code: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstructorDocs {
    pub constructor_id: u32,
    pub syntax: String,
    pub description: String,
    pub params: Vec<ParamDocs>,
    pub examples: Vec<CodeExample>,
    pub notes: Option<String>,
    pub see_also: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyDocs {
    pub property_id: u32,
    pub description: String,
    pub notes: Option<String>,
    pub see_also: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct KeywordDocs {
    pub keyword_ru: SmolStr,
    pub keyword_en: SmolStr,
    pub syntax: String,
    pub description: String,
    pub params: Vec<ParamDocs>,
    pub min_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_method_heap_counts_params_and_spilled_strings() {
        let long_type_name = "ПользовательскийТипСДлиннымИменем";
        let method = PlatformMethod {
            id: 1,
            type_name: SmolStr::new(long_type_name),
            name: SmolStr::new("Метод"),
            english_name: SmolStr::new("Method"),
            return_type: Some(SmolStr::new(long_type_name)),
            parameters: vec![
                MethodParam {
                    name: SmolStr::new("ПараметрСДлиннымИменемБезИнлайна"),
                    param_type: Some(SmolStr::new(long_type_name)),
                    is_optional: false,
                    is_variadic: false,
                    passing: None,
                    result_follows_argument_text: false,
                    min_version: None,
                },
                MethodParam {
                    name: SmolStr::new("Второй"),
                    param_type: None,
                    is_optional: true,
                    is_variadic: false,
                    passing: None,
                    result_follows_argument_text: false,
                    min_version: None,
                },
            ],
            variants: vec![],
            min_version: None,
            removed_in: None,
            context: None,
        };

        let long_bytes = long_type_name.len();
        let bytes = method.estimated_heap_size();
        // At least the two spilled-`SmolStr` occurrences that appear verbatim
        // (`type_name`/`return_type`); well under a kilobyte for two params.
        assert!(bytes > long_bytes * 2);
        assert!(bytes < 1024);
    }
}
