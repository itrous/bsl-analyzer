#[path = "platform_help_self/support.rs"]
mod support;

use bsl_platform::{install_platform_help, PlatformData, PlatformHelp, PlatformHelpRequest};
use ide_db::base_db::SourceDatabase;
use support::*;

#[test]
fn bundled_form_members_resolve_and_attested_methods_report_absence() {
    let help = PlatformHelp::without_io(&PlatformHelpRequest::Bundled).unwrap();
    let _ = install_platform_help(help);
    let (mut db, file_id, root) = database();
    assert_managed_form(root.path(), &db, file_id);
    assert!(!PlatformData::instance().all_types().is_empty());
    db.set_file_text(
        file_id,
        "Процедура Тест()\n    Закрыть();\n    Заголовок = Заголовок;\n    НеизвестнаяФормаФункция();\n    Значение = НеизвестноеИмяФормы;\nКонецПроцедуры\n",
    );
    let (calls, names) = unresolved(&db, file_id);
    assert!(!calls.iter().any(|name| name == "Закрыть"), "{calls:?}");
    assert!(
        calls.iter().any(|name| name == "НеизвестнаяФормаФункция"),
        "bundled 8.3.27 facts attest ClientApplicationForm methods: {calls:?}"
    );
    assert!(
        names.iter().any(|name| name == "НеизвестнаяФормаФункция"),
        "UnresolvedName reports the absent bare call alongside UnresolvedBareCall: {names:?}"
    );
    assert!(!names.iter().any(|name| name == "Заголовок"), "{names:?}");
    assert!(
        !names.iter().any(|name| name == "НеизвестноеИмяФормы"),
        "managed form properties stay open so a bare value read stays silent: {names:?}"
    );
}
