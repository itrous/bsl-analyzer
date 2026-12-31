use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{BodyEvents, Expr, ExprId, IdConversion, LocalRange, StaticStringValue};
use stdx::case::eq_ignore_case;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Brainoverload, MetadataTag::Suspicious, MetadataTag::Unpredictable],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

fn is_str_template_call_name(name: &str) -> bool {
    eq_ignore_case(name, "стршаблон") || eq_ignore_case(name, "strtemplate")
}

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::IncorrectUseOfStrTemplate;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let body = ctx.body();
    let has_candidate = body.exprs_iter().any(|(_, expr)| {
        let Expr::Call { callee, .. } = expr else {
            return false;
        };
        matches!(body.expr(ExprId::from_idx(*callee)), Expr::Path(name) if is_str_template_call_name(name.as_str()))
    });
    if !has_candidate {
        return;
    }

    let infer = ctx.infer();
    let events = BodyEvents::collect(body);
    let mut candidates: Vec<(ExprId, ExprId, usize)> = Vec::new();

    for stmt_events in events.stmts() {
        for root in stmt_events.roots.iter() {
            for call_site in root.calls.iter() {
                if body.is_recovered(call_site.call) {
                    continue;
                }
                let Expr::Call { callee, args } = body.expr(call_site.call) else {
                    continue;
                };
                let callee_id = ExprId::from_idx(*callee);
                let Expr::Path(name) = body.expr(callee_id) else {
                    continue;
                };
                if !is_str_template_call_name(name.as_str()) || infer.is_user_call(callee_id) {
                    continue;
                }
                let Some(&first_arg) = args.first() else {
                    continue;
                };
                let template_expr_id = ExprId::from_idx(first_arg);
                candidates.push((call_site.call, template_expr_id, args.len() - 1));
            }
        }
    }

    if candidates.is_empty() {
        return;
    }

    let template_exprs: Vec<ExprId> = candidates.iter().map(|(_, expr, _)| *expr).collect();
    let resolved_map = ctx.static_string_values(&template_exprs);
    let source_map = ctx.source_map();

    for (call_expr_id, template_expr_id, param_count) in candidates {
        let Some(resolved) = resolved_map.get(&template_expr_id) else {
            continue;
        };
        let is_var_ref = matches!(body.expr(template_expr_id), Expr::Path(_));
        if !template_is_wrong(resolved, param_count, is_var_ref) {
            continue;
        }
        let (range_expr, message) = match resolved {
            StaticStringValue::Literal(template_string) if is_var_ref => (
                template_expr_id,
                format!(
                    "Template '{}' requires {} parameters but {} provided",
                    template_string.chars().take(50).collect::<String>(),
                    count_required_params(template_string),
                    param_count
                ),
            ),
            _ => (call_expr_id, "Некорректное использование СтрШаблон".to_string()),
        };

        if let Some(range) = source_map.expr_range(range_expr) {
            acc.push(Diagnostic {
                code,
                message,
                severity: ctx.severity(code),
                range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }
}

fn template_is_wrong(template: &StaticStringValue, param_count: usize, is_var_ref: bool) -> bool {
    match template {
        StaticStringValue::Literal(text) => {
            (is_var_ref || !text.is_empty()) && is_wrong_str_template(text, param_count)
        }
        StaticStringValue::Multilingual(branches)
        | StaticStringValue::PartialMultilingual(branches) => branches
            .iter()
            .any(|(_, text)| !text.is_empty() && is_wrong_str_template(text, param_count)),
        StaticStringValue::MultilingualDynamicLang(branches) => {
            !branches.is_empty()
                && branches
                    .iter()
                    .all(|(_, text)| !text.is_empty() && is_wrong_str_template(text, param_count))
        }
    }
}

fn is_wrong_str_template(template_string: &str, used_params_count: usize) -> bool {
    let is_wrong_call = compare_template_and_params(template_string, used_params_count);
    if !is_wrong_call {
        return false;
    }

    let cleaned = remove_double_percent(template_string);
    compare_template_and_params(&cleaned, used_params_count)
}

fn remove_double_percent(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'%' && bytes[i + 1] == b'%' {
            i += 2;
        } else {
            result.push(bytes[i] as char);
            i += 1;
        }
    }
    result
}

fn parse_placeholder(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    if pos >= bytes.len() || bytes[pos] != b'%' {
        return None;
    }

    let start = pos + 1;
    if start >= bytes.len() {
        return None;
    }

    if bytes[start] == b'(' {
        let num_start = start + 1;
        let mut num_end = num_start;
        while num_end < bytes.len() && bytes[num_end].is_ascii_digit() {
            num_end += 1;
        }
        if num_end > num_start && num_end < bytes.len() && bytes[num_end] == b')' {
            let num_str = std::str::from_utf8(&bytes[num_start..num_end]).ok()?;
            let num: usize = num_str.parse().ok()?;
            return Some((num, num_end - pos + 1));
        }
        return None;
    }

    let mut num_end = start;
    while num_end < bytes.len() && bytes[num_end].is_ascii_digit() {
        num_end += 1;
    }
    if num_end > start {
        let num_str = std::str::from_utf8(&bytes[start..num_end]).ok()?;
        let num: usize = num_str.parse().ok()?;
        return Some((num, num_end - pos));
    }

    None
}

fn is_valid_placeholder(num: usize) -> bool {
    (1..=10).contains(&num)
}

#[allow(clippy::nonminimal_bool)]
fn compare_template_and_params(template_string: &str, used_params_count: usize) -> bool {
    let bytes = template_string.as_bytes();
    let have_params = used_params_count > 0;

    let mut has_valid_placeholder = false;
    let mut has_wrong_number = false;
    let mut used_placeholders = [false; 11];

    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
                i += 2;
                continue;
            }

            if let Some((num, len)) = parse_placeholder(bytes, i) {
                if is_valid_placeholder(num) {
                    has_valid_placeholder = true;
                    used_placeholders[num] = true;
                    if num > used_params_count {
                        return true;
                    }
                } else {
                    has_wrong_number = true;
                }
                i += len;
                continue;
            }
        }
        i += 1;
    }

    if has_wrong_number {
        return true;
    }
    if has_valid_placeholder && !have_params {
        return true;
    }
    if !has_valid_placeholder && have_params {
        return true;
    }

    if has_valid_placeholder {
        for &used in used_placeholders.iter().take(used_params_count + 1).skip(1) {
            if !used {
                return true;
            }
        }
    }

    false
}

fn count_required_params(template_string: &str) -> usize {
    let bytes = template_string.as_bytes();
    let mut max_param = 0;

    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
                i += 2;
                continue;
            }

            if let Some((num, len)) = parse_placeholder(bytes, i) {
                if is_valid_placeholder(num) {
                    max_param = max_param.max(num);
                }
                i += len;
                continue;
            }
        }
        i += 1;
    }

    max_param
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_hir_diagnostic, format_diags};
    use crate::DiagnosticCode;
    use expect_test::expect;

    #[test]
    fn test_correct_usage() {
        let code = r#"
Процедура Тест()
    Г = СтрШаблон("Наименование (версия %1)", Версия());
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_missing_parameter() {
        let code = r#"
Процедура Тест()
    А = СтрШаблон("Наименование (версия %1)");
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#"
            IncorrectUseOfStrTemplate @ 3:9..3:46
              message: Некорректное использование СтрШаблон
              severity: Blocker"#]]
        .assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_insufficient_arguments() {
        let code = r#"
Процедура Тест()
    Б = СтрШаблон("%1 (версия %2)", Наименование);
КонецПроцедуры
"#;
        let diagnostics = check_hir_diagnostic(code);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#"
            IncorrectUseOfStrTemplate @ 3:9..3:50
              message: Некорректное использование СтрШаблон
              severity: Blocker"#]]
        .assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_comprehensive() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"Процедура Метод()

    А = СтрШаблон("Наименование (версия %1)"); // ошибка

    Б = СтрШаблон("%1 (версия %2)", Наименование); // ошибка

    К = СтрШаблон("Наименование %11", Наименование); // ошибка

    К = СтрШаблон("Наименование %0", Наименование); // ошибка

    Ж = СтрШаблон("Наименование %2 (версия %%3)", Наименование, Версия); // ошибка

    //здесь ошибочно не закрыта скобка для НСтр
    В = СтрШаблон(НСтр("ru='Наименование (версия %1)'", Версия())); // ошибка

    НовыйШаблон = "123";
    Н = СтрШаблон(НовыйШаблон, Наименование); // ошибка

    НовыйШаблон1 = "123";
    ДругаяСтрока = "5487";
    Н = СтрШаблон(НовыйШаблон1, Наименование); // ошибка

    //НовыйШаблон2 = НСтр("ru='Наименование (версия)'";
    НовыйШаблон2 = "5487";
    Н = СтрШаблон(НовыйШаблон2, Наименование); // ошибка

    // ошибка
    С24 = СтрШаблон("%1, %2, %3, %4, %5, %6, %7, %8, %9, %10, %11", "ф", "ф", "ф", "ф", "ф", "ф", "ф", "ф", "Ф", "");

    Л = СтрШаблон("Наименование %(1)"); // ошибка

    Г = СтрШаблон(НСтр("ru='Наименование (версия %1)'"), Версия());

    Д = СтрШаблон("Наименование (версия)");

    Е = СтрШаблон("Наименование (версия %1)", Наименование);

    Е = СтрШаблон("Наименование %1 (версия %2)", Наименование, Версия);

    З = СтрШаблон("Наименование %%1 (версия %%2)");
    Ий = СтрШаблон("Наименование %1 (версия %%2)", Наименование);

    Л = СтрШаблон("Наименование %(1)1", Наименование); // в СП разрешен такой вариант

    М = СтрШаблон(ШаблонНаименования, Наименование);
    М = СтрШаблон("123" + ШаблонНаименования, Наименование);

    НовыйШаблон3 = "%1";
    Н = СтрШаблон(НовыйШаблон3, Наименование);

    А = СтрШаблон("%(1)%(2)", "Первая", 2);

    Б = СтрШаблон("%%%1%%", "Первая");

    Объект.НовыйШаблон4 = "%1"; // новый код
    Н = СтрШаблон(Объект.НовыйШаблон4, Наименование);

    Объект.НовыйШаблон5Ошибка = "%1 %2"; // падает на этой строчке, что верно
    Н = СтрШаблон(Объект.НовыйШаблон5Ошибка, Наименование);
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);

        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();

        expect![[r#"
            IncorrectUseOfStrTemplate @ 3:9..3:46
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 5:9..5:50
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 7:9..7:52
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 9:9..9:51
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 11:9..11:72
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 14:9..14:67
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 17:19..17:30
              message: Template '123' requires 0 parameters but 1 provided
              severity: Blocker
            IncorrectUseOfStrTemplate @ 21:19..21:31
              message: Template '123' requires 0 parameters but 1 provided
              severity: Blocker
            IncorrectUseOfStrTemplate @ 25:19..25:31
              message: Template '5487' requires 0 parameters but 1 provided
              severity: Blocker
            IncorrectUseOfStrTemplate @ 28:11..28:117
              message: Некорректное использование СтрШаблон
              severity: Blocker
            IncorrectUseOfStrTemplate @ 30:9..30:39
              message: Некорректное использование СтрШаблон
              severity: Blocker"#]]
        .assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_variable_resolution_simple() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"
Процедура Тест()
    НовыйШаблон = "123";
    А = СтрШаблон(НовыйШаблон, Наименование); // ошибка: "123" не содержит %1
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#"
            IncorrectUseOfStrTemplate @ 4:19..4:30
              message: Template '123' requires 0 parameters but 1 provided
              severity: Blocker"#]]
        .assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_variable_resolution_with_template() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"
Процедура Тест()
    НовыйШаблон = "%1";
    А = СтрШаблон(НовыйШаблон, Наименование); // OK
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_variable_resolution_conditional() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"
Процедура Тест()
    Если Условие Тогда
        Шаблон = "123";
    Иначе
        Шаблон = "%1";
    КонецЕсли;
    А = СтрШаблон(Шаблон, Наименование);
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_transitive_assignment() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"
Процедура Тест()
    Шаблон1 = "template %1";
    Шаблон2 = Шаблон1;
    А = СтрШаблон(Шаблон2, Наименование); // OK - resolves through transitive assignment
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_transitive_assignment_error() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"
Процедура Тест()
    Шаблон1 = "no placeholders";
    Шаблон2 = Шаблон1;
    А = СтрШаблон(Шаблон2, Наименование); // Error - resolves to "no placeholders"
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#"
            IncorrectUseOfStrTemplate @ 5:19..5:26
              message: Template 'no placeholders' requires 0 parameters but 1 provided
              severity: Blocker"#]]
        .assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_deep_transitive_chain() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;

        let code = r#"
Процедура Тест()
    Ш1 = "template %1";
    Ш2 = Ш1;
    Ш3 = Ш2;
    Ш4 = Ш3;
    А = СтрШаблон(Ш4, Наименование); // OK - resolves through chain
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_multiple_defs_same_value() {
        use ide_db::{
            base_db::{SourceDatabase, SourceRoot, SourceRootId},
            RootDatabase, RootDatabaseImpl,
        };
        use std::sync::Arc;
        use test_fixture::Fixture;
        let code = r#"
Процедура Тест()
    Если Условие Тогда
        Шаблон = "template %1";
    Иначе
        Шаблон = "template %1";  // Same value as then branch
    КонецЕсли;
    А = СтрШаблон(Шаблон, Наименование); // OK - both branches give same value
КонецПроцедуры
"#;
        let fixture_text = format!("//- /test.bsl\n{}", code);
        let fixture = Fixture::parse(&fixture_text);
        let file_id = fixture.first_file().expect("fixture should have a file");

        let mut db = RootDatabaseImpl::new();

        let mut file_set = vfs::FileSet::default();
        file_set.insert(file_id, vfs::VfsPath::new("/test.bsl"));
        let source_root = SourceRoot::new_local(file_set);
        db.set_source_root(SourceRootId(0), source_root);
        db.set_file_source_root(file_id, SourceRootId(0));

        for (fid, file) in &fixture.files {
            db.set_file_text(*fid, &file.content);
        }

        #[allow(clippy::arc_with_non_send_sync)]
        let db = Arc::new(db) as Arc<dyn RootDatabase>;

        let config = crate::DiagnosticsConfig::default();
        let provider = ide_db::SalsaProvider::new(db.as_ref(), None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let diagnostics = crate::diagnostics(&ctx);
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    #[test]
    fn test_loop_element_with_early_continue_does_not_masquerade_as_single_template() {
        let code = r#"
Процедура Тест(Флаг)
    Шаблон = "%1";
    Шаблоны = Новый Массив;
    Шаблоны.Добавить(Шаблон);
    Для Каждого Шаблон Из Шаблоны Цикл
        Если Флаг Тогда
            Шаблон = "%1 %2";
            А = СтрШаблон(Шаблон, 1, 2);
            Продолжить;
        КонецЕсли;
        Б = СтрШаблон(Шаблон, 1);
    КонецЦикла;
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_ast_diagnostic_with_config(
            code,
            crate::DiagnosticsConfig::default(),
            crate::diagnostics,
        );
        let filtered: Vec<_> = diagnostics
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        expect![[r#""#]].assert_eq(&format_diags(code, &filtered));
    }

    fn reported(argument: &str) -> usize {
        let code = format!("Процедура Тест(Х)\n\tА = СтрШаблон({argument});\nКонецПроцедуры\n");
        check_hir_diagnostic(&code)
            .iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .count()
    }

    #[test]
    fn a_string_inside_another_expression_is_not_the_template() {
        for argument in [
            r#"Шаблоны["Приветствие"], Х"#,
            r#"ПолучитьШаблон("Приветствие"), Х"#,
            r#"Х + " из %1", Х, 2"#,
            r#"?(Х, "без параметров", "с %1"), Х"#,
            r#", "текст""#,
            r#"НСтр(, "ru"), Х"#,
            r#""текст" + , Х"#,
            r#"-"123", Х"#,
            r#"+"123", Х"#,
            r#""Код %1" + (-"2"), Х"#,
        ] {
            assert_eq!(reported(argument), 0, "{argument}");
        }
    }

    #[test]
    fn a_template_glued_from_literals_is_read_whole() {
        assert_eq!(reported(r#""Строка %1" + " из %2", Х, 2"#), 0);
        assert_eq!(reported(r#"("Строка %1" + " из %2"), Х"#), 1);
        assert_eq!(reported(r#"НСтр("ru = 'Строка %1'" + "; en = 'Row %1'"), Х"#), 0);
        assert_eq!(reported(r#"НСтр("ru = 'Строка'"), Х"#), 1);
        assert_eq!(reported("\"Строка %1\n|из %2\", Х"), 1);
        assert_eq!(reported(r#""Ошибка %2" + Символы.ПС + "Детали: %1", Х"#), 1);
        assert_eq!(reported(r#""Ошибка %1" + Chars.LF + "Детали: %2", Х, 2"#), 0);
        assert_eq!(
            reported(r#"НСтр("ru = 'Ошибка %1'") + Символы.ПС + НСтр("ru = 'Детали: %2'"), Х"#),
            1
        );
        assert_eq!(
            reported(r#"НСтр("ru = 'Ошибка %1'") + Символы.ПС + НСтр("ru = 'Детали: %2'"), Х, 2"#),
            0
        );
    }

    #[test]
    fn nstr_language_selection_and_translations_are_checked_accurately() {
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'" + "; en='Order %2'", "ru"), Х"#), 0);
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'" + "; en='Order %2'", "RU"), Х"#), 0);
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'" + "; en='Order %2'", "en"), Х"#), 1);
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'; en='Order %2'"), Х"#), 1);
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'; en='Order %2'", КодЯзыка), Х"#), 0);
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'; en='Order %1'", КодЯзыка)"#), 1);
        assert_eq!(reported(r#"НСтр("ru='Заказ %1'; uk=''"), Х"#), 0);
        assert_eq!(reported(r#"НСтр("ru='Код %2'; en='Code %2'") + НСтр("ru='!'"), Х"#), 1);
        assert_eq!(reported(r#"НСтр("ru='Код %1'; en='Code %2'") + НСтр("ru='!'"), Х"#), 0);
        assert_eq!(reported(&format!("\"{}%2\", Х", "я".repeat(8192))), 1);
    }

    #[test]
    fn shadowed_nstr_and_symbols_are_not_treated_as_platform_builtins() {
        let user_nstr = r#"
Функция НСтр(Текст)
    Возврат "%1";
КонецФункции

Процедура Тест(Х)
    А = СтрШаблон(НСтр("ru='Заказ %1'; en='Order'"), Х);
КонецПроцедуры
"#;
        let diags: Vec<_> = check_hir_diagnostic(user_nstr)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert!(diags.is_empty(), "user-defined НСтр must not trigger: {diags:?}");

        let module_var_symbols = r#"
Перем Символы;

Процедура Тест(Х)
    А = СтрШаблон("Ошибка %2" + Символы.ПС + "Детали: %1", Х);
КонецПроцедуры
"#;
        let diags: Vec<_> = check_hir_diagnostic(module_var_symbols)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert!(diags.is_empty(), "module variable Символы must not trigger: {diags:?}");

        let module_code = r#"А = СтрШаблон(НСтр("ru='Заказ'"), Х);"#;
        let diags: Vec<_> = check_hir_diagnostic(module_code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert_eq!(diags.len(), 1, "module-level NStr call must be checked: {diags:?}");

        let user_str_template = format!(
            r#"
Функция СтрШаблон(Текст, Х)
    Возврат Текст;
КонецФункции

Процедура Тест(Х)
    А = СтрШаблон("%1" + "{}%2", Х);
КонецПроцедуры
"#,
            "я".repeat(8192)
        );
        let diags: Vec<_> = check_hir_diagnostic(&user_str_template)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert!(diags.is_empty(), "user-defined СтрШаблон must not trigger: {diags:?}");

        let resolved_lang_var = r#"
Процедура Тест(Х)
    КодЯзыка = "en";
    А = СтрШаблон(НСтр("ru='Заказ %1'; en='Order %2'", КодЯзыка), Х);
    Б = СтрШаблон(НСтр("ru='Заказ %1'; en='Order %2'", "en"), Х);
КонецПроцедуры
"#;
        let diags: Vec<_> = check_hir_diagnostic(resolved_lang_var)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert_eq!(
            diags.len(),
            2,
            "statically resolved language selector variable must match literal: {diags:?}"
        );

        let empty_var = r#"
Процедура Тест()
    Шаблон = "";
    А = СтрШаблон(Шаблон, 1);
КонецПроцедуры
"#;
        let diags: Vec<_> = check_hir_diagnostic(empty_var)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert_eq!(diags.len(), 1, "empty template in local variable must be checked: {diags:?}");

        let large_literal_after_var_selector = format!(
            r#"
Процедура Тест()
    КодЯзыка = "ru";
    А = СтрШаблон(НСтр("ru='Код: '", КодЯзыка) + "{}%2", 1);
КонецПроцедуры
"#,
            "я".repeat(8192)
        );
        let diags: Vec<_> = check_hir_diagnostic(&large_literal_after_var_selector)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate)
            .collect();
        assert_eq!(
            diags.len(),
            1,
            "variable language selector must not cap adjacent large inline literal: {diags:?}"
        );

        let non_exhaustive_concat = r#"
Процедура Тест(Флаг)
    Доступ = IsInRole(NStr("ru='Full'; en='Manager'") + NStr("ru='Access'"));
    Шаблон = "%1" + НСтр("ru=' %2'", ?(Флаг, "en", "de"));
    А = СтрШаблон(Шаблон, 42);
КонецПроцедуры
"#;
        let mut config = crate::DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::UsingIsInRole);
        config.enabled.push(DiagnosticCode::IncorrectUseOfStrTemplate);
        config.parameters.insert(
            DiagnosticCode::UsingIsInRole,
            serde_json::json!({ "exceptionRoles": ["FullAccess"] }),
        );
        let diags =
            crate::test_utils::check_file_diagnostics_with_config(non_exhaustive_concat, config);
        let role_diags: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UsingIsInRole).collect();
        let tpl_diags: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::IncorrectUseOfStrTemplate).collect();
        assert_eq!(role_diags.len(), 1, "partial NStr concat must not exempt role: {role_diags:?}");
        assert!(
            tpl_diags.is_empty(),
            "dynamic NStr concatenated with literal is not exhaustive: {tpl_diags:?}"
        );

        let literal_plus_nstr_role = r#"
Procedure Test()
    X = IsInRole("Full" + NStr("ru='Access'"));
    Y = IsInRole("Full" + NStr("ru='Access'; en=''"));
EndProcedure
"#;
        let mut config = crate::DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::UsingIsInRole);
        config.parameters.insert(
            DiagnosticCode::UsingIsInRole,
            serde_json::json!({ "exceptionRoles": ["FullAccess"] }),
        );
        let diags =
            crate::test_utils::check_file_diagnostics_with_config(literal_plus_nstr_role, config);
        let role_diags: Vec<_> =
            diags.iter().filter(|d| d.code == DiagnosticCode::UsingIsInRole).collect();
        assert_eq!(
            role_diags.len(),
            2,
            "non-empty literal + NStr is not exhaustive for unlisted locales: {role_diags:?}"
        );
    }
}
