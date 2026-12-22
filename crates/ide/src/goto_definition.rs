use std::path::PathBuf;

use hir::{
    Definition, MetadataReferenceKind, ModuleId, SemanticSymbol, SemanticSymbolKind, Semantics,
    TypeKind,
};
use ide_db::{base_db::METADATA_SOURCE_ROOT, RootDatabase};
use syntax::{ast, ast::AstNode, SyntaxKind, TextRange, TextSize};
use vfs::FileId;

use crate::{NavigationTarget, SymbolKind};

pub fn goto_definition<DB: RootDatabase>(
    db: &DB,
    file_id: FileId,
    offset: TextSize,
) -> Option<NavigationTarget> {
    let _span =
        tracing::info_span!("goto_definition", ?file_id, offset = u32::from(offset)).entered();

    let sema = Semantics::new(db);
    if let Some(symbol) = sema.symbol_at(file_id, offset) {
        if let Some(nav) = semantic_symbol_to_navigation_target(db, &symbol) {
            return Some(nav);
        }
        if let Some(ty) = symbol.ty {
            if let Some(nav) = metadata_reference_to_navigation_target(db, file_id, ty) {
                return Some(nav);
            }
        }
    }

    // Fallback: the cursor is on the base method name inside a configuration-extension
    // annotation (`&Вместо`/`&Перед`/`&После`/`&ИзменениеИКонтроль`), which carries no
    // semantic symbol — jump to that method in the paired base module.
    goto_extension_annotation_target(db, file_id, offset)
}

pub(crate) fn metadata_reference_to_navigation_target<DB: RootDatabase>(
    db: &DB,
    from_file_id: FileId,
    ty: hir::TypeId,
) -> Option<NavigationTarget> {
    let TypeKind::MetadataReference { kind, name } = db.lookup_type(ty) else {
        return None;
    };
    let file_id = resolve_metadata_reference_xml_file(db, from_file_id, *kind, name.as_str())?;
    let range = metadata_reference_name_range(db, file_id, name.as_str())?;
    Some(NavigationTarget { file_id, range, name: name.clone(), kind: SymbolKind::Variable })
}

fn resolve_metadata_reference_xml_file<DB: RootDatabase>(
    db: &DB,
    from_file_id: FileId,
    kind: MetadataReferenceKind,
    name: &str,
) -> Option<FileId> {
    // Match each family's canonical semantic resolver order:
    // - EventSubscription & Subsystem walk `main` -> dependency extensions -> own extension.
    // - Role, ScheduledJob, HTTPService, WebService walk `main` -> own extension -> dependencies.
    let forward_chain =
        matches!(kind, MetadataReferenceKind::EventSubscription | MetadataReferenceKind::Subsystem);
    let visible_roots: Vec<PathBuf> = match db.visible_roots_for_file(from_file_id) {
        Some(visible) => {
            let mut roots = Vec::with_capacity(visible.chain.len() + 1);
            if let Some(main) = visible.main {
                roots.push(main);
            }
            if forward_chain {
                roots.extend(visible.chain.into_iter().map(|(_, path)| path));
            } else {
                roots.extend(visible.chain.into_iter().rev().map(|(_, path)| path));
            }
            roots
        }
        None => db.all_config_paths().into_iter().map(|(_, path)| path).collect(),
    };

    // Prefer the bootstrapped metadata substrate index so navigation matches the exact
    // FileId resolved by `resolve_*_for_file`, verifying that the declaration actually
    // parses in that root before returning its FileId.
    if let Some(rdb) = db.as_any().downcast_ref::<ide_db::RootDatabaseImpl>() {
        for config_root in &visible_roots {
            let Some(listing) = rdb.metadata_listing(&config_root.to_string_lossy()) else {
                continue;
            };
            let indexed = match kind {
                MetadataReferenceKind::Role => {
                    ide_db::metadata::resolve_role(rdb, listing, name.to_string()).and_then(|_| {
                        ide_db::metadata::role_index(rdb, listing).lookup(name).map(|ids| ids.main)
                    })
                }
                MetadataReferenceKind::EventSubscription => {
                    ide_db::metadata::resolve_event_subscription(rdb, listing, name.to_string())
                        .and_then(|_| {
                            ide_db::metadata::event_subscription_index(rdb, listing).lookup(name)
                        })
                }
                MetadataReferenceKind::ScheduledJob => {
                    ide_db::metadata::resolve_scheduled_job(rdb, listing, name.to_string())
                        .and_then(|_| {
                            ide_db::metadata::scheduled_job_index(rdb, listing).lookup(name)
                        })
                }
                MetadataReferenceKind::HttpService => {
                    ide_db::metadata::resolve_http_service(rdb, listing, name.to_string()).and_then(
                        |_| ide_db::metadata::http_service_index(rdb, listing).lookup(name),
                    )
                }
                MetadataReferenceKind::WebService => {
                    ide_db::metadata::resolve_web_service(rdb, listing, name.to_string()).and_then(
                        |_| ide_db::metadata::web_service_index(rdb, listing).lookup(name),
                    )
                }
                MetadataReferenceKind::Subsystem => {
                    ide_db::metadata::resolve_subsystem(rdb, listing, name.to_string())
                        .and_then(|_| ide_db::metadata::subsystem_index(rdb, listing).lookup(name))
                }
            };
            if let Some(file_id) = indexed {
                return Some(file_id);
            }
        }
    }

    let candidates = metadata_reference_xml_relative_paths(db, from_file_id, kind, name);
    let source_root_id = db.file_source_root_input(from_file_id).source_root_id(db);
    for config_root in &visible_roots {
        for (relative, modes) in &candidates {
            let candidate = config_root.join(relative).to_string_lossy().into_owned();
            for (idx, candidate_source_root) in
                [source_root_id, METADATA_SOURCE_ROOT].into_iter().enumerate()
            {
                if idx == 1 && candidate_source_root == source_root_id {
                    continue;
                }
                let Some(root_input) = db.try_source_root_input(candidate_source_root) else {
                    continue;
                };
                if let Some(file_id) = ide_db::base_db::resolve_vfs_path_ci_query(
                    db,
                    root_input,
                    candidate.clone(),
                    modes,
                ) {
                    return Some(file_id);
                }
            }
        }
    }
    None
}

fn metadata_reference_xml_relative_paths<DB: RootDatabase>(
    db: &DB,
    from_file_id: FileId,
    kind: MetadataReferenceKind,
    name: &str,
) -> Vec<(PathBuf, Vec<bsl_conventions::SegmentMatch>)> {
    let flat =
        |dir: &str| bsl_metadata::source_layout::metadata_descriptor_relative_paths(dir, name);
    match kind {
        MetadataReferenceKind::Role => flat("Roles"),
        MetadataReferenceKind::EventSubscription => flat("EventSubscriptions"),
        MetadataReferenceKind::ScheduledJob => flat("ScheduledJobs"),
        MetadataReferenceKind::HttpService => flat("HTTPServices"),
        MetadataReferenceKind::WebService => flat("WebServices"),
        // Subsystems nest on disk under `<Parent>/Subsystems/<Child>` in both layouts; use
        // the resolved subsystem's established parent chain when present, otherwise reconstruct
        // from `child_subsystems` and keep the flat top-level paths as a fallback.
        MetadataReferenceKind::Subsystem => {
            let mut candidates = Vec::new();
            if let Some(resolved) = db.resolve_subsystem(from_file_id, name) {
                if resolved.parent.is_some() {
                    let addr = resolved.address();
                    let chain: Vec<&str> = addr.split(".Subsystem.").collect();
                    candidates.extend(
                        bsl_metadata::source_layout::subsystem_descriptor_relative_paths(&chain),
                    );
                    candidates.extend(flat("Subsystems"));
                    return candidates;
                }
                if !resolved.source_roots.is_empty() {
                    return flat("Subsystems");
                }
            }
            let subsystems = db
                .subsystem_names(from_file_id)
                .into_iter()
                .filter_map(|subsystem_name| db.resolve_subsystem(from_file_id, &subsystem_name))
                .collect::<Vec<_>>();
            if let Some(chain) =
                subsystem_name_chain(subsystems.iter().map(|subsystem| subsystem.as_ref()), name)
            {
                candidates.extend(
                    bsl_metadata::source_layout::subsystem_descriptor_relative_paths(&chain),
                );
            }
            candidates.extend(flat("Subsystems"));
            candidates
        }
    }
}

/// Reconstruct the ancestor-to-leaf name chain of a (possibly nested) subsystem from the
/// flat subsystem list, where each subsystem records its direct children by name.
fn subsystem_name_chain<'a>(
    subsystems: impl IntoIterator<Item = &'a bsl_metadata::Subsystem>,
    name: &str,
) -> Option<Vec<&'a str>> {
    use std::collections::HashMap;
    use stdx::case::CaseExt;

    let subsystems = subsystems.into_iter().collect::<Vec<_>>();
    let target = subsystems.iter().find(|s| s.name().fold_lower() == name.fold_lower())?;
    let parent_of: HashMap<String, &str> = subsystems
        .iter()
        .flat_map(|parent| {
            parent.child_subsystems().iter().map(move |child| (child.fold_lower(), parent.name()))
        })
        .collect();

    let mut chain = vec![target.name()];
    let mut current = target.name();
    while let Some(parent) = parent_of.get(&current.fold_lower()) {
        if chain.iter().any(|n| n.fold_lower() == parent.fold_lower()) {
            break; // defensive: a malformed cyclic parent chain must not loop forever
        }
        chain.push(parent);
        current = parent;
    }
    chain.reverse();
    Some(chain)
}

#[cfg(test)]
fn subsystem_xml_relative_path<'a>(
    subsystems: impl IntoIterator<Item = &'a bsl_metadata::Subsystem>,
    name: &str,
) -> Option<PathBuf> {
    let chain = subsystem_name_chain(subsystems, name)?;
    bsl_metadata::source_layout::subsystem_descriptor_relative_paths(&chain)
        .into_iter()
        .next()
        .map(|(path, _)| path)
}

pub(crate) fn metadata_reference_name_range<DB: RootDatabase>(
    db: &DB,
    file_id: FileId,
    name: &str,
) -> Option<TextRange> {
    let text = db.file_text(file_id);
    let (start, end) = bsl_metadata::source_layout::find_descriptor_name_byte_range(&text, name)?;
    let start = u32::try_from(start).ok()?;
    let end = u32::try_from(end).ok()?;
    Some(TextRange::new(TextSize::from(start), TextSize::from(end)))
}

/// Resolve goto-definition when `offset` sits on the method-name string of a
/// configuration-extension annotation. The name resolves to the extended method in the base
/// module paired with this extension file; returns `None` for every other position.
fn goto_extension_annotation_target<DB: RootDatabase>(
    db: &DB,
    file_id: FileId,
    offset: TextSize,
) -> Option<NavigationTarget> {
    const ANNOTATION_KINDS: [SyntaxKind; 4] = [
        SyntaxKind::ANN_AROUND,
        SyntaxKind::ANN_BEFORE,
        SyntaxKind::ANN_AFTER,
        SyntaxKind::ANN_CHANGE_AND_VALIDATE,
    ];

    let root = db.parse(file_id).syntax_node();
    // The target name is a string literal; only trigger when the cursor is on that token.
    let token = root.token_at_offset(offset).find(|t| t.kind() == SyntaxKind::STRING)?;
    let annotation = token.parent_ancestors().find_map(ast::Annotation::cast)?;
    if !ANNOTATION_KINDS.contains(&annotation.kind_token()?.kind()) {
        return None;
    }

    // Resolve the method named by the literal directly under the cursor — not by re-scanning
    // the method's annotations — so an in-progress edit with several annotations still jumps to
    // exactly what the cursor is on.
    let target_name = hir::unquote_bsl_string(token.text());

    let base_file = ide_db::weaving_target(db, file_id)?.base_file(db);
    let base_symbols = db.symbol_tree(ModuleId::new(base_file));
    let base_method = base_symbols.find_method(&hir::Name::new(&target_name))?;

    Some(NavigationTarget {
        file_id: base_file,
        range: base_method.source_range,
        name: base_method.name.as_str().to_string(),
        kind: if base_method.is_function { SymbolKind::Function } else { SymbolKind::Procedure },
    })
}

fn semantic_symbol_to_navigation_target<DB: RootDatabase>(
    db: &DB,
    symbol: &SemanticSymbol,
) -> Option<NavigationTarget> {
    if let Some(definition) = &symbol.definition {
        if matches!(definition, Definition::Method(_) | Definition::Variable(_)) {
            return definition_to_navigation_target(db, definition);
        }
    }

    if let Some(declaration) = &symbol.declaration {
        return Some(NavigationTarget {
            file_id: declaration.file_id,
            range: declaration.range,
            name: declaration.name.as_str().to_string(),
            kind: symbol_kind_for_semantic(declaration.kind),
        });
    }

    let definition = symbol.definition.as_ref()?;
    definition_to_navigation_target(db, definition)
}

fn symbol_kind_for_semantic(kind: SemanticSymbolKind) -> SymbolKind {
    match kind {
        SemanticSymbolKind::Function | SemanticSymbolKind::Method => SymbolKind::Function,
        SemanticSymbolKind::Parameter | SemanticSymbolKind::Variable => SymbolKind::Variable,
        SemanticSymbolKind::Property
        | SemanticSymbolKind::Type
        | SemanticSymbolKind::Class
        | SemanticSymbolKind::Namespace => SymbolKind::Variable,
    }
}

fn definition_to_navigation_target<DB: RootDatabase>(
    db: &DB,
    definition: &Definition,
) -> Option<NavigationTarget> {
    match definition {
        Definition::Method(method_id) => {
            let file_id = method_id.module.file_id;
            let tree = db.item_tree_ref(file_id);
            let method = tree.method(method_id.local_id)?;
            Some(NavigationTarget {
                file_id,
                range: method.source_range(),
                name: method.name().as_str().to_string(),
                kind: if method.is_function() {
                    SymbolKind::Function
                } else {
                    SymbolKind::Procedure
                },
            })
        }
        Definition::Variable(var_id) => {
            let file_id = var_id.module.file_id;
            let tree = db.item_tree_ref(file_id);

            for (idx, item) in tree.top_level_items().iter().enumerate() {
                if idx == var_id.local_id as usize {
                    if let hir::ModItem::Variable(var_idx) = item {
                        let var = tree.variable(*var_idx);
                        let range = var.source_range;
                        let name = var.name.as_str().to_string();
                        return Some(NavigationTarget {
                            file_id,
                            range,
                            name,
                            kind: SymbolKind::Variable,
                        });
                    }
                }
            }
            None
        }
        Definition::Parameter { method_id, param_name, .. } => {
            let file_id = method_id.module.file_id;
            let tree = db.item_tree_ref(file_id);
            let range = tree.method(method_id.local_id)?.source_range();
            Some(NavigationTarget {
                file_id,
                range,
                name: param_name.as_str().to_string(),
                kind: SymbolKind::Variable,
            })
        }
        Definition::Local { method_id, var_name } => {
            let file_id = method_id.module.file_id;
            let tree = db.item_tree_ref(file_id);
            let range = tree.method(method_id.local_id)?.source_range();
            Some(NavigationTarget {
                file_id,
                range,
                name: var_name.as_str().to_string(),
                kind: SymbolKind::Variable,
            })
        }
        Definition::BuiltinFunction(_)
        | Definition::BuiltinMethodHandle { .. }
        | Definition::MdoCollectionType(_)
        | Definition::MdoObject { .. }
        | Definition::MdoManagerModule { .. }
        | Definition::Module(_)
        | Definition::VirtualTableField { .. }
        | Definition::Unresolved => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
    use ide_db::RootDatabaseImpl;
    use vfs::{file_set::FileSet, VfsPath};

    fn create_db_with_file(source: &str) -> (RootDatabaseImpl, FileId) {
        let mut db = RootDatabaseImpl::default();
        let file_id = FileId(0);

        let mut file_set = FileSet::new();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        db.set_file_text(file_id, source);

        (db, file_id)
    }

    #[test]
    fn test_goto_definition_method() {
        let source = r#"
Процедура МояПроцедура()
КонецПроцедуры

Функция Тест()
    МояПроцедура();
КонецФункции
        "#;

        let (db, file_id) = create_db_with_file(source);

        let call_offset = source.rfind("МояПроцедура").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_some());

        let target = target.unwrap();
        assert_eq!(target.file_id, file_id);
        assert_eq!(target.name, "МояПроцедура");
        assert_eq!(target.kind, SymbolKind::Procedure);
        assert!(!target.range.is_empty());
    }

    #[test]
    fn test_goto_definition_function() {
        let source = r#"
Функция МояФункция()
    Возврат 1;
КонецФункции

Процедура Тест()
    Результат = МояФункция();
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);

        let call_offset = source.rfind("МояФункция").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_some());

        let target = target.unwrap();
        assert_eq!(target.name, "МояФункция");
        assert_eq!(target.kind, SymbolKind::Function);
    }

    #[test]
    fn test_goto_definition_variable() {
        let source = r#"
Перем МодульнаяПеременная;

Процедура Тест()
    МодульнаяПеременная = 1;
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);

        let usage_offset = source.rfind("МодульнаяПеременная").unwrap();
        let offset = TextSize::from(usage_offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_some());

        let target = target.unwrap();
        assert_eq!(target.name, "МодульнаяПеременная");
        assert_eq!(target.kind, SymbolKind::Variable);
    }

    #[test]
    fn test_goto_definition_implicit_local_goes_to_first_assignment() {
        let source = r#"
Процедура Тест()
    НаборЗаписей = 10;
    Сообщить(НаборЗаписей);
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);

        let usage_offset = source.rfind("НаборЗаписей").unwrap();
        let target = goto_definition(&db, file_id, TextSize::from(usage_offset as u32))
            .expect("implicit local should have a navigation target");

        let def_offset = source.find("НаборЗаписей").unwrap() as u32;
        assert_eq!(target.file_id, file_id);
        assert_eq!(target.name, "НаборЗаписей");
        assert_eq!(target.kind, SymbolKind::Variable);
        assert_eq!(u32::from(target.range.start()), def_offset);
        let range_start: usize = target.range.start().into();
        let range_end: usize = target.range.end().into();
        assert_eq!(&source[range_start..range_end], "НаборЗаписей");
    }

    /// Which assignment an occurrence navigates to is a per-occurrence choice, and it
    /// stays one: an occurrence goes to the nearest preceding write, not to the first.
    /// This is deliberately unlike a `Перем`-declared variable, where every occurrence
    /// goes to the one declaration — navigation is the axis on which the two differ.
    ///
    /// Regression gate: green before and after the identity change. It is the gate that
    /// keeps the reference walk from collapsing navigation along with the key, and it
    /// needs a body with TWO assignments — with one, "always the first" and "the nearest
    /// preceding" answer alike and the gate proves nothing.
    #[test]
    fn test_goto_definition_implicit_local_takes_the_nearest_preceding_assignment() {
        let source = r#"
Процедура Тест()
    НаборЗаписей = 10;
    Сообщить(НаборЗаписей);
    НаборЗаписей = 20;
    Сообщить(НаборЗаписей);
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);
        let sites: Vec<usize> = {
            let mut found = Vec::new();
            let mut from = 0usize;
            while let Some(at) = source[from..].find("НаборЗаписей") {
                found.push(from + at);
                from += at + "НаборЗаписей".len();
            }
            found
        };
        assert_eq!(sites.len(), 4, "the input must carry two assignments and two reads");

        let expected = [sites[0], sites[0], sites[2], sites[2]];
        for (occurrence, want) in sites.iter().zip(expected) {
            let target = goto_definition(&db, file_id, TextSize::from(*occurrence as u32))
                .expect("an implicit local has a navigation target");
            assert_eq!(
                usize::try_from(u32::from(target.range.start())).unwrap(),
                want,
                "the occurrence at {occurrence} navigated to the wrong assignment"
            );
        }
    }

    #[test]
    fn test_goto_definition_case_insensitive() {
        let source = r#"
Процедура МояПроцедура()
КонецПроцедуры

Функция Тест()
    мояпроцедура();
КонецФункции
        "#;

        let (db, file_id) = create_db_with_file(source);

        let call_offset = source.find("мояпроцедура").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_some());

        let target = target.unwrap();
        assert_eq!(target.name, "МояПроцедура");
    }

    #[test]
    fn test_goto_definition_not_found() {
        let source = r#"
Процедура Тест()
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);

        let offset = source.find("Процедура").unwrap();
        let offset = TextSize::from(offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_none());
    }

    #[test]
    fn test_goto_definition_on_declaration() {
        let source = r#"
Процедура МояПроцедура()
КонецПроцедуры
        "#;

        let (db, file_id) = create_db_with_file(source);

        let decl_offset = source.find("МояПроцедура").unwrap();
        let offset = TextSize::from(decl_offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_some());

        let target = target.unwrap();
        assert_eq!(target.name, "МояПроцедура");
    }

    fn create_multi_file_db(files: &[(&str, &str)]) -> (RootDatabaseImpl, Vec<FileId>) {
        let mut db = RootDatabaseImpl::default();
        let mut file_ids = Vec::new();

        let mut file_set = FileSet::new();
        for (idx, (path, _)) in files.iter().enumerate() {
            let file_id = FileId(idx as u32);
            file_set.insert(file_id, VfsPath::new(path));
            file_ids.push(file_id);
        }

        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);

        for (file_id, (_, source)) in file_ids.iter().zip(files.iter()) {
            db.set_file_source_root(*file_id, SourceRootId(0));
            db.set_file_text(*file_id, source);
        }

        (db, file_ids)
    }

    #[test]
    fn test_goto_definition_cross_file() {
        let common_module = r#"
Функция ЭкспортнаяФункция() Экспорт
    Возврат 42;
КонецФункции
        "#;

        let form_module = r#"
Процедура Тест()
    Результат = ОбщийМодуль.ЭкспортнаяФункция();
КонецПроцедуры
        "#;

        let files = &[
            ("CommonModules/ОбщийМодуль/Ext/Module.bsl", common_module),
            ("Forms/Form1/Ext/Form/Module.bsl", form_module),
        ];

        let (db, file_ids) = create_multi_file_db(files);

        let call_offset = form_module.rfind("ЭкспортнаяФункция").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_ids[1], offset);
        assert!(target.is_some(), "Should resolve cross-file method call");

        let target = target.unwrap();
        assert_eq!(target.file_id, file_ids[0], "Should navigate to CommonModule file");
        assert_eq!(target.name, "ЭкспортнаяФункция");
        assert_eq!(target.kind, SymbolKind::Function);
    }

    /// Pairs of `Дважды` told apart by what navigation returns: their parameters and
    /// ranges differ, and so does their kind, so a lookup that prefers one kind of method
    /// over the other would settle on the wrong declaration for one of the pairs.
    const NAMESAKE_PAIRS: [(&str, &str, &str); 3] = [
        (
            "two functions",
            "Функция Дважды(Первый) Экспорт\n    Возврат 1;\nКонецФункции",
            "Функция Дважды(Второй, Третий) Экспорт\n    Возврат 2;\nКонецФункции",
        ),
        (
            "a function over a procedure",
            "Функция Дважды(Первый) Экспорт\n    Возврат 1;\nКонецФункции",
            "Процедура Дважды(Второй, Третий) Экспорт\nКонецПроцедуры",
        ),
        (
            "a procedure over a function",
            "Процедура Дважды(Первый) Экспорт\nКонецПроцедуры",
            "Функция Дважды(Второй, Третий) Экспорт\n    Возврат 2;\nКонецФункции",
        ),
    ];

    fn namesakes(top: &str, lower: &str) -> String {
        format!("{top}\n\n{lower}\n")
    }

    fn range_of(text: &str, part: &str) -> TextRange {
        let start = text.find(part).unwrap() as u32;
        TextRange::new(TextSize::from(start), TextSize::from(start + part.len() as u32))
    }

    #[test]
    fn test_goto_definition_namesake_local_call_opens_the_top_declaration() {
        for (label, top, lower) in NAMESAKE_PAIRS {
            for callee in ["Дважды", "ДВАЖДЫ", "дважды"] {
                let namesakes = namesakes(top, lower);
                let source =
                    format!("{namesakes}\nПроцедура Тест()\n    {callee}(1);\nКонецПроцедуры\n");
                let (db, file_id) = create_db_with_file(&source);

                let offset = TextSize::from(source.rfind(callee).unwrap() as u32);
                let target = goto_definition(&db, file_id, offset).expect("the call resolves");

                assert_eq!(target.file_id, file_id, "{label}: {callee}");
                assert_eq!(target.range, range_of(&source, top), "{label}: {callee}");
                assert_ne!(target.range, range_of(&source, lower), "{label}: {callee}");
            }
        }
    }

    #[test]
    fn test_goto_definition_namesake_cross_file_call_opens_the_top_declaration() {
        for (label, top, lower) in NAMESAKE_PAIRS {
            for callee in ["Дважды", "ДВАЖДЫ", "дважды"] {
                let namesakes = namesakes(top, lower);
                let caller =
                    format!("Процедура Тест()\n    ОбщийМодуль.{callee}(1);\nКонецПроцедуры\n");
                let files: &[(&str, &str)] = &[
                    ("CommonModules/ОбщийМодуль/Ext/Module.bsl", &namesakes),
                    ("Forms/Form1/Ext/Form/Module.bsl", &caller),
                ];
                let (db, file_ids) = create_multi_file_db(files);

                let offset = TextSize::from(caller.rfind(callee).unwrap() as u32);
                let target = goto_definition(&db, file_ids[1], offset).expect("the call resolves");

                assert_eq!(target.file_id, file_ids[0], "{label}: {callee}");
                assert_eq!(target.range, range_of(&namesakes, top), "{label}: {callee}");
                assert_ne!(target.range, range_of(&namesakes, lower), "{label}: {callee}");
            }
        }
    }

    /// Only a name is settled by first-wins: a definition that already names the lower
    /// declaration by its own key stays on that declaration.
    #[test]
    fn test_goto_definition_namesake_key_keeps_its_own_declaration() {
        for (label, top, lower) in NAMESAKE_PAIRS {
            let source = namesakes(top, lower);
            let (db, file_id) = create_db_with_file(&source);
            let method = |ordinal| {
                Definition::Method(hir::MethodId {
                    module: hir::ModuleId::new(file_id),
                    local_id: hir::MethodKey::nth("Дважды", ordinal),
                })
            };

            let upper = definition_to_navigation_target(&db, &method(0)).expect("the top key");
            let lower_target =
                definition_to_navigation_target(&db, &method(1)).expect("the lower key");

            assert_eq!(upper.range, range_of(&source, top), "{label}: ordinal 0");
            assert_eq!(lower_target.range, range_of(&source, lower), "{label}: ordinal 1");
        }
    }

    #[test]
    fn test_goto_definition_cross_file_case_insensitive() {
        let common_module = r#"
Функция МояФункция() Экспорт
    Возврат 1;
КонецФункции
        "#;

        let form_module = r#"
Процедура Тест()
    общиймодуль.мояфункция();
КонецПроцедуры
        "#;

        let files = &[
            ("CommonModules/ОбщийМодуль/Ext/Module.bsl", common_module),
            ("Forms/Form1/Ext/Form/Module.bsl", form_module),
        ];

        let (db, file_ids) = create_multi_file_db(files);

        let call_offset = form_module.find("мояфункция").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_ids[1], offset);
        assert!(target.is_some(), "Should resolve case-insensitive");

        let target = target.unwrap();
        assert_eq!(target.file_id, file_ids[0]);
        assert_eq!(target.name, "МояФункция");
    }

    #[test]
    fn test_goto_definition_cross_file_not_found() {
        let common_module = r#"
Функция СуществуетМетод() Экспорт
    Возврат 1;
КонецФункции
        "#;

        let form_module = r#"
Процедура Тест()
    ОбщийМодуль.НеСуществуетМетод();
КонецПроцедуры
        "#;

        let files = &[
            ("CommonModules/ОбщийМодуль/Ext/Module.bsl", common_module),
            ("Forms/Form1/Ext/Form/Module.bsl", form_module),
        ];

        let (db, file_ids) = create_multi_file_db(files);

        let call_offset = form_module.find("НеСуществуетМетод").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_ids[1], offset);
        assert!(target.is_none(), "Should not resolve non-existent method");
    }

    #[test]
    fn test_goto_definition_non_export_method() {
        let common_module = r#"
Функция ВнутренняяФункция()
    Возврат 1;
КонецФункции
        "#;

        let form_module = r#"
Процедура Тест()
    ОбщийМодуль.ВнутренняяФункция();
КонецПроцедуры
        "#;

        let files = &[
            ("CommonModules/ОбщийМодуль/Ext/Module.bsl", common_module),
            ("Forms/Form1/Ext/Form/Module.bsl", form_module),
        ];

        let (db, file_ids) = create_multi_file_db(files);

        let call_offset = form_module.find("ВнутренняяФункция").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_ids[1], offset);
        assert!(target.is_none(), "Should not navigate to non-export method");
    }

    #[test]
    fn test_goto_definition_same_file_still_works() {
        let source = r#"
Процедура МояПроцедура()
КонецПроцедуры

Функция Тест()
    МояПроцедура();
КонецФункции
        "#;

        let (db, file_id) = create_db_with_file(source);

        let call_offset = source.rfind("МояПроцедура").unwrap();
        let offset = TextSize::from(call_offset as u32);

        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_some(), "Same-file navigation should still work");

        let target = target.unwrap();
        assert_eq!(target.file_id, file_id);
        assert_eq!(target.name, "МояПроцедура");
    }

    fn create_db_with_two_files(
        caller_source: &str,
        caller_path: &str,
        manager_source: &str,
        manager_path: &str,
    ) -> (RootDatabaseImpl, FileId, FileId) {
        let mut db = RootDatabaseImpl::default();
        let caller_file = FileId(0);
        let manager_file = FileId(1);

        let mut file_set = FileSet::new();
        file_set.insert(caller_file, VfsPath::new(caller_path));
        file_set.insert(manager_file, VfsPath::new(manager_path));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(caller_file, SourceRootId(0));
        db.set_file_source_root(manager_file, SourceRootId(0));

        db.set_file_text(caller_file, caller_source);
        db.set_file_text(manager_file, manager_source);

        (db, caller_file, manager_file)
    }

    #[test]
    fn test_goto_definition_manager_module_method() {
        let caller_source = r#"
Процедура Тест()
    РегистрыСведений.ТестовыйРегистр.МетодМенеджера();
КонецПроцедуры
        "#;

        let manager_source = r#"
Процедура МетодМенеджера() Экспорт
    // Implementation
КонецПроцедуры
        "#;

        let (db, caller_file, manager_file) = create_db_with_two_files(
            caller_source,
            "/test/Catalogs/Test/Ext/ObjectModule.bsl",
            manager_source,
            "/test/InformationRegisters/ТестовыйРегистр/Ext/ManagerModule.bsl",
        );

        let offset = TextSize::from(caller_source.rfind("МетодМенеджера").unwrap() as u32);

        let result = goto_definition(&db, caller_file, offset);

        assert!(result.is_some(), "Should resolve manager module method");
        let nav = result.unwrap();
        assert_eq!(nav.file_id, manager_file);
        assert_eq!(nav.name, "МетодМенеджера");
        assert_eq!(nav.kind, SymbolKind::Procedure);
    }

    #[test]
    fn test_goto_definition_manager_module_method_not_exported() {
        let caller_source = r#"
Процедура Тест()
    Документы.ТестовыйДокумент.ВнутреннийМетод();
КонецПроцедуры
        "#;

        let manager_source = r#"
Процедура ВнутреннийМетод()
    // NOT exported - should not be resolvable
КонецПроцедуры
        "#;

        let (db, caller_file, _manager_file) = create_db_with_two_files(
            caller_source,
            "/test/Catalogs/Test/Ext/ObjectModule.bsl",
            manager_source,
            "/test/Documents/ТестовыйДокумент/Ext/ManagerModule.bsl",
        );

        let offset = TextSize::from(caller_source.rfind("ВнутреннийМетод").unwrap() as u32);
        let result = goto_definition(&db, caller_file, offset);

        assert!(result.is_none(), "Non-exported methods should not resolve");
    }

    #[test]
    fn test_goto_definition_manager_module_metadata_not_found() {
        let caller_source = r#"
Процедура Тест()
    Справочники.НесуществующийОбъект.Метод();
КонецПроцедуры
        "#;

        let (db, caller_file) = create_db_with_file(caller_source);

        let offset = TextSize::from(caller_source.rfind("Метод").unwrap() as u32);
        let result = goto_definition(&db, caller_file, offset);

        assert!(result.is_none(), "Should not resolve non-existent metadata object");
    }

    #[test]
    fn test_goto_definition_keyword_method_after_dot_returns_none() {
        let source = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ 1";
    Результат = Запрос.Выполнить();
КонецПроцедуры
        "#;
        let (db, file_id) = create_db_with_file(source);

        let offset = TextSize::from(source.rfind("Выполнить").unwrap() as u32);
        let target = goto_definition(&db, file_id, offset);
        assert!(target.is_none(), "platform method navigation must be None, got: {target:?}");
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_goto_definition_platform_method_does_not_leak_to_workspace_module() {
        let bogus = r#"
Функция Выполнить() Экспорт
    Возврат "не должно резолвиться";
КонецФункции
        "#;
        let caller = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ 1";
    Результат = Запрос.Выполнить();
КонецПроцедуры
        "#;

        let files = &[
            ("CommonModules/Запрос/Ext/Module.bsl", bogus),
            ("Forms/Form1/Ext/Form/Module.bsl", caller),
        ];
        let (db, file_ids) = create_multi_file_db(files);

        let offset = TextSize::from(caller.rfind("Выполнить").unwrap() as u32);
        let target = goto_definition(&db, file_ids[1], offset);

        if let Some(t) = target {
            assert_ne!(
                t.file_id, file_ids[0],
                "goto must not leak from platform method to a workspace module that happens to share the receiver's name"
            );
        }
    }

    #[test]
    fn test_goto_definition_manager_module_case_insensitive() {
        let caller_source = r#"
Процедура Тест()
    // Lowercase call
    регистрысведений.тестовыйрегистр.методменеджера();
КонецПроцедуры
        "#;

        let manager_source = r#"
Процедура МетодМенеджера() Экспорт
КонецПроцедуры
        "#;

        let (db, caller_file, manager_file) = create_db_with_two_files(
            caller_source,
            "/test/Catalogs/Test/Ext/ObjectModule.bsl",
            manager_source,
            "/test/InformationRegisters/тестовыйрегистр/Ext/ManagerModule.bsl",
        );

        let offset = TextSize::from(caller_source.rfind("методменеджера").unwrap() as u32);
        let result = goto_definition(&db, caller_file, offset);

        assert!(result.is_some());
        let nav = result.unwrap();
        assert_eq!(nav.file_id, manager_file);
        assert_eq!(nav.name, "МетодМенеджера");
    }

    #[test]
    fn subsystem_path_is_flat_for_top_level() {
        use bsl_metadata::Subsystem;
        let subsystems = vec![Subsystem::new("Продажи")];
        assert_eq!(
            subsystem_xml_relative_path(&subsystems, "Продажи"),
            Some(PathBuf::from("Subsystems").join("Продажи.xml")),
        );
    }

    #[test]
    fn subsystem_path_is_nested_for_child_subsystems() {
        use bsl_metadata::Subsystem;
        let subsystems = vec![
            Subsystem::new("Продажи").with_child_subsystems(vec!["Опт".to_string()]),
            Subsystem::new("Опт").with_child_subsystems(vec!["Регионы".to_string()]),
            Subsystem::new("Регионы"),
        ];
        assert_eq!(
            subsystem_xml_relative_path(&subsystems, "Регионы"),
            Some(
                PathBuf::from("Subsystems")
                    .join("Продажи")
                    .join("Subsystems")
                    .join("Опт")
                    .join("Subsystems")
                    .join("Регионы.xml")
            ),
        );
    }

    #[test]
    fn subsystem_path_none_for_unknown_name() {
        use bsl_metadata::Subsystem;
        let subsystems = vec![Subsystem::new("Продажи")];
        assert_eq!(subsystem_xml_relative_path(&subsystems, "НетТакой"), None);
    }

    #[test]
    fn metadata_reference_subsystem_goto_uses_listed_substrate() {
        use ide_db::metadata::{MetadataListingData, SubsystemEntry};

        fn subsystem_xml(name: &str, children: &[&str]) -> String {
            let child_tags = children
                .iter()
                .map(|child| format!("        <Subsystem>{child}</Subsystem>"))
                .collect::<Vec<_>>()
                .join("\n");
            let children_block = if child_tags.is_empty() {
                String::new()
            } else {
                format!("\n{child_tags}\n        ")
            };
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
    <Subsystem uuid="00000000-0000-0000-0000-000000000095">
        <Properties>
            <Name>{name}</Name>
            <Content/>
        </Properties>
        <ChildObjects>{children_block}</ChildObjects>
    </Subsystem>
</MetaDataObject>"#
            )
        }

        let temp = stdx::test_temp::tempdir().unwrap();
        let root = temp.path().join("cf");
        let parent_path = root.join("Subsystems/Родитель.xml");
        let child_path = root.join("Subsystems/Родитель/Subsystems/Дочерняя.xml");
        std::fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(child_path.parent().unwrap()).unwrap();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();

        let parent_file = FileId(30);
        let child_file = FileId(31);
        let consumer_file = FileId(32);
        let consumer_path = root.join("GotoConsumer.bsl");

        let mut db = RootDatabaseImpl::new();
        let mut file_set = FileSet::new();
        file_set.insert(parent_file, VfsPath::new(parent_path.to_string_lossy().as_ref()));
        file_set.insert(child_file, VfsPath::new(child_path.to_string_lossy().as_ref()));
        file_set.insert(consumer_file, VfsPath::new(consumer_path.to_string_lossy().as_ref()));
        db.set_source_root(SourceRootId(1), SourceRoot::new_local(file_set));
        db.set_file_source_root(parent_file, SourceRootId(1));
        db.set_file_source_root(child_file, SourceRootId(1));
        db.set_file_source_root(consumer_file, SourceRootId(1));
        db.set_file_text(parent_file, &subsystem_xml("Родитель", &["Дочерняя"]));
        db.set_file_text(child_file, &subsystem_xml("Дочерняя", &[]));
        db.set_file_text(consumer_file, "Процедура Т() КонецПроцедуры");

        db.set_all_config_paths(vec![(None, root.clone())], None);
        db.set_metadata_listing(
            &root.to_string_lossy(),
            MetadataListingData {
                common_attributes: Vec::new(),
                document_journals: Vec::new(),
                document_journals_incomplete: false,
                entries: Vec::new(),
                defined_types: Vec::new(),
                common_modules: Vec::new(),
                event_subscriptions: Vec::new(),
                scheduled_jobs: Vec::new(),
                roles: Vec::new(),
                http_services: Vec::new(),
                web_services: Vec::new(),
                integration_services: Vec::new(),
                subsystems: vec![
                    SubsystemEntry { name: "Родитель".to_string(), main: parent_file },
                    SubsystemEntry { name: "Дочерняя".to_string(), main: child_file },
                ],
            },
        );

        let paths = metadata_reference_xml_relative_paths(
            &db,
            consumer_file,
            MetadataReferenceKind::Subsystem,
            "Дочерняя",
        );

        let just_paths: Vec<&PathBuf> = paths.iter().map(|(p, _)| p).collect();
        assert_eq!(
            just_paths,
            vec![
                &PathBuf::from("Subsystems")
                    .join("Родитель")
                    .join("Subsystems")
                    .join("Дочерняя.xml"),
                &PathBuf::from("Subsystems")
                    .join("Родитель")
                    .join("Subsystems")
                    .join("Дочерняя")
                    .join("Дочерняя.mdo"),
                &PathBuf::from("Subsystems").join("Дочерняя.xml"),
                &PathBuf::from("Subsystems").join("Дочерняя").join("Дочерняя.mdo"),
            ]
        );
    }

    #[test]
    fn goto_definition_navigates_to_edt_role_and_nested_subsystem_mdo() {
        use ide_db::base_db::SourceRoot;
        use ide_db::metadata::{MetadataListingData, SubsystemEntry};
        use vfs::{FileSet, VfsPath};

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Configuration")).unwrap();
        std::fs::write(
            root.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>App</name></mdclass:Configuration>"#,
        )
        .unwrap();
        let role_path = root.join("Roles/Админ/Админ.mdo");
        let parent_path = root.join("Subsystems/Родитель/Родитель.mdo");
        let child_path = root.join("Subsystems/Родитель/Subsystems/Дочерняя/Дочерняя.mdo");
        for p in [&role_path, &parent_path, &child_path] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        let role_xml = r#"<mdclass:Role xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111111"><name>Админ</name></mdclass:Role>"#;
        let parent_xml = r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111112"><name>Родитель</name><subsystems>Дочерняя</subsystems></mdclass:Subsystem>"#;
        let child_xml = r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-1111-1111-111111111113"><name>Дочерняя</name></mdclass:Subsystem>"#;
        std::fs::write(&role_path, role_xml).unwrap();
        std::fs::write(&parent_path, parent_xml).unwrap();
        std::fs::write(&child_path, child_xml).unwrap();

        let consumer_file = FileId(0);
        let role_file = FileId(1);
        let parent_file = FileId(2);
        let child_file = FileId(3);

        let mut db = RootDatabaseImpl::new();
        let mut bsl_set = FileSet::new();
        bsl_set.insert(consumer_file, VfsPath::new(root.join("CommonModules/M/Module.bsl")));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(bsl_set));
        db.set_file_source_root(consumer_file, SourceRootId(0));
        db.set_file_text(consumer_file, "");

        let mut meta_set = FileSet::new();
        meta_set.insert(role_file, VfsPath::new(role_path));
        meta_set.insert(parent_file, VfsPath::new(parent_path));
        meta_set.insert(child_file, VfsPath::new(child_path));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(meta_set));
        for (fid, xml) in
            [(role_file, role_xml), (parent_file, parent_xml), (child_file, child_xml)]
        {
            db.set_file_source_root(fid, METADATA_SOURCE_ROOT);
            db.set_file_text(fid, xml);
        }
        db.set_all_config_paths(vec![(None, root.to_path_buf())], None);
        db.set_metadata_listing(
            &root.to_string_lossy(),
            MetadataListingData {
                common_attributes: Vec::new(),
                document_journals: Vec::new(),
                document_journals_incomplete: false,
                entries: Vec::new(),
                defined_types: Vec::new(),
                common_modules: Vec::new(),
                event_subscriptions: Vec::new(),
                scheduled_jobs: Vec::new(),
                roles: Vec::new(),
                http_services: Vec::new(),
                web_services: Vec::new(),
                integration_services: Vec::new(),
                subsystems: vec![
                    SubsystemEntry { name: "Родитель".to_string(), main: parent_file },
                    SubsystemEntry { name: "Дочерняя".to_string(), main: child_file },
                ],
            },
        );

        let resolved_role = resolve_metadata_reference_xml_file(
            &db,
            consumer_file,
            MetadataReferenceKind::Role,
            "Админ",
        );
        assert_eq!(resolved_role, Some(role_file));
        let role_range = metadata_reference_name_range(&db, role_file, "Админ").unwrap();
        assert_eq!(
            &role_xml[usize::from(role_range.start())..usize::from(role_range.end())],
            "Админ"
        );

        let resolved_sub = resolve_metadata_reference_xml_file(
            &db,
            consumer_file,
            MetadataReferenceKind::Subsystem,
            "Дочерняя",
        );
        assert_eq!(resolved_sub, Some(child_file));
        let sub_range = metadata_reference_name_range(&db, child_file, "Дочерняя").unwrap();
        assert_eq!(
            &child_xml[usize::from(sub_range.start())..usize::from(sub_range.end())],
            "Дочерняя"
        );
    }

    #[test]
    fn goto_definition_respects_extension_visibility_and_top_level_subsystem_identity() {
        use ide_db::base_db::SourceRoot;
        use ide_db::metadata::{MetadataListingData, RoleEntry, SubsystemEntry};
        use vfs::{FileSet, VfsPath};

        // 1. Two independent extensions A (EDT) and B (Designer) both declare Role `R`:
        // navigating from B must resolve B's role, never invisible A's `.mdo`.
        let mut db = RootDatabaseImpl::new();
        let consumer_b = FileId(0);
        let role_a = FileId(1);
        let role_b = FileId(2);
        let mut bsl_set = FileSet::new();
        bsl_set.insert(consumer_b, VfsPath::new("/B/CommonModules/M/Ext/Module.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(bsl_set));
        db.set_file_source_root(consumer_b, SourceRootId(0));
        db.set_file_text(consumer_b, "");

        let mut meta_set = FileSet::new();
        meta_set.insert(role_a, VfsPath::new("/A/Roles/R/R.mdo"));
        meta_set.insert(role_b, VfsPath::new("/B/Roles/R.xml"));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(meta_set));
        db.set_file_source_root(role_a, METADATA_SOURCE_ROOT);
        db.set_file_text(
            role_a,
            r#"<m:Role xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-4111-8111-111111111111"><name>R</name></m:Role>"#,
        );
        db.set_file_source_root(role_b, METADATA_SOURCE_ROOT);
        db.set_file_text(
            role_b,
            r#"<MetaDataObject><Role uuid="22222222-2222-4222-8222-222222222222"><Properties><Name>R</Name></Properties></Role></MetaDataObject>"#,
        );
        db.set_all_config_paths(
            vec![(Some("A".into()), PathBuf::from("/A")), (Some("B".into()), PathBuf::from("/B"))],
            None,
        );
        db.set_metadata_listing(
            "/A",
            MetadataListingData {
                roles: vec![RoleEntry { name: "R".into(), main: role_a, rights: None }],
                ..MetadataListingData::default()
            },
        );
        db.set_metadata_listing(
            "/B",
            MetadataListingData {
                roles: vec![RoleEntry { name: "R".into(), main: role_b, rights: None }],
                ..MetadataListingData::default()
            },
        );
        assert_eq!(
            resolve_metadata_reference_xml_file(&db, consumer_b, MetadataReferenceKind::Role, "R"),
            Some(role_b)
        );

        // 1b. When B depends on A and B's role has a broken UUID, navigation falls back to A's
        // parsed role (matching `resolve_role_for_file`), and for EventSubscription (forward chain)
        // dependency A wins over B (matching `resolve_event_subscription_for_file`).
        let mut dep_snap = (*db.workspace_configs_snapshot()).clone();
        dep_snap.closures[1] = vec![0];
        db.set_workspace_configs_snapshot(dep_snap);
        db.set_file_text(
            role_b,
            r#"<MetaDataObject><Role uuid="bad"><Properties><Name>R</Name></Properties></Role></MetaDataObject>"#,
        );
        assert_eq!(
            db.resolve_role_for_file(consumer_b, "R").unwrap().uuid().to_string(),
            "11111111-1111-4111-8111-111111111111"
        );
        assert_eq!(
            resolve_metadata_reference_xml_file(&db, consumer_b, MetadataReferenceKind::Role, "R"),
            Some(role_a)
        );

        let sub_a_fid = FileId(10);
        let sub_b_fid = FileId(11);
        let mut meta_ext = db.source_root_input(METADATA_SOURCE_ROOT).root(&db).file_set().clone();
        meta_ext.insert(sub_a_fid, VfsPath::new("/A/EventSubscriptions/S/S.mdo"));
        meta_ext.insert(sub_b_fid, VfsPath::new("/B/EventSubscriptions/S/S.mdo"));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(meta_ext));
        db.set_file_source_root(sub_a_fid, METADATA_SOURCE_ROOT);
        db.set_file_text(
            sub_a_fid,
            r#"<m:EventSubscription xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-4111-8111-111111111111"><name>S</name><handler>CommonModule.A.Run</handler></m:EventSubscription>"#,
        );
        db.set_file_source_root(sub_b_fid, METADATA_SOURCE_ROOT);
        db.set_file_text(
            sub_b_fid,
            r#"<m:EventSubscription xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="22222222-2222-4222-8222-222222222222"><name>S</name><handler>CommonModule.B.Run</handler></m:EventSubscription>"#,
        );
        db.set_metadata_listing(
            "/A",
            MetadataListingData {
                roles: vec![RoleEntry { name: "R".into(), main: role_a, rights: None }],
                event_subscriptions: vec![ide_db::metadata::EventSubscriptionEntry {
                    name: "S".into(),
                    main: sub_a_fid,
                }],
                ..MetadataListingData::default()
            },
        );
        db.set_metadata_listing(
            "/B",
            MetadataListingData {
                roles: vec![RoleEntry { name: "R".into(), main: role_b, rights: None }],
                event_subscriptions: vec![ide_db::metadata::EventSubscriptionEntry {
                    name: "S".into(),
                    main: sub_b_fid,
                }],
                ..MetadataListingData::default()
            },
        );
        assert_eq!(
            db.resolve_event_subscription_for_file(consumer_b, "S").unwrap().handler_string(),
            "CommonModule.A.Run"
        );
        assert_eq!(
            resolve_metadata_reference_xml_file(
                &db,
                consumer_b,
                MetadataReferenceKind::EventSubscription,
                "S"
            ),
            Some(sub_a_fid)
        );

        // 2. Duplicate short name `Z` (nested under `A` and top-level `Z`):
        // navigation must open the exact top-level `Z/Z.mdo` resolved by `subsystem_index`.
        let mut db2 = RootDatabaseImpl::new();
        let consumer2 = FileId(0);
        let sub_a = FileId(2);
        let sub_az = FileId(3);
        let sub_z = FileId(4);
        let mut bsl2 = FileSet::new();
        bsl2.insert(consumer2, VfsPath::new("/p/CommonModules/M/Module.bsl"));
        db2.set_source_root(SourceRootId(0), SourceRoot::new_local(bsl2));
        db2.set_file_source_root(consumer2, SourceRootId(0));
        db2.set_file_text(consumer2, "");
        let mut meta2 = FileSet::new();
        meta2.insert(sub_a, VfsPath::new("/p/Subsystems/A/A.mdo"));
        meta2.insert(sub_az, VfsPath::new("/p/Subsystems/A/Subsystems/Z/Z.mdo"));
        meta2.insert(sub_z, VfsPath::new("/p/Subsystems/Z/Z.mdo"));
        db2.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(meta2));
        for (fid, xml) in [
            (
                sub_a,
                r#"<m:Subsystem xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-4111-8111-111111111111"><name>A</name><subsystems>Z</subsystems></m:Subsystem>"#,
            ),
            (
                sub_az,
                r#"<m:Subsystem xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-4111-8111-111111111112"><name>Z</name></m:Subsystem>"#,
            ),
            (
                sub_z,
                r#"<m:Subsystem xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="11111111-1111-4111-8111-111111111113"><name>Z</name></m:Subsystem>"#,
            ),
        ] {
            db2.set_file_source_root(fid, METADATA_SOURCE_ROOT);
            db2.set_file_text(fid, xml);
        }
        db2.set_all_config_paths(vec![(None, PathBuf::from("/p"))], None);
        db2.set_metadata_listing(
            "/p",
            MetadataListingData {
                subsystems: vec![
                    SubsystemEntry { name: "A".into(), main: sub_a },
                    SubsystemEntry { name: "Z".into(), main: sub_az },
                    SubsystemEntry { name: "Z".into(), main: sub_z },
                ],
                ..MetadataListingData::default()
            },
        );
        assert_eq!(db2.resolve_subsystem_for_file(consumer2, "Z").unwrap().address(), "Z");
        assert_eq!(
            resolve_metadata_reference_xml_file(
                &db2,
                consumer2,
                MetadataReferenceKind::Subsystem,
                "Z"
            ),
            Some(sub_z)
        );
    }

    /// A module variable named like a metadata plural must win over the plural:
    /// the cascade asks the metadata collection before module variables, so the
    /// declaration would otherwise be unreachable from its own uses.
    #[test]
    fn goto_module_variable_named_like_metadata_plural() {
        let source = r#"Перем Справочники;

Функция Тест()
    Рез = Справочники;
    Возврат Рез;
КонецФункции
"#;
        let (db, file_id) = create_db_with_file(source);
        let use_offset = source.rfind("Справочники").unwrap();
        let target = goto_definition(&db, file_id, TextSize::from(use_offset as u32));
        assert!(
            target.is_some(),
            "a module variable named like a metadata plural must be reachable from its use"
        );
        let target = target.expect("checked above");
        assert_eq!(target.name, "Справочники");
    }
}
