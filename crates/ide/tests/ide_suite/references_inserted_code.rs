//! References standing in the `#Вставка` blocks of an extension method: code that runs,
//! though the extension module's own parse keeps it as raw tokens.

use ide::{
    find_references_by_name, Analysis, AnchorStaleReason, DocumentHighlightKind, ReferenceAnchor,
    ReferenceArea, ReferencesOutcome, ReferencesRequest, ReferencesResult,
};
use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
use ide_db::RootDatabaseImpl;
use vfs::{FileId, FileSet, VfsPath};

const EXTENSION: FileId = FileId(2);

const PRICES: &str = "\
Функция Курс(Валюта) Экспорт
КонецФункции
";

const MANAGER: &str = "\
Функция Остаток() Экспорт
КонецФункции
";

fn db_with_extension(extension: &str) -> RootDatabaseImpl {
    let files = [
        ("/ws/src/cf/CommonModules/Цены/Ext/Module.bsl", PRICES),
        ("/ws/src/cf/Catalogs/Склады/Ext/ManagerModule.bsl", MANAGER),
        ("/ws/src/cfe/CommonModules/Общий/Ext/Module.bsl", extension),
    ];
    let mut db = RootDatabaseImpl::new();
    let mut file_set = FileSet::default();
    for (id, (path, _)) in files.iter().enumerate() {
        file_set.insert(FileId(id as u32), VfsPath::new(*path));
    }
    db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
    for (id, (_, text)) in files.iter().enumerate() {
        db.set_file_source_root(FileId(id as u32), SourceRootId(0));
        db.set_file_text(FileId(id as u32), text);
    }
    db
}

fn references(db: &RootDatabaseImpl, anchor: ReferenceAnchor) -> ReferencesResult {
    let request = ReferencesRequest {
        anchor,
        anchor_files: None,
        area: ReferenceArea::default(),
        kinds: None,
        include_declaration: false,
        max_files: 100,
    };
    find_references_by_name(db, &request, &[])
}

/// The hits in the extension as `line of the source: kind`, with the method each stands in.
fn extension_hits(db: &RootDatabaseImpl, anchor: ReferenceAnchor) -> Vec<String> {
    let result = references(db, anchor);
    assert_eq!(result.outcome, ReferencesOutcome::Resolved);
    let text = db.file_text(EXTENSION);
    let hits = result.hits.iter().filter(|hit| hit.file_id == EXTENSION);
    hits.map(|hit| {
        let start = usize::from(hit.range.start());
        let line = text[..start].matches('\n').count();
        let method = hit.enclosing_range.expect("the hit stands in a method");
        assert!(method.contains_range(hit.range));
        format!("{line} {} {}", &text[hit.range], hit.kind.as_str())
    })
    .collect()
}

fn named(name: &str) -> ReferenceAnchor {
    ReferenceAnchor::Name(name.to_owned())
}

const CHANGED: &str = "\
&ИзменениеИКонтроль(\"Правка\")
Процедура Р_Правка()
    Цены.Курс(1);
    #Вставка
    Цены.Курс(2);
    Своя(Справочники.Склады.Остаток());
    #КонецВставки
    #Удаление
    Цены.Курс(3);
    Своя(Справочники.Склады.Остаток());
    #КонецУдаления
    Если Истина Тогда
        #Вставка
        Сумма = Цены.Курс(4) + Цены.Курс(5);
        Счётчик = 1;
        #КонецВставки
    КонецЕсли;
КонецПроцедуры

Процедура Своя(Сумма)
    Цены.Курс(6);
КонецПроцедуры
";

#[test]
fn inserted_references_are_found_and_deleted_ones_are_not() {
    let db = db_with_extension(CHANGED);

    assert_eq!(
        extension_hits(&db, named("Цены.Курс")),
        ["2 Курс call", "4 Курс call", "13 Курс call", "13 Курс call", "20 Курс call"]
    );
    let declared = |file_id, line, column| ReferenceAnchor::Position { file_id, line, column };
    assert_eq!(extension_hits(&db, declared(EXTENSION, 19, 12)), ["5 Своя call"]);
    assert_eq!(extension_hits(&db, declared(FileId(1), 0, 9)), ["5 Остаток call"]);
}

/// A call in an insertion anchors the same search as a call anywhere else, by position and
/// by the quoted line; a deleted call anchors nothing.
#[test]
fn an_inserted_call_anchors_a_search() {
    let db = db_with_extension(CHANGED);
    let by_name = references(&db, named("Цены.Курс"));
    let quoted = |content: &str| ReferenceAnchor::Text {
        file_id: EXTENSION,
        line: None,
        column: None,
        content: content.to_owned(),
    };

    for anchor in [
        ReferenceAnchor::Position { file_id: EXTENSION, line: 4, column: 9 },
        quoted("Цены.Курс(2);"),
    ] {
        assert_eq!(references(&db, anchor).hits, by_name.hits);
    }
    assert_eq!(
        references(&db, ReferenceAnchor::Position { file_id: EXTENSION, line: 8, column: 9 })
            .outcome,
        ReferencesOutcome::NotFound
    );
    assert_eq!(
        references(&db, quoted("Цены.Курс(3);")).outcome,
        ReferencesOutcome::AnchorStale {
            reason: AnchorStaleReason::NameNotResolved,
            line_matches: 1
        }
    );
}

/// The name of a parameter or of a variable assigned in the insertion is not the module.
#[test]
fn a_local_of_the_method_hides_the_module_in_an_insertion() {
    let method = |parameter: &str, inserted: &str| {
        format!(
            "&ИзменениеИКонтроль(\"Правка\")\nПроцедура Р_Правка({parameter})\n\
             #Вставка\n{inserted}\n#КонецВставки\nКонецПроцедуры\n"
        )
    };
    for (parameter, inserted, expected) in [
        ("", "Цены.Курс(1);", &["3 Курс call"][..]),
        ("Цены", "Цены.Курс(1);", &[]),
        ("", "Цены = Новый Структура; Цены.Курс(1);", &[]),
    ] {
        let db = db_with_extension(&method(parameter, inserted));
        assert_eq!(extension_hits(&db, named("Цены.Курс")), expected, "{parameter:?} {inserted}");
    }
}

#[test]
fn references_follow_an_edit_of_the_insertion() {
    let mut db = db_with_extension(CHANGED);
    let edited = CHANGED.replace("Цены.Курс(2);", "Сообщить(2);");
    db.set_file_text(EXTENSION, &edited);
    assert_eq!(
        extension_hits(&db, named("Цены.Курс")),
        ["2 Курс call", "13 Курс call", "13 Курс call", "20 Курс call"]
    );
    db.set_file_text(EXTENSION, &edited.replace("&ИзменениеИКонтроль", "&Вместо"));
    assert_eq!(extension_hits(&db, named("Цены.Курс")), ["2 Курс call", "20 Курс call"]);
}

/// Rename and highlight read the same walk: a name left behind in an insertion is code that
/// stops working, and a member of another object that is spelled the same is not the name.
#[test]
fn rename_and_highlight_reach_into_an_insertion() {
    const COUNTER: &str = "\
Перем Счётчик;

&ИзменениеИКонтроль(\"Правка\")
Процедура Р_Правка()
    #Вставка
    Счётчик = Счётчик + 1;
    Строка.Счётчик = 2;
    #КонецВставки
    #Удаление
    Счётчик = 0;
    #КонецУдаления
КонецПроцедуры
";
    let analysis = Analysis::from_database(db_with_extension(COUNTER));
    let offsets: Vec<u32> = COUNTER.match_indices("Счётчик").map(|(at, _)| at as u32).collect();
    let [declared, written, read, _member, _deleted] = offsets[..] else { panic!("{offsets:?}") };

    let renamed = analysis.rename(EXTENSION, declared, "Итог").expect("a module variable");
    let mut edits: Vec<u32> = renamed.iter().map(|edit| edit.range.start().into()).collect();
    edits.sort_unstable();
    assert_eq!(edits, [declared, written, read]);

    for cursor in [declared, read] {
        let mut highlights: Vec<(u32, DocumentHighlightKind)> = analysis
            .document_highlights(EXTENSION, cursor)
            .iter()
            .map(|highlight| (highlight.range.start().into(), highlight.kind))
            .collect();
        highlights.sort_by_key(|(at, _)| *at);
        assert_eq!(
            highlights,
            [
                (declared, DocumentHighlightKind::Text),
                (written, DocumentHighlightKind::Write),
                (read, DocumentHighlightKind::Read),
            ]
        );
    }
}
