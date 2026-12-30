use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{
    BinaryOp, Body, BodyEvents, Expr, ExprId, ExprIdx, IdConversion, InferOwnerResult, Literal,
    LocalRange, Name, Stmt, StmtId,
};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{contains_ignore_case, eq_ignore_case, CaseExt};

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

fn has_str_template_calls(text: &str) -> bool {
    contains_ignore_case(text, "стршаблон") || contains_ignore_case(text, "strtemplate")
}

fn is_str_template_call_name(name: &str) -> bool {
    eq_ignore_case(name, "стршаблон") || eq_ignore_case(name, "strtemplate")
}

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::IncorrectUseOfStrTemplate;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    if !has_str_template_calls(&ctx.root().text().to_string()) {
        return;
    }

    check_semantic_inline_templates(ctx, code, acc);

    if ctx.is_module_code() {
        return;
    }

    let body = ctx.body();
    let source_map = ctx.source_map();
    let mut candidates: Vec<(StmtId, ExprId, usize)> = Vec::new();

    for (stmt_id, stmt) in body.stmts_iter() {
        let expr_id = match stmt {
            Stmt::Expr(id) => Some(*id),
            Stmt::Assign { value, .. } => Some(*value),
            _ => None,
        };

        if let Some(expr_id) = expr_id {
            let expr = body.expr(ExprId::from_idx(expr_id));

            let (method_name, args) = match expr {
                Expr::Call { callee, args } => {
                    if let Expr::Path(name) = body.expr(ExprId::from_idx(*callee)) {
                        (name.as_str(), args)
                    } else {
                        continue;
                    }
                }
                Expr::MethodCall { method, args, .. } => (method.as_str(), args),
                _ => continue,
            };

            if !is_str_template_call_name(method_name) {
                continue;
            }

            if args.is_empty() {
                continue;
            }

            let template_expr_id = ExprId::from_idx(args[0]);
            let param_count = args.len() - 1;

            if matches!(body.expr(template_expr_id), Expr::Literal(Literal::String(_))) {
                continue;
            }

            candidates.push((stmt_id, template_expr_id, param_count));
        }
    }

    if candidates.is_empty() {
        return;
    }

    let Some(reaching_defs) = ctx.reaching_definitions() else { return };

    for (stmt_id, template_expr_id, param_count) in candidates {
        if let Some(template_string) =
            resolve_expr_to_string(template_expr_id, body, &reaching_defs, stmt_id)
        {
            if is_wrong_str_template(&template_string, param_count) {
                if let Some(range) = source_map.expr_range(template_expr_id) {
                    acc.push(Diagnostic {
                        code,
                        message: format!(
                            "Template '{}' requires {} parameters but {} provided",
                            template_string.chars().take(50).collect::<String>(),
                            count_required_params(&template_string),
                            param_count
                        ),
                        severity: ctx.severity(code),
                        range,
                        tags: ctx.tags(code),
                        fixes: vec![],
                    });
                }
            }
        }
    }
}

const MAX_TEMPLATE_DEPTH: u32 = 32;
const MAX_MULTILINGUAL_BYTES: usize = 128 * 1024;

enum TemplateText {
    Single(String),
    Multilingual {
        entries: Vec<(String, String)>,
        /// True when `НСтр`/`NStr` has a non-constant 2nd argument (language selector),
        /// e.g. `КодЯзыка` or a misplaced `)` like `СтрШаблон(НСтр("ru='...%1'", Версия()))`.
        dynamic_selector: bool,
    },
}

fn check_semantic_inline_templates(
    ctx: &BodyContext,
    code: DiagnosticCode,
    acc: &mut Vec<Diagnostic<LocalRange>>,
) {
    let body = ctx.body();
    let events = BodyEvents::collect(body);
    let mut candidates: Vec<(ExprId, ExprId, ExprIdx, usize)> = Vec::new();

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
                if !is_str_template_call_name(name.as_str()) {
                    continue;
                }
                let Some(&first_arg) = args.first() else {
                    continue;
                };
                if !needs_semantic_inline_resolution(body, first_arg) {
                    continue;
                }
                candidates.push((call_site.call, callee_id, first_arg, args.len() - 1));
            }
        }
    }

    if candidates.is_empty() {
        return;
    }

    let infer = ctx.infer();
    let mut local_names: Option<FxHashSet<String>> = None;
    let source_map = ctx.source_map();

    for (call_expr_id, callee_id, first_arg, param_count) in candidates {
        if infer.is_user_call(callee_id) {
            continue;
        }
        let Some(template) =
            resolve_semantic_template(ctx, body, &infer, &mut local_names, first_arg, 0)
        else {
            continue;
        };
        if !template_is_wrong(&template, param_count) {
            continue;
        }
        if let Some(range) = source_map.expr_range(call_expr_id) {
            acc.push(Diagnostic {
                code,
                message: "Некорректное использование СтрШаблон".to_string(),
                severity: ctx.severity(code),
                range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }
}

fn is_nstr_name(name: &str) -> bool {
    eq_ignore_case(name, "нстр") || eq_ignore_case(name, "nstr")
}

fn is_symbols_name(name: &str) -> bool {
    eq_ignore_case(name, "символы") || eq_ignore_case(name, "chars")
}

fn constant_char_field(field: &str) -> Option<&'static str> {
    match field.fold_lower().as_str() {
        "пс" | "lf" => Some("\n"),
        "вк" | "cr" => Some("\r"),
        "таб" | "tab" => Some("\t"),
        "нпп" | "nbsp" => Some("\u{00A0}"),
        "втаб" | "vtab" => Some("\u{000B}"),
        "пф" | "ff" => Some("\u{000C}"),
        _ => None,
    }
}

/// True when `expr` is a closed tree of literals, `+`, `Символы.*`/`Chars.*`, and
/// `НСтр`/`NStr` containing at least one name-resolved construct (`НСтр`/`Символы`).
/// Pure literals and pure literal `+` chains are already checked during lowering.
fn needs_semantic_inline_resolution(body: &Body, expr: ExprIdx) -> bool {
    let mut has_semantic_node = false;
    is_semantic_inline_shape(body, expr, 0, &mut has_semantic_node) && has_semantic_node
}

fn is_semantic_inline_shape(
    body: &Body,
    expr: ExprIdx,
    depth: u32,
    has_semantic_node: &mut bool,
) -> bool {
    if depth > MAX_TEMPLATE_DEPTH {
        return false;
    }
    let mut stack = vec![expr];
    while let Some(current) = stack.pop() {
        match body.expr_idx(current) {
            Expr::Literal(Literal::String(_)) => {}
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
                stack.push(*rhs);
                stack.push(*lhs);
            }
            Expr::Field { base, field } => {
                let Expr::Path(base_name) = body.expr_idx(*base) else {
                    return false;
                };
                if !is_symbols_name(base_name.as_str())
                    || constant_char_field(field.as_str()).is_none()
                {
                    return false;
                }
                *has_semantic_node = true;
            }
            Expr::Call { callee, args } => {
                let Expr::Path(name) = body.expr_idx(*callee) else {
                    return false;
                };
                if !is_nstr_name(name.as_str()) {
                    return false;
                }
                let Some(&first_arg) = args.first() else {
                    return false;
                };
                *has_semantic_node = true;
                if !is_semantic_inline_shape(body, first_arg, depth + 1, has_semantic_node) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn is_shadowed_global_name(
    ctx: &BodyContext,
    body: &Body,
    infer: &InferOwnerResult,
    local_names: &mut Option<FxHashSet<String>>,
    expr_id: ExprId,
    name: &Name,
) -> bool {
    if ctx.interface_variable_named(name).is_some() {
        return true;
    }
    let locals = local_names.get_or_insert_with(|| collect_local_names(body));
    if locals.contains(&name.as_str().fold_lower()) {
        return true;
    }
    infer.is_nonlocal_value_read(expr_id)
}

fn collect_local_names(body: &Body) -> FxHashSet<String> {
    let mut names = FxHashSet::default();
    for (_, binding) in body.bindings_iter() {
        names.insert(binding.name.as_str().fold_lower());
    }
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::Assign { target, .. } = stmt {
            if let Expr::Path(name) = body.expr(ExprId::from_idx(*target)) {
                names.insert(name.as_str().fold_lower());
            }
        }
    }
    names
}

fn resolve_semantic_template(
    ctx: &BodyContext,
    body: &Body,
    infer: &InferOwnerResult,
    local_names: &mut Option<FxHashSet<String>>,
    expr: ExprIdx,
    depth: u32,
) -> Option<TemplateText> {
    if depth > MAX_TEMPLATE_DEPTH {
        return None;
    }
    match body.expr_idx(expr) {
        Expr::Literal(Literal::String(s)) => Some(TemplateText::Single(s.clone())),
        Expr::Field { base, field } => {
            let base_id = ExprId::from_idx(*base);
            let Expr::Path(base_name) = body.expr(base_id) else {
                return None;
            };
            if !is_symbols_name(base_name.as_str())
                || is_shadowed_global_name(ctx, body, infer, local_names, base_id, base_name)
            {
                return None;
            }
            constant_char_field(field.as_str()).map(|s| TemplateText::Single(s.to_string()))
        }
        Expr::BinaryOp { op: BinaryOp::Add, .. } => {
            let mut stack = vec![expr];
            let mut acc: Option<TemplateText> = None;
            while let Some(current) = stack.pop() {
                if let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = body.expr_idx(current) {
                    stack.push(*rhs);
                    stack.push(*lhs);
                    continue;
                }
                let piece =
                    resolve_semantic_template(ctx, body, infer, local_names, current, depth + 1)?;
                acc = match acc {
                    None => Some(piece),
                    Some(prev) => Some(concat_template_text(prev, piece)?),
                };
            }
            acc
        }
        Expr::Call { callee, args } => {
            let callee_id = ExprId::from_idx(*callee);
            let Expr::Path(name) = body.expr(callee_id) else {
                return None;
            };
            if !is_nstr_name(name.as_str()) || infer.is_user_call(callee_id) {
                return None;
            }
            let &first_arg = args.first()?;
            let TemplateText::Single(raw) =
                resolve_semantic_template(ctx, body, infer, local_names, first_arg, depth + 1)?
            else {
                return None;
            };
            let raw_entries = hir::extract_language_entries(&raw);
            if raw_entries.is_empty() {
                return None;
            }
            let mut entries = Vec::with_capacity(raw_entries.len());
            for (lang, value) in raw_entries {
                entries.push((lang, value?));
            }
            match args.get(1) {
                Some(&lang_arg) if !matches!(body.expr_idx(lang_arg), Expr::Missing) => {
                    if let Some(TemplateText::Single(selected)) = resolve_semantic_template(
                        ctx,
                        body,
                        infer,
                        local_names,
                        lang_arg,
                        depth + 1,
                    ) {
                        let selected_lower = selected.trim().fold_lower();
                        if selected_lower.is_empty() {
                            return Some(TemplateText::Multilingual {
                                entries,
                                dynamic_selector: false,
                            });
                        }
                        let mut matched: Option<String> = None;
                        for (lang, value) in entries {
                            if lang != selected_lower {
                                continue;
                            }
                            match &matched {
                                None => matched = Some(value),
                                Some(prev) if prev == &value => {}
                                Some(_) => return None,
                            }
                        }
                        matched.map(TemplateText::Single)
                    } else {
                        Some(TemplateText::Multilingual { entries, dynamic_selector: true })
                    }
                }
                _ => Some(TemplateText::Multilingual { entries, dynamic_selector: false }),
            }
        }
        _ => None,
    }
}

fn unique_lang_map(entries: &[(String, String)]) -> FxHashMap<&str, Option<&str>> {
    let mut map = FxHashMap::default();
    for (lang, val) in entries {
        map.entry(lang.as_str())
            .and_modify(|slot: &mut Option<&str>| {
                if *slot != Some(val.as_str()) {
                    *slot = None;
                }
            })
            .or_insert(Some(val.as_str()));
    }
    map
}

fn concat_template_text(left: TemplateText, right: TemplateText) -> Option<TemplateText> {
    match (left, right) {
        (TemplateText::Single(mut a), TemplateText::Single(b)) => {
            a.push_str(&b);
            Some(TemplateText::Single(a))
        }
        (TemplateText::Multilingual { mut entries, dynamic_selector }, TemplateText::Single(b)) => {
            let cap_fanout = entries.len() > 1;
            let mut total_bytes: usize = 0;
            for (_, val) in &mut entries {
                total_bytes = total_bytes.saturating_add(val.len().saturating_add(b.len()));
                if cap_fanout && total_bytes > MAX_MULTILINGUAL_BYTES {
                    return None;
                }
                val.push_str(&b);
            }
            Some(TemplateText::Multilingual { entries, dynamic_selector })
        }
        (TemplateText::Single(a), TemplateText::Multilingual { mut entries, dynamic_selector }) => {
            let cap_fanout = entries.len() > 1;
            let mut total_bytes: usize = 0;
            for (_, val) in &mut entries {
                total_bytes = total_bytes.saturating_add(a.len().saturating_add(val.len()));
                if cap_fanout && total_bytes > MAX_MULTILINGUAL_BYTES {
                    return None;
                }
                val.insert_str(0, &a);
            }
            Some(TemplateText::Multilingual { entries, dynamic_selector })
        }
        (
            TemplateText::Multilingual { entries: a, dynamic_selector: false },
            TemplateText::Multilingual { entries: b, dynamic_selector: false },
        ) => {
            let a_map = unique_lang_map(&a);
            let b_map = unique_lang_map(&b);
            let mut seen = FxHashSet::default();
            let mut combined = Vec::new();
            let mut total_bytes: usize = 0;
            for (lang, a_val) in &a {
                if !seen.insert(lang.as_str()) {
                    continue;
                }
                if !matches!(a_map.get(lang.as_str()), Some(Some(_))) {
                    continue;
                }
                let Some(Some(b_val)) = b_map.get(lang.as_str()) else {
                    continue;
                };
                total_bytes = total_bytes.saturating_add(a_val.len().saturating_add(b_val.len()));
                if !combined.is_empty() && total_bytes > MAX_MULTILINGUAL_BYTES {
                    return None;
                }
                let mut merged = String::with_capacity(a_val.len() + b_val.len());
                merged.push_str(a_val);
                merged.push_str(b_val);
                combined.push((lang.clone(), merged));
            }
            (!combined.is_empty()).then_some(TemplateText::Multilingual {
                entries: combined,
                dynamic_selector: false,
            })
        }
        _ => None,
    }
}

fn template_is_wrong(template: &TemplateText, param_count: usize) -> bool {
    match template {
        TemplateText::Single(text) => !text.is_empty() && is_wrong_str_template(text, param_count),
        TemplateText::Multilingual { entries, dynamic_selector } => {
            if *dynamic_selector {
                !entries.is_empty()
                    && entries.iter().all(|(_, text)| {
                        !text.is_empty() && is_wrong_str_template(text, param_count)
                    })
            } else {
                entries
                    .iter()
                    .any(|(_, text)| !text.is_empty() && is_wrong_str_template(text, param_count))
            }
        }
    }
}

fn resolve_expr_to_string(
    expr_id: ExprId,
    body: &hir::Body,
    reaching_defs: &hir::dataflow::reaching_defs::ReachingDefsResult,
    stmt_id: StmtId,
) -> Option<String> {
    resolve_expr_to_string_impl(expr_id, body, reaching_defs, stmt_id, 0)
}

fn resolve_expr_to_string_impl(
    expr_id: ExprId,
    body: &hir::Body,
    reaching_defs: &hir::dataflow::reaching_defs::ReachingDefsResult,
    stmt_id: StmtId,
    depth: u32,
) -> Option<String> {
    const MAX_DEPTH: u32 = 10;

    if depth > MAX_DEPTH {
        return None;
    }

    match body.expr(expr_id) {
        Expr::Literal(Literal::String(s)) => Some(s.to_string()),

        Expr::Path(var_name) => {
            let defs = reaching_defs.defs_for_var_at_stmt(var_name.as_str(), stmt_id)?;
            if defs.is_empty() {
                return None;
            }

            let mut resolved_values = std::collections::HashSet::new();

            for def in defs {
                let value = resolve_definition(&def, body, reaching_defs, stmt_id, depth + 1)?;
                resolved_values.insert(value);
            }

            if resolved_values.len() == 1 {
                resolved_values.into_iter().next()
            } else {
                None
            }
        }

        _ => None,
    }
}

fn resolve_definition(
    def: &hir::dataflow::reaching_defs::Definition,
    body: &hir::Body,
    reaching_defs: &hir::dataflow::reaching_defs::ReachingDefsResult,
    _current_stmt: StmtId,
    depth: u32,
) -> Option<String> {
    match def.def_site {
        hir::dataflow::reaching_defs::DefSite::Assignment(assign_raw_idx) => {
            let assign_stmt_id = StmtId::from_raw(assign_raw_idx);

            if let Stmt::Assign { value, .. } = body.stmt(assign_stmt_id) {
                resolve_expr_to_string_impl(
                    ExprId::from_idx(*value),
                    body,
                    reaching_defs,
                    assign_stmt_id,
                    depth,
                )
            } else {
                None
            }
        }
        _ => None,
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

pub fn from_hir(range: LocalRange, ctx: &AnalysisContext) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::IncorrectUseOfStrTemplate;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }

    Some(Diagnostic {
        code,
        message: "Некорректное использование СтрШаблон".to_string(),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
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
    }
}
