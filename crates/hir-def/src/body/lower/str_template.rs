//! Evaluation of inline `СтрШаблон` / `StrTemplate` template arguments on lowered HIR.
//!
//! Only a template written directly in the first argument — string literals,
//! `Символы.*` / `Chars.*` constants, `+` concatenations of them, or `НСтр`/`NStr`
//! over them — is judged here. Strings nested inside other expressions (keys like
//! `Шаблоны["Имя"]`, arguments of other calls, concatenations with variables) are
//! not the template itself and are left silent.

use intern::NormName;
use rustc_hash::FxHashMap;
use stdx::case::{eq_ignore_case, CaseExt};

use crate::hir::{BinaryOp, Expr, ExprIdx, Literal};

use super::LoweringCtx;

const MAX_TEMPLATE_DEPTH: u32 = 32;
const MAX_TEMPLATE_BYTES: usize = 16 * 1024;

enum TemplateText {
    Single(String),
    Multilingual {
        entries: Vec<(String, String)>,
        /// True when `НСтр` was given a non-constant 2nd argument (language selector),
        /// e.g. `КодЯзыка` or a misplaced `)` like `СтрШаблон(НСтр("ru='...%1'", Версия()))`.
        dynamic_selector: bool,
    },
}

pub(super) fn has_wrong_str_template(
    ctx: &LoweringCtx,
    template_arg: ExprIdx,
    param_count: usize,
) -> bool {
    match resolve_template_text(ctx, template_arg, 0) {
        Some(TemplateText::Single(text)) => {
            !text.is_empty() && super::expr::is_wrong_str_template(&text, param_count)
        }
        Some(TemplateText::Multilingual { entries, dynamic_selector }) => {
            if dynamic_selector {
                // With a dynamic language selector, flag only when every translation is
                // non-empty and wrong so a call that always picks a valid locale stays clean.
                !entries.is_empty()
                    && entries.iter().all(|(_, text)| {
                        !text.is_empty() && super::expr::is_wrong_str_template(text, param_count)
                    })
            } else {
                entries.iter().any(|(_, text)| {
                    !text.is_empty() && super::expr::is_wrong_str_template(text, param_count)
                })
            }
        }
        None => false,
    }
}

fn is_local_or_param(ctx: &LoweringCtx, name: &str) -> bool {
    let key = NormName::intern(name);
    ctx.local_vars.contains_key(&key) || ctx.param_names.contains(&key)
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

fn resolve_template_text(ctx: &LoweringCtx, expr: ExprIdx, depth: u32) -> Option<TemplateText> {
    if depth > MAX_TEMPLATE_DEPTH {
        return None;
    }

    match ctx.body.expr_idx(expr) {
        Expr::Literal(Literal::String(s)) => {
            (s.len() <= MAX_TEMPLATE_BYTES).then(|| TemplateText::Single(s.clone()))
        }
        Expr::Field { base, field } => {
            let Expr::Path(base_name) = ctx.body.expr_idx(*base) else {
                return None;
            };
            let base_str = base_name.as_str();
            if !(eq_ignore_case(base_str, "символы") || eq_ignore_case(base_str, "chars"))
                || is_local_or_param(ctx, base_str)
            {
                return None;
            }
            constant_char_field(field.as_str()).map(|s| TemplateText::Single(s.to_string()))
        }
        Expr::BinaryOp { op: BinaryOp::Add, .. } => {
            // Flatten arbitrarily long `+` chains iteratively so long multi-line
            // string concatenations do not hit recursion limits.
            let mut stack = vec![expr];
            let mut acc: Option<TemplateText> = None;

            while let Some(current) = stack.pop() {
                if let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = ctx.body.expr_idx(current) {
                    stack.push(*rhs);
                    stack.push(*lhs);
                    continue;
                }
                let piece = resolve_template_text(ctx, current, depth + 1)?;
                acc = match acc {
                    None => Some(piece),
                    Some(prev) => Some(concat_template_text(prev, piece)?),
                };
            }
            acc
        }
        Expr::Call { callee, args } => {
            let Expr::Path(name) = ctx.body.expr_idx(*callee) else {
                return None;
            };
            let name_str = name.as_str();
            if !(eq_ignore_case(name_str, "нстр") || eq_ignore_case(name_str, "nstr"))
                || is_local_or_param(ctx, name_str)
            {
                return None;
            }
            let &first_arg = args.first()?;
            let TemplateText::Single(raw) = resolve_template_text(ctx, first_arg, depth + 1)?
            else {
                return None;
            };
            let raw_entries = crate::extract_language_entries(&raw);
            if raw_entries.is_empty() {
                return None;
            }
            let mut entries = Vec::with_capacity(raw_entries.len());
            for (lang, value) in raw_entries {
                entries.push((lang, value?));
            }

            match args.get(1) {
                Some(&lang_arg) if !matches!(ctx.body.expr_idx(lang_arg), Expr::Missing) => {
                    if let Some(TemplateText::Single(selected)) =
                        resolve_template_text(ctx, lang_arg, depth + 1)
                    {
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

fn unique_lang_map(entries: &[(String, String)]) -> Option<FxHashMap<&str, &str>> {
    let mut map = FxHashMap::default();
    for (lang, val) in entries {
        match map.get(lang.as_str()) {
            None => {
                map.insert(lang.as_str(), val.as_str());
            }
            Some(&prev) if prev == val.as_str() => {}
            Some(_) => return None,
        }
    }
    Some(map)
}

fn concat_template_text(left: TemplateText, right: TemplateText) -> Option<TemplateText> {
    match (left, right) {
        (TemplateText::Single(mut a), TemplateText::Single(b)) => {
            if a.len().saturating_add(b.len()) > MAX_TEMPLATE_BYTES {
                return None;
            }
            a.push_str(&b);
            Some(TemplateText::Single(a))
        }
        (TemplateText::Multilingual { mut entries, dynamic_selector }, TemplateText::Single(b)) => {
            for (_, val) in &mut entries {
                if val.len().saturating_add(b.len()) > MAX_TEMPLATE_BYTES {
                    return None;
                }
                val.push_str(&b);
            }
            Some(TemplateText::Multilingual { entries, dynamic_selector })
        }
        (TemplateText::Single(a), TemplateText::Multilingual { mut entries, dynamic_selector }) => {
            for (_, val) in &mut entries {
                if a.len().saturating_add(val.len()) > MAX_TEMPLATE_BYTES {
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
            let a_map = unique_lang_map(&a)?;
            let b_map = unique_lang_map(&b)?;
            if a_map.len() != b_map.len() {
                return None;
            }
            let mut combined = Vec::with_capacity(a.len());
            for (lang, mut a_val) in a {
                let &b_val = b_map.get(lang.as_str())?;
                if a_val.len().saturating_add(b_val.len()) > MAX_TEMPLATE_BYTES {
                    return None;
                }
                a_val.push_str(b_val);
                combined.push((lang, a_val));
            }
            Some(TemplateText::Multilingual { entries: combined, dynamic_selector: false })
        }
        _ => None,
    }
}
