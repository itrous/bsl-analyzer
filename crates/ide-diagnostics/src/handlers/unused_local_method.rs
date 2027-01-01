use crate::define_metadata;
use crate::metadata::*;
use crate::utils::platform_event_handlers as peh;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext, Fix, TextEdit};
use ide_db::TextRange;
use intern::NormName;
use rustc_hash::FxHashSet;
use stdx::case::{eq_ignore_case, CaseExt};
use syntax::{SyntaxKind, SyntaxNode, SyntaxToken, TextSize};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[bsl_metadata::ModuleType::CommonModule, bsl_metadata::ModuleType::ObjectModule, bsl_metadata::ModuleType::HTTPServiceModule, bsl_metadata::ModuleType::WebServiceModule],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Suspicious, MetadataTag::Unused],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text("attachableMethodPrefixes"),
        RuleParameter::boolean("checkObjectModule"),
    ],
};

const DEFAULT_ATTACHABLE_PREFIXES: &str = "подключаемый_,attachable_";

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::UnusedLocalMethod;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let attachable_prefixes_str = ctx
        .config
        .get_string(code, "attachableMethodPrefixes")
        .unwrap_or(DEFAULT_ATTACHABLE_PREFIXES);

    let attachable_prefixes: Vec<String> = attachable_prefixes_str
        .split(',')
        .map(|s| s.trim().fold_lower())
        .filter(|s| !s.is_empty())
        .collect();

    let check_object_module = ctx.config.get_bool(code, "checkObjectModule").unwrap_or(false);

    let metadata = ctx.module_metadata();

    if !check_object_module && metadata.module_type == bsl_metadata::ModuleType::ObjectModule {
        return Vec::new();
    }

    let item_tree = ctx.item_tree();

    let Some(called_methods) = collect_called_methods(ctx, true) else {
        return Vec::new();
    };

    let mut diagnostics = Vec::new();

    // A declaration `UnboundFormEventHandler` reports says something more precise about the
    // same defect: one declaration must not carry two findings.
    let unbound: Vec<TextRange> =
        super::unbound_form_event_handler::check(ctx).into_iter().map(|d| d.range).collect();

    let owner = peh::ModuleOwner::new(ctx, &metadata);

    // What the fix needs - the tree and every string literal of the module - is
    // gathered only for a surface that shows fixes: it walks the whole module.
    let fix_facts = ctx.config.quick_fixes.then(|| {
        let root = ctx.parse().syntax_node();
        let string_literals = string_literal_texts(&root);
        (root, string_literals)
    });

    for (_, proc) in item_tree.procedures() {
        if unbound.contains(&proc.name_range) {
            continue;
        }
        if let Some(mut diag) = check_method_unused(
            &proc.name,
            proc.name_range,
            proc.is_export,
            &proc.annotations,
            &attachable_prefixes,
            &called_methods,
            owner,
            code,
            ctx,
        ) {
            if let Some((root, string_literals)) = &fix_facts {
                diag.fixes =
                    remove_method_fix(root, proc.source_range, &proc.name, string_literals);
            }
            diagnostics.push(diag);
        }
    }

    for (_, func) in item_tree.functions() {
        if unbound.contains(&func.name_range) {
            continue;
        }
        if let Some(mut diag) = check_method_unused(
            &func.name,
            func.name_range,
            func.is_export,
            &func.annotations,
            &attachable_prefixes,
            &called_methods,
            owner,
            code,
            ctx,
        ) {
            if let Some((root, string_literals)) = &fix_facts {
                diag.fixes =
                    remove_method_fix(root, func.source_range, &func.name, string_literals);
            }
            diagnostics.push(diag);
        }
    }

    diagnostics
}

/// Every name the module is known to reach: calls, notification and wait-handler
/// registrations, form bindings, name literals. `None` when the form bindings are unknown.
/// `member_calls_count` decides whether a method name called on another module or manager
/// counts as a use of the local method of that name: true for `UnusedLocalMethod`, false
/// where only local reachability is meant.
pub(crate) fn collect_called_methods(
    ctx: &DiagnosticsContext,
    member_calls_count: bool,
) -> Option<FxHashSet<NormName>> {
    let metadata = ctx.module_metadata();
    let module_id = hir::ModuleId::new(ctx.file_id);
    let summary = ctx.call_summary(module_id);

    let mut called_methods: FxHashSet<NormName> = FxHashSet::default();
    let notify_candidates = ctx.notify_candidates();
    if notify_candidates.iter().any(|candidate| candidate.analysis_incomplete) {
        called_methods
            .extend(summary.methods.iter().map(|method| NormName::intern(method.name.as_str())));
    }

    for edge in &summary.call_edges {
        match &edge.target {
            hir::call_graph::CallTarget::Local { callee_local_id } => {
                if let Some(method) =
                    summary.methods.iter().find(|m| m.local_id == *callee_local_id)
                {
                    called_methods.insert(NormName::intern(method.name.as_str()));
                }
            }
            // The method segment of a member call counts as a use regardless of
            // the receiver. The BSP "Свойства" subsystem re-arms a form's local
            // callback by name through a common-module wrapper —
            // `УправлениеСвойствамиКлиент.ОбновитьЗависимостиДополнительныхРеквизитов(Форма)`
            // ultimately runs `Форма.ПодключитьОбработчикОжидания("ОбновитьЗависимости…")`
            // — so the local procedure sharing its name remains reachable despite there
            // being no bare call to it.
            hir::call_graph::CallTarget::QualifiedModule { method_name, .. }
            | hir::call_graph::CallTarget::DynamicMethod { method_name, bare_receiver: true } => {
                if member_calls_count {
                    called_methods.insert(NormName::intern(method_name.as_str()));
                }
            }
            hir::call_graph::CallTarget::ThisObjectMethod { method_name } => {
                called_methods.insert(NormName::intern(method_name.as_str()));
            }
            hir::call_graph::CallTarget::ManagerAccess {
                method_name: Some(method_name), ..
            } => {
                if member_calls_count {
                    called_methods.insert(NormName::intern(method_name.as_str()));
                }
            }
            hir::call_graph::CallTarget::ManagerAccess { method_name: None, .. }
            | hir::call_graph::CallTarget::RegisterMovement { .. }
            | hir::call_graph::CallTarget::DynamicMethod { bare_receiver: false, .. }
            // The original lives in the extended module, never in this one.
            | hir::call_graph::CallTarget::InterceptedMethod { .. }
            | hir::call_graph::CallTarget::Unresolved => {}
        }
    }

    // The platform invokes these by the registered string name:
    // ПодключитьОбработчикОжидания and Новый ОписаниеОповещения (both handler slots).
    for candidate in notify_candidates.iter() {
        if !candidate.analysis_incomplete
            && candidate.site_reachable
            && candidate.protects_local_method
        {
            called_methods.insert(NormName::intern(candidate.callback_name.as_str()));
        }
    }
    for reg in &summary.idle_handler_regs {
        called_methods.insert(NormName::intern(reg.handler_name.as_str()));
    }
    // `Элементы.X.УстановитьДействие("Событие", "Обработчик")` binds a form element's
    // event to a module procedure by name at runtime — the procedure has no other call
    // site, so without this it reads as unused. Scoped to form modules: that is the only
    // kind where `УстановитьДействие` targets a local handler, so consuming it elsewhere
    // could mask a genuinely unused local that shares a name with some object's action.
    if metadata.module_type == bsl_metadata::ModuleType::FormModule {
        for reg in &summary.set_action_regs {
            called_methods.insert(NormName::intern(reg.handler_name.as_str()));
        }
        // Handler names also reach `УстановитьДействие`/`Действие` indirectly — through a
        // command created in code or a parameter structure handed to a helper in another
        // module — where the only same-module trace is the name literal itself. Any
        // identifier-shaped literal naming a local method counts as a use; scoped to form
        // modules, where dynamic binding is idiomatic and worth the missed-dead-code risk.
        for local_id in &summary.name_literal_refs {
            if let Some(method) = summary.methods.iter().find(|m| m.local_id == *local_id) {
                called_methods.insert(NormName::intern(method.name.as_str()));
            }
        }
        // The binding may sit in ANOTHER module: a helper handed the form runs
        // `Форма.ПодключитьОбработчикОжидания("Имя", …)`, and the only trace of the name is
        // that literal, in that helper.
        let bindings = ctx.workspace_foreign_handler_bindings();
        if !bindings.is_empty() {
            for method in &summary.methods {
                if bindings.is_bound(method.name.as_str()) {
                    called_methods.insert(NormName::intern(method.name.as_str()));
                }
            }
        }
    }

    if let Some(ref form) = metadata.form {
        // An ordinary form keeps its dialog in the binary `Ext/Form.bin`; without a usable
        // `Ext/Form/Form.json` its bindings are unknown, so ANY local method may be a
        // button's handler. Reporting them unused turns one unread file into a pack of
        // false findings over every handler of the form, so stay silent here and let
        // `OrdinaryFormDialogUnread` say why the check was dropped.
        if form.is_ordinary() && !form.ordinary_bindings_known() {
            return None;
        }
        for handler in form.event_handlers() {
            called_methods.insert(NormName::intern(&handler.handler_name));
        }
        for handler in form.command_handlers() {
            called_methods.insert(NormName::intern(handler));
        }
    }

    if let Some(ref http_service) = metadata.http_service {
        for (_template, method) in http_service.all_methods() {
            if !method.is_handler_empty() {
                called_methods.insert(NormName::intern(method.handler()));
            }
        }
    }

    if let Some(ref web_service) = metadata.web_service {
        for operation in web_service.operations() {
            if !operation.is_handler_empty() {
                called_methods.insert(NormName::intern(operation.procedure_name()));
            }
        }
    }

    if let Some(ref integration_service) = metadata.integration_service {
        for handler in integration_service.receive_handlers() {
            called_methods.insert(NormName::intern(handler));
        }
    }

    Some(called_methods)
}

/// Deletes the method together with the doc comment directly above it and the rest
/// of its closing line. Manual: the method may still be reached by its name in a
/// string (`Выполнить`, a handler bound by name in another module), which the
/// analysis cannot see. When the name does appear in a string literal of the module,
/// no fix is offered at all.
fn remove_method_fix(
    root: &SyntaxNode,
    source_range: TextRange,
    name: &hir::Name,
    string_literals: &[String],
) -> Vec<Fix> {
    if string_literals.iter().any(|literal| mentions_identifier(literal, name.as_str())) {
        return Vec::new();
    }
    let Some(method) = root.descendants().find(|node| {
        node.text_range() == source_range
            && matches!(node.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF)
    }) else {
        return Vec::new();
    };
    let (Some(first), Some(last)) = (method.first_token(), method.last_token()) else {
        return Vec::new();
    };
    let Some(mut start) = line_start(&first) else { return Vec::new() };
    let mut blank_above = true;
    let mut above = line_above(&first);
    while let Some(line) = above {
        match line {
            LineAbove::Comment(comment) => {
                start = line_start(&comment).unwrap_or(start);
                above = line_above(&comment);
            }
            LineAbove::Blank => break,
            LineAbove::Code => {
                blank_above = false;
                break;
            }
        }
    }

    // The closing keyword's own line: trailing blanks, a trailing comment, its break.
    let mut end = last.text_range().end();
    let mut next = last.next_token();
    while let Some(token) = next.clone() {
        match token.kind() {
            SyntaxKind::WHITESPACE | SyntaxKind::COMMENT => {
                end = token.text_range().end();
                next = token.next_token();
            }
            SyntaxKind::NEWLINE => {
                end = token.text_range().end();
                next = token.next_token();
                break;
            }
            _ => break,
        }
    }
    // One blank line below goes too when one stays above, so the removal leaves a
    // single blank line rather than two.
    if blank_above {
        let mut probe = next;
        while let Some(token) = probe {
            match token.kind() {
                SyntaxKind::WHITESPACE => probe = token.next_token(),
                SyntaxKind::NEWLINE => {
                    end = token.text_range().end();
                    break;
                }
                _ => break,
            }
        }
    }

    vec![Fix::manual(
        format!("Удалить неиспользуемый метод \"{}\"", name.as_str()),
        vec![TextEdit { range: TextRange::new(start, end), new_text: String::new() }],
    )]
}

enum LineAbove {
    Comment(SyntaxToken),
    Blank,
    Code,
}

/// What stands on the line above the one `token` begins. `None` at the top of the
/// file; a comment counts only when it owns its line.
fn line_above(token: &SyntaxToken) -> Option<LineAbove> {
    let mut prev = token.prev_token();
    while let Some(candidate) = prev.clone() {
        match candidate.kind() {
            SyntaxKind::WHITESPACE => prev = candidate.prev_token(),
            SyntaxKind::NEWLINE => break,
            // The byte order mark opens the file without being text of its first line.
            SyntaxKind::BOM => return None,
            _ => return Some(LineAbove::Code),
        }
    }
    let newline = prev?;
    let mut prev = newline.prev_token();
    while let Some(candidate) = prev.clone() {
        if candidate.kind() == SyntaxKind::WHITESPACE {
            prev = candidate.prev_token();
        } else {
            break;
        }
    }
    let Some(token) = prev else { return Some(LineAbove::Blank) };
    match token.kind() {
        SyntaxKind::NEWLINE | SyntaxKind::BOM => Some(LineAbove::Blank),
        SyntaxKind::COMMENT if line_start(&token).is_some() => Some(LineAbove::Comment(token)),
        _ => Some(LineAbove::Code),
    }
}

/// Start of the line `token` begins, when only whitespace precedes it on that line.
fn line_start(token: &SyntaxToken) -> Option<TextSize> {
    let mut start = token.text_range().start();
    let mut prev = token.prev_token();
    while let Some(candidate) = prev {
        match candidate.kind() {
            SyntaxKind::WHITESPACE => {
                start = candidate.text_range().start();
                prev = candidate.prev_token();
            }
            SyntaxKind::NEWLINE | SyntaxKind::BOM => return Some(start),
            _ => return None,
        }
    }
    Some(start)
}

pub(crate) fn string_literal_texts(root: &SyntaxNode) -> Vec<String> {
    root.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| {
            matches!(
                token.kind(),
                SyntaxKind::STRING
                    | SyntaxKind::STRING_START
                    | SyntaxKind::STRING_PART
                    | SyntaxKind::STRING_TAIL
            )
        })
        .map(|token| token.text().to_string())
        .collect()
}

/// `name` occurs in `text` as a whole identifier, not as a part of a longer one.
pub(crate) fn mentions_identifier(text: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut start = None;
    for (offset, ch) in text.char_indices() {
        if is_ident(ch) {
            start.get_or_insert(offset);
        } else if let Some(start) = start.take() {
            if eq_ignore_case(&text[start..offset], name) {
                return true;
            }
        }
    }
    start.is_some_and(|start| eq_ignore_case(&text[start..], name))
}

#[allow(clippy::too_many_arguments, reason = "one argument per fact about the checked method")]
fn check_method_unused(
    name: &hir::Name,
    name_range: TextRange,
    is_export: bool,
    annotations: &[hir::Annotation],
    attachable_prefixes: &[String],
    called_methods: &FxHashSet<NormName>,
    owner: peh::ModuleOwner,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Option<Diagnostic> {
    if is_export {
        return None;
    }

    if has_extension_annotation(annotations) {
        return None;
    }

    let name_lower = name.as_str().fold_lower();

    if is_attachable_method(&name_lower, attachable_prefixes) {
        return None;
    }

    if is_handler_method(&name_lower, owner) {
        return None;
    }

    if called_methods.contains(&NormName::intern(name.as_str())) {
        return None;
    }

    Some(Diagnostic {
        code,
        message: format!("Неиспользуемый локальный метод \"{}\"", name.as_str()),
        severity: ctx.severity(code),
        range: name_range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

fn has_extension_annotation(annotations: &[hir::Annotation]) -> bool {
    annotations.iter().any(|ann| ann.kind.is_interception())
}

fn is_attachable_method(name_lower: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| name_lower.starts_with(prefix))
}

fn is_handler_method(name_lower: &str, owner: peh::ModuleOwner) -> bool {
    use bsl_metadata::ModuleType;

    if peh::is_platform_event_handler(name_lower) {
        return true;
    }

    if peh::is_event_handler_of_owner(name_lower, owner) {
        return true;
    }

    match owner.module_type {
        ModuleType::ManagedApplicationModule => {
            peh::is_managed_application_module_event_handler(name_lower)
        }
        // The generic `ApplicationModule` is the pre-split single application module;
        // treat it as the ordinary application module (lifecycle + external event),
        // never the managed-only UI handlers.
        ModuleType::OrdinaryApplicationModule | ModuleType::ApplicationModule => {
            peh::is_ordinary_application_module_event_handler(name_lower)
        }
        ModuleType::ExternalConnectionModule => {
            peh::is_external_connection_module_event_handler(name_lower)
        }
        ModuleType::SessionModule => peh::is_session_module_event_handler(name_lower),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_diagnostics_snapshot_for, check_hir_diagnostic, check_hir_diagnostic_with_config,
    };
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    #[test]
    fn greek_sigma_call_counts_as_use_of_local_method() {
        let code = r#"
Процедура Главная()
    οσ();
КонецПроцедуры

Процедура ΟΣ()
    Возврат;
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
            UnusedLocalMethod @ 2:11..2:18
              message: Неиспользуемый локальный метод "Главная"
              severity: Warning"#]],
        );
    }

    #[test]
    fn greek_sigma_string_literal_prevents_delete_quick_fix() {
        use crate::test_utils::check_hir_diagnostic_with_config;

        let code = r#"Процедура ΟΣ()
    Сообщить("οσ");
КонецПроцедуры
"#;
        let config = DiagnosticsConfig { quick_fixes: true, ..DiagnosticsConfig::default() };
        let diagnostics = check_hir_diagnostic_with_config(code, config, crate::diagnostics);
        let diagnostic = diagnostics
            .iter()
            .find(|d| d.code == DiagnosticCode::UnusedLocalMethod)
            .expect("the string literal is not a known call site");

        assert!(diagnostic.fixes.is_empty(), "a matching string identifier may bind this method");
    }

    #[test]
    fn test_call_inside_dot_function_condition_is_counted() {
        let code = r#"
Процедура ВывестиКолонкуФункция()
КонецПроцедуры

Процедура Главная(ПараметрыПечати)
    Если ПараметрыПечати.Функция Тогда
        ВывестиКолонкуФункция();
    КонецЕсли;
КонецПроцедуры

Главная(Неопределено);
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_detects_unused_local_methods() {
        let code = r#"
Процедура НеИспользуется() // Тут
КонецПроцедуры



&Вместо("ИспользуетсяВРасширенииВместо")
Функция Расш_ИспользуетсяВРасширенииВместо()
КонецФункции

&Перед("ИспользуетсяВРасширенииПеред")
Функция Расш_ИспользуетсяВРасширенииПеред()
КонецФункции

&После("ИспользуетсяВРасширенииПосле")
Функция Расш_ИспользуетсяВРасширенииПосле()
КонецФункции

&ИзменениеИКонтроль("ИспользуетсяВРасширенииИзменениеИКонтроль")
Функция Расш_ИспользуетсяВРасширенииИзменениеИКонтроль()
КонецФункции

Процедура НеИспользуетсяЭкспорт() Экспорт
КонецПроцедуры

Процедура ИспользуетсяВОсновномТеле()
КонецПроцедуры

Процедура ИспользуетсяВМетоде()
КонецПроцедуры

Процедура ИспользуетсяВУсловии()
КонецПроцедуры

Функция ИспользуетсяВПрисвоении()
КонецФункции

Функция ИспользуетсяВПарметре()
КонецФункции

Функция ИспользуетсяВПарметреПриПрисвоении()
КонецФункции

Функция СВызовами(Параметры)

	ИспользуетсяВМетоде();
	B = ИспользуетсяВПрисвоении();

КонецФункции

Функция СВызовами2()

	Если ИспользуетсяВУсловии() Тогда
	КонецЕсли;

	ГлобальныйМетод(ИспользуетсяВПарметре());
	А = СВызовами(ИспользуетсяВПарметреПриПрисвоении());

КонецФункции

Процедура Подключаемый_КакойтоОбработчик()
КонецПроцедуры

Процедура Attachable__КакойтоОбработчик()
КонецПроцедуры

Процедура ПриСозданииОбъекта(Параметр1)

КонецПроцедуры

Процедура ПодключаемаяМоя_НужнаяПроцедура()
КонецПроцедуры

ИспользуетсяВОсновномТеле();
СВызовами();
СВызовами2();
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
            UnusedLocalMethod @ 2:11..2:25
              message: Неиспользуемый локальный метод "НеИспользуется"
              severity: Warning
            UnusedLocalMethod @ 71:11..71:42
              message: Неиспользуемый локальный метод "ПодключаемаяМоя_НужнаяПроцедура"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_configure_prefixes() {
        let code = r#"
Процедура НеИспользуется() // Тут
КонецПроцедуры



&Вместо("ИспользуетсяВРасширенииВместо")
Функция Расш_ИспользуетсяВРасширенииВместо()
КонецФункции

&Перед("ИспользуетсяВРасширенииПеред")
Функция Расш_ИспользуетсяВРасширенииПеред()
КонецФункции

&После("ИспользуетсяВРасширенииПосле")
Функция Расш_ИспользуетсяВРасширенииПосле()
КонецФункции

&ИзменениеИКонтроль("ИспользуетсяВРасширенииИзменениеИКонтроль")
Функция Расш_ИспользуетсяВРасширенииИзменениеИКонтроль()
КонецФункции

Процедура НеИспользуетсяЭкспорт() Экспорт
КонецПроцедуры

Процедура ИспользуетсяВОсновномТеле()
КонецПроцедуры

Процедура ИспользуетсяВМетоде()
КонецПроцедуры

Процедура ИспользуетсяВУсловии()
КонецПроцедуры

Функция ИспользуетсяВПрисвоении()
КонецФункции

Функция ИспользуетсяВПарметре()
КонецФункции

Функция ИспользуетсяВПарметреПриПрисвоении()
КонецФункции

Функция СВызовами(Параметры)

	ИспользуетсяВМетоде();
	B = ИспользуетсяВПрисвоении();

КонецФункции

Функция СВызовами2()

	Если ИспользуетсяВУсловии() Тогда
	КонецЕсли;

	ГлобальныйМетод(ИспользуетсяВПарметре());
	А = СВызовами(ИспользуетсяВПарметреПриПрисвоении());

КонецФункции

Процедура Подключаемый_КакойтоОбработчик()
КонецПроцедуры

Процедура Attachable__КакойтоОбработчик()
КонецПроцедуры

Процедура ПриСозданииОбъекта(Параметр1)

КонецПроцедуры

Процедура ПодключаемаяМоя_НужнаяПроцедура()
КонецПроцедуры

ИспользуетсяВОсновномТеле();
СВызовами();
СВызовами2();
"#;

        let mut config = DiagnosticsConfig::default();
        let mut params = serde_json::Map::new();
        params.insert(
            "attachableMethodPrefixes".to_string(),
            serde_json::Value::String("ПодключаемаяМоя_".to_string()),
        );
        config
            .parameters
            .insert(DiagnosticCode::UnusedLocalMethod, serde_json::Value::Object(params));

        let diagnostics = check_hir_diagnostic_with_config(code, config, crate::diagnostics);
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        assert_eq!(
            unused_diags.len(),
            3,
            "Expected 3 diagnostics with custom prefixes, got {}",
            unused_diags.len()
        );

        crate::test_utils::assert_diagnostic_range(code, unused_diags[0], 1, 10, 24);
        crate::test_utils::assert_diagnostic_range(code, unused_diags[1], 60, 10, 40);
        crate::test_utils::assert_diagnostic_range(code, unused_diags[2], 63, 10, 39);
    }

    #[test]
    fn without_quick_fixes_the_finding_stays_and_no_fix_is_built() {
        use crate::test_utils::{
            assert_quick_fixes_follow_config, check_metadata_diagnostic_with_config,
            make_non_common_module_metadata,
        };

        let code = "Процедура НикемНеВызывается()\n    Возврат;\nКонецПроцедуры\n";
        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::UnusedLocalMethod,
            serde_json::json!({ "checkObjectModule": true }),
        );
        assert_quick_fixes_follow_config(config, |config| {
            check_metadata_diagnostic_with_config(
                make_non_common_module_metadata(bsl_metadata::ModuleType::ObjectModule),
                code,
                config,
                |_meta, ctx| super::check(ctx),
            )
        });
    }

    #[test]
    fn test_report_compose_result_not_flagged_in_object_module() {
        use crate::test_utils::{
            check_metadata_diagnostic_with_config, make_non_common_module_metadata,
        };

        let code = r#"Процедура ПриКомпоновкеРезультата(ДокументРезультат, ДанныеРасшифровки, СтандартнаяОбработка)
    ДокументРезультат.Очистить();
КонецПроцедуры

Процедура НикемНеВызывается()
    Возврат;
КонецПроцедуры"#;

        let mut config = DiagnosticsConfig::default();
        let mut params = serde_json::Map::new();
        params.insert("checkObjectModule".to_string(), serde_json::Value::Bool(true));
        config
            .parameters
            .insert(DiagnosticCode::UnusedLocalMethod, serde_json::Value::Object(params));

        let mut metadata = make_non_common_module_metadata(bsl_metadata::ModuleType::ObjectModule);
        metadata.mdo = Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(
            bsl_metadata::MdoType::Report,
            "ИсторияРеквизитов",
        )));
        let diagnostics =
            check_metadata_diagnostic_with_config(metadata, code, config, |_meta, ctx| {
                super::check(ctx)
            });
        let messages: Vec<_> = diagnostics.iter().map(|d| d.message.as_str()).collect();

        assert_eq!(messages, vec!["Неиспользуемый локальный метод \"НикемНеВызывается\""]);
    }

    #[test]
    fn test_report_compose_result_gated_by_external_object_kind() {
        use crate::test_utils::{
            check_metadata_diagnostic_with_config, make_non_common_module_metadata,
        };

        let code = r#"Процедура ПриКомпоновкеРезультата(ДокументРезультат, ДанныеРасшифровки, СтандартнаяОбработка)
    ДокументРезультат.Очистить();
КонецПроцедуры"#;

        let flagged_for = |mdo_type| {
            let mut config = DiagnosticsConfig::default();
            let mut params = serde_json::Map::new();
            params.insert("checkObjectModule".to_string(), serde_json::Value::Bool(true));
            config
                .parameters
                .insert(DiagnosticCode::UnusedLocalMethod, serde_json::Value::Object(params));

            let mut metadata =
                make_non_common_module_metadata(bsl_metadata::ModuleType::ObjectModule);
            metadata.mdo =
                Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(mdo_type, "Внешний")));
            check_metadata_diagnostic_with_config(metadata, code, config, |_meta, ctx| {
                super::check(ctx)
            })
            .into_iter()
            .map(|d| d.message)
            .collect::<Vec<_>>()
        };

        assert!(flagged_for(bsl_metadata::MdoType::ExternalReport).is_empty());
        assert_eq!(
            flagged_for(bsl_metadata::MdoType::ExternalDataProcessor),
            vec!["Неиспользуемый локальный метод \"ПриКомпоновкеРезультата\"".to_string()]
        );
    }

    #[test]
    fn events_of_the_owning_object_are_not_flagged() {
        use crate::test_utils::{
            check_metadata_diagnostic_with_config, make_non_common_module_metadata,
        };
        use bsl_metadata::MdoType;

        const HISTORY: &str = "ОбработкаФормированияПоВерсииИсторииДанных";
        let cases: [(MdoType, &[&str]); 4] = [
            (
                MdoType::Task,
                &["ПередВыполнением", "ПриВыполнении", "BeforeExecute", "OnExecute", HISTORY],
            ),
            (MdoType::BusinessProcess, &["ОбработкаИнтерактивнойАктивации", HISTORY]),
            (
                MdoType::ExchangePlan,
                &["ПриОтправкеДанныхПодчиненному", "ПриПолученииДанныхОтГлавного", HISTORY],
            ),
            (MdoType::Catalog, &[HISTORY]),
        ];
        for (mdo_type, events) in cases {
            let flagged = |mdo_type| {
                let mut config = DiagnosticsConfig::default();
                config.parameters.insert(
                    DiagnosticCode::UnusedLocalMethod,
                    serde_json::json!({ "checkObjectModule": true }),
                );
                let mut metadata =
                    make_non_common_module_metadata(bsl_metadata::ModuleType::ObjectModule);
                metadata.mdo =
                    Some(std::sync::Arc::new(bsl_metadata::MetadataObject::new(mdo_type, "Тест")));
                let code: String = events
                    .iter()
                    .chain(&["ПередЗаписью", "Забытая"])
                    .map(|name| format!("Процедура {name}(Отказ)\nКонецПроцедуры\n\n"))
                    .collect();
                check_metadata_diagnostic_with_config(metadata, &code, config, |_meta, ctx| {
                    super::check(ctx)
                })
            };
            let own = flagged(mdo_type);
            assert_eq!(own.len(), 1, "{mdo_type:?}: {own:?}");
            assert!(own[0].message.contains("Забытая"), "{mdo_type:?}: {own:?}");
            assert_eq!(flagged(MdoType::DataProcessor).len(), events.len() + 1, "{mdo_type:?}");
        }
    }

    #[test]
    fn information_register_data_history_events_resolve_owner_from_register_metadata() {
        use crate::test_utils::{
            check_metadata_diagnostic_with_config, make_non_common_module_metadata,
        };
        use bsl_metadata::{MdoType, ModuleType};

        let check = |module_type, mdo_type, code: &str| {
            let mut config = DiagnosticsConfig::default();
            config.parameters.insert(
                DiagnosticCode::UnusedLocalMethod,
                serde_json::json!({ "checkObjectModule": true }),
            );
            let mut metadata = make_non_common_module_metadata(module_type);
            metadata.register = Some(std::sync::Arc::new(
                bsl_metadata::Register::builder().name("КурсыВалют").mdo_type(mdo_type).build(),
            ));
            check_metadata_diagnostic_with_config(metadata, code, config, |_meta, ctx| {
                super::check(ctx)
            })
        };

        let rs_code =
            "Процедура ОбработкаФормированияПоВерсииИсторииДанных(Данные)\nКонецПроцедуры\n\n\
                       Процедура GenerateFromDataHistoryVersionProcessing(Data)\nКонецПроцедуры\n\n\
                       Процедура Забытая()\nКонецПроцедуры\n";
        let info_rs = check(ModuleType::RecordSetModule, MdoType::InformationRegister, rs_code);
        assert_eq!(info_rs.len(), 1, "{info_rs:?}");
        assert!(info_rs[0].message.contains("Забытая"));
        let accum_rs = check(ModuleType::RecordSetModule, MdoType::AccumulationRegister, rs_code);
        assert_eq!(accum_rs.len(), 3, "{accum_rs:?}");

        let mgr_code = "Процедура ОбработкаПослеЗаписиВерсийИсторииДанных(Версии)\nКонецПроцедуры\n\n\
                        Процедура AfterWriteDataHistoryVersionsProcessing(Versions)\nКонецПроцедуры\n\n\
                        Процедура Забытая()\nКонецПроцедуры\n";
        let info_mgr = check(ModuleType::ManagerModule, MdoType::InformationRegister, mgr_code);
        assert_eq!(info_mgr.len(), 1, "{info_mgr:?}");
        assert!(info_mgr[0].message.contains("Забытая"));
        let accum_mgr = check(ModuleType::ManagerModule, MdoType::AccumulationRegister, mgr_code);
        assert_eq!(accum_mgr.len(), 3, "{accum_mgr:?}");
    }

    #[test]
    fn test_exported_method_not_flagged() {
        let code = r#"
Процедура ПубличнаяПроцедура() Экспорт
КонецПроцедуры

Процедура ЛокальнаяПроцедура()
КонецПроцедуры
"#;

        let diagnostics = check_hir_diagnostic(code);
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
            UnusedLocalMethod @ 5:11..5:29
              message: Неиспользуемый локальный метод "ЛокальнаяПроцедура"
              severity: Warning"#]],
        );
        assert!(unused_diags[0].message.contains("ЛокальнаяПроцедура"));
    }

    #[test]
    fn test_used_method_not_flagged() {
        let code = r#"
Процедура ИспользуемаяПроцедура()
КонецПроцедуры

Процедура Главная()
    ИспользуемаяПроцедура();
КонецПроцедуры
"#;

        let diagnostics = check_hir_diagnostic(code);
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
            UnusedLocalMethod @ 5:11..5:18
              message: Неиспользуемый локальный метод "Главная"
              severity: Warning"#]],
        );
        assert!(unused_diags[0].message.contains("Главная"));
    }

    #[test]
    fn test_callback_used_via_qualified_call_not_flagged() {
        // The method segment of an external member call is still an established use
        // for this rule's historical same-name reachability behaviour.
        let code = r#"
&НаКлиенте
Процедура ОбновитьЗависимостиДополнительныхРеквизитов()
    УправлениеСвойствамиКлиент.ОбновитьЗависимостиДополнительныхРеквизитов(ЭтотОбъект);
КонецПроцедуры

&НаКлиенте
Процедура НеИспользуемая()
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
                UnusedLocalMethod @ 8:11..8:25
                  message: Неиспользуемый локальный метод "НеИспользуемая"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn notify_reg_requires_normalized_this_object_target_to_reach_local_method() {
        let code = r#"
&НаКлиенте
Процедура Зарегистрировать()
    Описание = Новый ОписаниеОповещения("ОбработчикОбъекта", ЭтотОбъект);
    Описание = Новый ОписаниеОповещения("ОбработчикМодуля", ВнешнийМодуль);
КонецПроцедуры

&НаКлиенте
Процедура ОбработчикОбъекта()
    Сообщить("self");
КонецПроцедуры

&НаКлиенте
Процедура ОбработчикМодуля()
    Сообщить("module");
КонецПроцедуры

&НаКлиенте
Процедура НеИспользуется()
    Сообщить("unused");
КонецПроцедуры
"#;
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module("Caller", "");
        // A real configuration root makes both unresolved receivers absent rather than
        // merely indeterminate: a server common module has no `ЭтотОбъект` to resolve to.
        let unused = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            code,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_db, ctx| super::check(ctx),
        )
        .into_iter()
        .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedLocalMethod)
        .map(|diagnostic| diagnostic.message)
        .collect::<Vec<_>>();

        assert!(
            unused
                .iter()
                .any(|message| message.as_str()
                    == "Неиспользуемый локальный метод \"ОбработчикМодуля\""),
            "external-receiver handler must remain unused: {unused:?}"
        );
        assert!(
            unused
                .iter()
                .any(|message| message.as_str()
                    == "Неиспользуемый локальный метод \"НеИспользуется\""),
            "unrelated method must remain unused: {unused:?}"
        );
        assert!(
            unused.iter().any(|message| message.as_str()
                == "Неиспользуемый локальный метод \"ОбработчикОбъекта\""),
            "syntactic receiver spelling without a normalized ThisObject target is not a proven use: {unused:?}"
        );
    }

    #[test]
    fn test_this_object_call_uses_local_method() {
        let code = r#"
Процедура Используется()
КонецПроцедуры

Процедура Вызов()
    ЭтотОбъект.Используется();
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
                UnusedLocalMethod @ 5:11..5:16
                  message: Неиспользуемый локальный метод "Вызов"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_set_action_handler_not_flagged() {
        // `Элементы.X.УстановитьДействие("Событие", "Обработчик")` binds the handler by
        // name at runtime; the procedure has no other call site and must not be flagged
        // in a form module. The genuinely unused one must stay flagged.
        let code = r#"
&НаКлиенте
Процедура УстановитьОбработчики()
    Элементы.Валюта.УстановитьДействие("ПриИзменении", "ВалютаПриИзменении");
КонецПроцедуры

&НаКлиенте
Процедура ВалютаПриИзменении(Элемент)
КонецПроцедуры

&НаКлиенте
Процедура НеИспользуемая()
КонецПроцедуры
"#;

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedLocalMethod)
            .map(|d| d.message.clone())
            .collect();

        assert!(
            !unused.iter().any(|m| m.contains("ВалютаПриИзменении")),
            "SetAction-bound handler must not be flagged: {unused:?}"
        );
        assert!(
            unused.iter().any(|m| m.contains("НеИспользуемая")),
            "genuinely unused method must stay flagged: {unused:?}"
        );
        assert!(
            unused.iter().any(|m| m.contains("УстановитьОбработчики")),
            "the registering method itself is uncalled and must stay flagged: {unused:?}"
        );
    }

    #[test]
    fn test_set_action_handler_flagged_outside_form_module() {
        // Outside a form module `УстановитьДействие` is some object's method, not a form
        // event binding, so it must not exempt a same-named local in (e.g.) a common module.
        let code = r#"
Процедура Настроить()
    Объект.УстановитьДействие("Событие", "Обработчик");
КонецПроцедуры

Процедура Обработчик()
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::CommonModule, code);
        let names: Vec<_> = diags.iter().map(|d| d.message.clone()).collect();
        assert!(
            names.iter().any(|m| m.contains("Обработчик")),
            "non-form SetAction must not exempt a local: {names:?}"
        );
    }

    #[test]
    fn unavailable_notify_registration_does_not_keep_a_form_method_live() {
        let code = r#"
&НаКлиентеНаСервере
Процедура Настроить() Экспорт
#Если Сервер И Не Сервер Тогда
    О = Новый ОписаниеОповещения("МёртвыйТолькоИзРегистрации", ЭтотОбъект);
    О = Новый ОписаниеОповещения("МёртвыйНоЕстьСтрока", ЭтотОбъект);
#КонецЕсли
#Если Клиент Тогда
    О = Новый ОписаниеОповещения("ЖивойОбработчик", ЭтотОбъект);
#КонецЕсли
    СтроковыеСсылки();
КонецПроцедуры

Процедура МёртвыйТолькоИзРегистрации()
КонецПроцедуры

Процедура МёртвыйНоЕстьСтрока()
КонецПроцедуры

Процедура ЖивойОбработчик()
КонецПроцедуры

Процедура ТолькоСтрока()
КонецПроцедуры

Процедура СтроковыеСсылки() Экспорт
    Выполнить("МёртвыйНоЕстьСтрока");
    Выполнить("ТолькоСтрока");
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_form_with_common_modules(code, &[]);
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedLocalMethod)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();

        assert_eq!(unused, vec!["Неиспользуемый локальный метод \"МёртвыйТолькоИзРегистрации\""]);
    }

    #[test]
    fn duplicate_foreign_notify_slots_do_not_keep_a_form_local_method_alive() {
        let handlers_xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
<CommonModule uuid="00000000-0000-0000-0000-000000000011"><Properties>
<Name>Handlers</Name><Global>false</Global><ClientManagedApplication>true</ClientManagedApplication>
<ClientOrdinaryApplication>false</ClientOrdinaryApplication><Server>true</Server>
<ExternalConnection>false</ExternalConnection><ServerCall>false</ServerCall>
<Privileged>false</Privileged><ReturnValuesReuse>DontUse</ReturnValuesReuse>
</Properties></CommonModule></MetaDataObject>"#;
        let handlers_source = r#"&НаКлиентеНаСервере
Процедура H() Экспорт
    Сообщить("external");
КонецПроцедуры
"#;
        let source = |ordinary_string_reference: bool| {
            format!(
                r#"&НаКлиенте
Процедура Зарегистрировать() Экспорт
    О = Новый ОписаниеОповещения("H", Handlers, , "H", Handlers);
    {ordinary_string_reference}
КонецПроцедуры

&НаКлиенте
Процедура H()
    Сообщить("local");
КонецПроцедуры
"#,
                ordinary_string_reference = if ordinary_string_reference {
                    "    Параметры = Новый Структура(\"Имя\", \"H\");"
                } else {
                    ""
                }
            )
        };
        let diagnostics = crate::test_utils::check_form_with_common_modules(
            &source(false),
            &[("Handlers", handlers_source, handlers_xml)],
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedLocalMethod)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            unused,
            vec!["Неиспользуемый локальный метод \"H\""],
            "duplicate foreign slots must not count as an ordinary local name reference: {diagnostics:#?}"
        );

        let diagnostics = crate::test_utils::check_form_with_common_modules(
            &source(true),
            &[("Handlers", handlers_source, handlers_xml)],
        );
        let unused = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedLocalMethod)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert!(
            !unused.iter().any(|message| message.contains("\"H\"")),
            "an ordinary independent string reference remains a local use: {diagnostics:#?}"
        );
    }

    #[test]
    fn external_notify_receiver_does_not_hide_form_local_method() {
        let code = r#"
&НаКлиенте
Процедура Зарегистрировать()
    ВнешнийМодуль = Новый Структура;
    О = Новый ОписаниеОповещения("ВнешнийОбработчик", ВнешнийМодуль);
    О = Новый ОписаниеОповещения("ЛокальныйОбработчик", ЭтотОбъект);
    П = Новый Структура("Имя", "СвязанныйСтрокой");
    Сообщить("register");
КонецПроцедуры

&НаКлиенте
Процедура ВнешнийОбработчик()
    Сообщить("external");
КонецПроцедуры

&НаКлиенте
Процедура ЛокальныйОбработчик()
    Сообщить("self");
КонецПроцедуры

&НаКлиенте
Процедура СвязанныйСтрокой()
    Сообщить("bound");
КонецПроцедуры

&НаКлиенте
Процедура НеИспользуемый()
    Сообщить("unused");
КонецПроцедуры
"#;
        let diagnostics = crate::test_utils::check_form_with_common_modules(code, &[]);
        let unused: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::UnusedLocalMethod)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();

        assert!(
            unused.iter().any(|message| message.contains("ВнешнийОбработчик")),
            "external receiver must not keep a same-named form method alive: {unused:?}"
        );
        assert!(
            unused.iter().any(|message| message.contains("НеИспользуемый")),
            "unrelated unused form method must remain flagged: {unused:?}"
        );
        assert!(
            !unused.iter().any(|message| message.contains("ЛокальныйОбработчик")),
            "ThisObject callback remains a valid form-local use: {unused:?}"
        );
        assert!(
            !unused.iter().any(|message| message.contains("СвязанныйСтрокой")),
            "other form string-name bindings remain protected: {unused:?}"
        );
    }

    #[test]
    fn test_name_literal_collision_suppresses_local_in_form() {
        // Documents an intentional precision tradeoff. In a form module, any
        // identifier-shaped string literal naming a local method counts as a use —
        // dynamic handler binding (code-created commands, helper modules fed a
        // parameter structure) leaves the literal as its only same-module trace. The
        // price: string *data* that happens to name a dead local exempts it, as with
        // this manager-method call whose second argument is not a handler.
        let code = r#"
&НаСервере
Процедура Настроить()
    Справочники.Номенклатура.УстановитьДействие("Опция", "НеИспользуемая");
КонецПроцедуры

&НаКлиенте
Процедура НеИспользуемая()
КонецПроцедуры
"#;
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let names: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedLocalMethod)
            .map(|d| d.message.clone())
            .collect();
        assert!(
            !names.iter().any(|m| m.contains("НеИспользуемая")),
            "a name literal matching a local method exempts it in a form module: {names:?}"
        );
    }

    #[test]
    fn test_name_literal_bound_handler_not_flagged_in_form() {
        // The handler name reaches `УстановитьДействие` only inside a helper from
        // another module — via a parameter structure or a code-created command — so
        // the same-module name literal is what marks the handler as reachable.
        let code = r#"
&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
    Параметры = Новый Структура("ИмяСобытия, ИмяПроцедурыОбработчика", "ПриИзменении", "ВесБруттоПриИзменении");
    Помощники.ДобавитьПолеФормы(ЭтаФорма, Параметры);
    Помощники.СоздатьКоманду(ЭтаФорма, "Дозагруз", "Дозагруз", "ДозагрузКоманда");
КонецПроцедуры

&НаКлиенте
Процедура ВесБруттоПриИзменении(Элемент)
КонецПроцедуры

&НаКлиенте
Процедура ДозагрузКоманда(Команда)
КонецПроцедуры

&НаКлиенте
Процедура ЛишняяПроцедура()
КонецПроцедуры
"#;
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let names: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnusedLocalMethod)
            .map(|d| d.message.clone())
            .collect();
        assert!(
            !names.iter().any(|m| m.contains("ВесБруттоПриИзменении")),
            "structure-bound handler must not be flagged: {names:?}"
        );
        assert!(
            !names.iter().any(|m| m.contains("ДозагрузКоманда")),
            "helper-created command action must not be flagged: {names:?}"
        );
        assert!(
            names.iter().any(|m| m.contains("ЛишняяПроцедура")),
            "genuinely unused method must stay flagged: {names:?}"
        );
    }

    #[test]
    fn both_handlers_of_an_extended_form_command_are_used() {
        let form = bsl_metadata::xml_parser::parse_form_xml(
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.17">
    <Commands>
        <Command name="Печать" id="1">
            <Action callType="Before">др_ПечатьПеред</Action>
            <Action callType="After">др_ПечатьПосле</Action>
        </Command>
    </Commands>
</Form>"#,
        )
        .unwrap();
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: Some(std::sync::Arc::new(form)),
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let code = "&НаКлиенте\nПроцедура др_ПечатьПеред(Команда)\nКонецПроцедуры\n\n\
&НаКлиенте\nПроцедура др_ПечатьПосле(Команда)\nКонецПроцедуры\n\n\
&НаКлиенте\nПроцедура Лишняя()\nКонецПроцедуры\n";
        let flagged: Vec<_> =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            })
            .into_iter()
            .map(|d| d.message)
            .collect();
        assert_eq!(flagged, ["Неиспользуемый локальный метод \"Лишняя\""]);
    }

    #[test]
    fn test_name_literal_does_not_exempt_outside_form_module() {
        let code = r#"
Процедура Настроить() Экспорт
    Имя = "Обработчик";
КонецПроцедуры

Процедура Обработчик()
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::CommonModule, code);
        let names: Vec<_> = diags.iter().map(|d| d.message.clone()).collect();
        assert!(
            names.iter().any(|m| m.contains("Обработчик")),
            "name literals exempt locals only in form modules: {names:?}"
        );
    }

    #[test]
    fn test_member_call_name_collision_suppresses_local() {
        // Documents an intentional precision tradeoff. The method segment of a
        // member call is counted receiver-blind, so a dead local `Очистить()`
        // is treated as used once any `Получатель.Очистить()` appears. This
        // mirrors bsl-language-server's name-based reachability and is the price
        // of catching the BSP callback pattern without cross-module flow.
        let code = r#"
Процедура Очистить()
КонецПроцедуры

Процедура Главная(Массив)
    Массив.Очистить();
КонецПроцедуры

Главная(Неопределено);
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_chained_dynamic_member_call_does_not_suppress_unused_local() {
        let code = r#"
Процедура Удалить()
КонецПроцедуры

Процедура Тест(Таблица)
    Таблица.Строки.Удалить(0);
КонецПроцедуры

Тест(Неопределено);
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
UnusedLocalMethod @ 2:11..2:18
  message: Неиспользуемый локальный метод "Удалить"
  severity: Warning"#]],
        );
    }

    #[test]
    fn test_extension_annotations_not_flagged() {
        let code = r#"
&Вместо("ОригинальныйМетод")
Процедура Расш_ОригинальныйМетод()
КонецПроцедуры

&Перед("ДругойМетод")
Процедура Расш_ДругойМетод()
КонецПроцедуры

&После("ТретийМетод")
Процедура Расш_ТретийМетод()
КонецПроцедуры

&ИзменениеИКонтроль("ЧетвертыйМетод")
Процедура Расш_ЧетвертыйМетод()
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_attachable_methods_not_flagged() {
        let code = r#"
Процедура Подключаемый_ОбработчикСобытия()
КонецПроцедуры

Процедура Attachable_EventHandler()
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_handler_methods_not_flagged() {
        let code = r#"
Процедура ПриСозданииОбъекта(Параметр)
КонецПроцедуры

Процедура OnObjectCreate(Parameter)
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_platform_event_handlers_not_flagged() {
        let code = r#"
Процедура ПередЗаписью(Отказ)
КонецПроцедуры

Процедура ПриЗаписи(Отказ)
КонецПроцедуры

Процедура ПередУдалением(Отказ)
КонецПроцедуры

Процедура ОбработкаЗаполнения(ДанныеЗаполнения)
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_method_called_in_module_code() {
        let code = r#"
Процедура ВызываемаяПроцедура()
КонецПроцедуры

ВызываемаяПроцедура();
"#;

        check_diagnostics_snapshot_for(code, DiagnosticCode::UnusedLocalMethod, expect![[r#""#]]);
    }

    #[test]
    fn test_http_service_handler_not_flagged() {
        use std::sync::Arc;

        let code = r#"
Функция createPOST(Запрос)
    Возврат Запрос;
КонецФункции

Функция НеИспользуемая()
    Возврат 1;
КонецФункции
"#;

        let method = bsl_metadata::HTTPServiceMethodBuilder::new()
            .name("POST")
            .http_method("POST")
            .handler("createPOST")
            .build();
        let template = bsl_metadata::HTTPServiceURLTemplateBuilder::new()
            .name("create")
            .template("/client/create")
            .add_method(method)
            .build();
        let http_service =
            bsl_metadata::HTTPServiceBuilder::new().name("lk").add_url_template(template).build();

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::HTTPServiceModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: Some(Arc::new(http_service)),
            web_service: None,
            integration_service: None,
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        assert_eq!(unused_diags.len(), 1);
        assert!(unused_diags[0].message.contains("НеИспользуемая"));
    }

    #[test]
    fn test_idle_handler_callback_not_flagged() {
        let code = r#"
Процедура ПриОткрытии() Экспорт
    ПодключитьОбработчикОжидания("ОкончаниеПостроенияФормы", 0.1, Истина);
КонецПроцедуры

Процедура ОкончаниеПостроенияФормы()
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
                UnusedLocalMethod @ 9:11..9:25
                  message: Неиспользуемый локальный метод "НеИспользуемая"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_notify_description_callback_not_flagged() {
        let code = r#"
Процедура ОткрытьВыбор() Экспорт
    Оповещение = Новый ОписаниеОповещения("ПослеВыбораФайла", ЭтотОбъект);
КонецПроцедуры

Процедура ПослеВыбораФайла(Результат, ДополнительныеПараметры) Экспорт
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
                UnusedLocalMethod @ 9:11..9:25
                  message: Неиспользуемый локальный метод "НеИспользуемая"
                  severity: Warning"#]],
        );
    }

    #[test]
    fn test_web_service_operation_handler_not_flagged() {
        use std::sync::Arc;

        let code = r#"
Функция GetJobsCount(СтрокаПараметров)
    Возврат 0;
КонецФункции

Функция НеИспользуемая()
    Возврат 1;
КонецФункции
"#;

        let operation = bsl_metadata::WebServiceOperationBuilder::new()
            .name("GetJobsCount")
            .procedure_name("GetJobsCount")
            .build();
        let web_service = bsl_metadata::WebServiceBuilder::new()
            .name("WMSMobileClientExchange")
            .add_operation(operation)
            .build();

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::WebServiceModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: Some(Arc::new(web_service)),
            integration_service: None,
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        assert_eq!(
            unused_diags.len(),
            1,
            "operation-bound method must be exempt, unbound one must stay flagged: {unused_diags:?}"
        );
        assert!(unused_diags[0].message.contains("НеИспользуемая"));
    }

    fn form_module_metadata(form: bsl_metadata::Form) -> hir::ModuleMetadata {
        hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: Some(std::sync::Arc::new(form)),
            http_service: None,
            web_service: None,
            integration_service: None,
        }
    }

    const ORDINARY_FORM_MODULE: &str = r#"
Процедура КнопкаОКНажатие(Кнопка)
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;

    #[test]
    fn test_ordinary_form_with_unknown_dialog_reports_no_unused_methods() {
        let form = bsl_metadata::Form::ordinary_without_dialog("Форма");
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            form_module_metadata(form),
            ORDINARY_FORM_MODULE,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();
        assert!(unused.is_empty(), "unknown dialog must stay silent: {unused:?}");
    }

    #[test]
    fn ordinary_form_with_controls_and_unread_bindings_does_not_claim_unused_handlers() {
        let form = bsl_metadata::xml_parser::parse_ordinary_form_sidecar(
            r#"{
          "schema":3,"form":{"name":"Dialog"},
          "controls":[{"kind":"button","name":"Accept","id":1}],
          "inspectionLimitations":["event_bindings_unread"]
        }"#,
            "Dialog",
        )
        .unwrap();
        assert!(form.ordinary_dialog_known());
        assert!(form.find_element("Accept").is_some());
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            form_module_metadata(form),
            ORDINARY_FORM_MODULE,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();
        assert!(
            unused.is_empty(),
            "bindings are unread even though controls are available: {unused:?}"
        );
    }

    #[test]
    fn test_ordinary_form_with_known_dialog_still_reports_unused_methods() {
        let mut form = bsl_metadata::Form::ordinary_without_dialog("Форма");
        form.ordinary_dialog_known = true;
        form.ordinary_bindings_known = true;
        form.event_handlers.push(bsl_metadata::FormEventHandler {
            event_type: "Нажатие".to_string(),
            handler_name: "КнопкаОКНажатие".to_string(),
        });
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            form_module_metadata(form),
            ORDINARY_FORM_MODULE,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();
        assert_eq!(unused.len(), 1, "{unused:?}");
        assert!(unused[0].message.contains("НеИспользуемая"));
    }

    #[test]
    fn test_form_of_unknown_type_still_reports_unused_methods() {
        let form = bsl_metadata::Form::new(
            "Форма".to_string(),
            bsl_metadata::FormType::Unknown,
            uuid::Uuid::nil(),
        );
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            form_module_metadata(form),
            ORDINARY_FORM_MODULE,
            |_metadata, ctx| super::check(ctx),
        );
        let unused: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();
        assert!(
            unused.iter().any(|d| d.message.contains("НеИспользуемая")),
            "only an ordinary form drops the check: {unused:?}"
        );
    }

    #[test]
    fn test_form_element_event_handler_not_flagged() {
        use std::sync::Arc;

        let code = r#"
&НаКлиенте
Процедура СписокПриАктивизацииСтроки(Элемент)
КонецПроцедуры

&НаСервере
Процедура ПриСозданииНаСервере(Отказ, СтандартнаяОбработка)
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;

        let form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events>
        <Event name="OnCreateAtServer">ПриСозданииНаСервере</Event>
    </Events>
    <ChildItems>
        <Table name="Список" id="1">
            <Events>
                <Event name="OnActivateRow">СписокПриАктивизацииСтроки</Event>
            </Events>
        </Table>
    </ChildItems>
</Form>"#;

        let form = bsl_metadata::xml_parser::parse_form_xml(form_xml).unwrap();

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: Some(Arc::new(form)),
            http_service: None,
            web_service: None,
            integration_service: None,
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        assert_eq!(
            unused_diags.len(),
            1,
            "Expected 1 diagnostic, got {}. Diagnostics: {:?}",
            unused_diags.len(),
            unused_diags.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
        assert!(unused_diags[0].message.contains("НеИспользуемая"));
    }

    #[test]
    fn test_integration_service_channel_handler_not_flagged() {
        use std::sync::Arc;

        let code = r#"
Процедура ОбработатьСообщениеОбычныйПриоритет(Сообщение, Отказ)
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;

        let channel = bsl_metadata::IntegrationServiceChannelBuilder::new()
            .name("input_from_SM_normal_priority")
            .receive_message_processing("ОбработатьСообщениеОбычныйПриоритет")
            .build();
        let service = bsl_metadata::IntegrationServiceBuilder::new()
            .name("ОбменСообщениями")
            .add_channel(channel)
            .build();

        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::IntegrationServiceModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: Some(Arc::new(service)),
        };

        let diagnostics =
            crate::test_utils::check_metadata_diagnostic(metadata, code, |_metadata, ctx| {
                super::check(ctx)
            });
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        assert_eq!(
            unused_diags.len(),
            1,
            "channel-bound handler must be exempt, unbound one must stay flagged: {unused_diags:?}"
        );
        assert!(unused_diags[0].message.contains("НеИспользуемая"));
    }

    fn module_metadata(module_type: bsl_metadata::ModuleType) -> hir::ModuleMetadata {
        hir::ModuleMetadata {
            module_type,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        }
    }

    fn unused_in_module(
        module_type: bsl_metadata::ModuleType,
        code_text: &str,
    ) -> Vec<crate::Diagnostic> {
        let diagnostics = crate::test_utils::check_metadata_diagnostic(
            module_metadata(module_type),
            code_text,
            |_metadata, ctx| super::check(ctx),
        );
        diagnostics.into_iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect()
    }

    #[test]
    fn test_application_module_event_handlers_not_flagged() {
        let code = r#"
Процедура ПередНачаломРаботыСистемы()
КонецПроцедуры

Процедура ОбработкаВнешнегоСобытия(Источник, Событие, Данные)
КонецПроцедуры

Процедура ПриГлобальномПоиске(СтрокаПоиска, ПланПоиска)
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::ManagedApplicationModule, code);
        assert_eq!(
            diags.len(),
            1,
            "only the genuinely unused method must stay flagged: {:?}",
            diags.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
        assert!(diags[0].message.contains("НеИспользуемая"));
    }

    #[test]
    fn test_session_module_handler_not_flagged() {
        let code = r#"
Процедура УстановкаПараметровСеанса(ИменаПараметровСеанса)
КонецПроцедуры

Процедура НеИспользуемая()
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::SessionModule, code);
        assert_eq!(diags.len(), 1, "{:?}", diags.iter().map(|d| &d.message).collect::<Vec<_>>());
        assert!(diags[0].message.contains("НеИспользуемая"));
    }

    #[test]
    fn test_application_handler_name_in_common_module_still_flagged() {
        // Strict module-kind gating: an application-module handler NAME living in a
        // common module is not a platform entry point there and must stay flagged.
        let code = r#"
Процедура ПередНачаломРаботыСистемы()
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::CommonModule, code);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("ПередНачаломРаботыСистемы"));
    }

    #[test]
    fn test_external_connection_module_only_run_lifecycle_exempt() {
        // The non-interactive external connection invokes start/exit only. A
        // managed-only UI handler and the interactive "before" hook are NOT entry
        // points here and must stay flagged.
        let code = r#"
Процедура ПриНачалеРаботыСистемы()
КонецПроцедуры

Процедура ПередНачаломРаботыСистемы()
КонецПроцедуры

Процедура ПриГлобальномПоиске(СтрокаПоиска, ПланПоиска)
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::ExternalConnectionModule, code);
        let names: Vec<_> = diags.iter().map(|d| d.message.clone()).collect();
        assert_eq!(diags.len(), 2, "{names:?}");
        assert!(names.iter().any(|m| m.contains("ПередНачаломРаботыСистемы")));
        assert!(names.iter().any(|m| m.contains("ПриГлобальномПоиске")));
    }

    #[test]
    fn test_ordinary_application_module_no_managed_ui_handlers() {
        // Ordinary application exposes lifecycle + external event, but the
        // managed-only global-search handler must stay flagged.
        let code = r#"
Процедура ПередНачаломРаботыСистемы()
КонецПроцедуры

Процедура ПриГлобальномПоиске(СтрокаПоиска, ПланПоиска)
КонецПроцедуры
"#;
        let diags = unused_in_module(bsl_metadata::ModuleType::OrdinaryApplicationModule, code);
        assert_eq!(diags.len(), 1, "{:?}", diags.iter().map(|d| &d.message).collect::<Vec<_>>());
        assert!(diags[0].message.contains("ПриГлобальномПоиске"));
    }

    #[test]
    fn test_case_insensitive_call() {
        let code = r#"
Процедура МояПроцедура()
КонецПроцедуры

Процедура Главная()
    МОЯПРОЦЕДУРА();
КонецПроцедуры
"#;

        let diagnostics = check_hir_diagnostic(code);
        let unused_diags: Vec<_> =
            diagnostics.iter().filter(|d| d.code == DiagnosticCode::UnusedLocalMethod).collect();

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UnusedLocalMethod,
            expect![[r#"
            UnusedLocalMethod @ 5:11..5:18
              message: Неиспользуемый локальный метод "Главная"
              severity: Warning"#]],
        );
        assert!(unused_diags[0].message.contains("Главная"));
    }
}
