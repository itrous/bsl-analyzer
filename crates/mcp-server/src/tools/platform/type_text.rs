//! What the text of a platform type shows: its constructors, methods and properties.

use std::fmt::Write;

use bsl_platform::{PlatformDataInner, PlatformType};

use super::constructor::{constructor_name, format_constructor};
use super::{display_type_name, properties_of_type, type_lookup_name};

pub(super) fn format_type_info(platform: &PlatformDataInner, pt: &PlatformType) -> String {
    let display_ru = display_type_name(&pt.name);
    let display_en = display_type_name(&pt.english_name);
    let lookup = type_lookup_name(platform, &pt.name, &pt.english_name);
    let mut out = format!("# {display_ru} / {display_en}\n\n");

    format_constructors(&mut out, platform, &pt.name, lookup);

    let methods = platform.get_type_methods(lookup);
    let properties = properties_of_type(platform, pt, lookup);
    if methods.is_empty() {
        // Only call a type method-less if it also has no constructor or property surface —
        // otherwise the other sections carry its real API.
        if properties.is_empty() && platform.get_constructors(lookup).is_empty() {
            let _ = writeln!(out, "Методов нет.");
        }
    } else {
        let _ = writeln!(out, "## Методы ({})\n", methods.len());
        let _ = writeln!(out, "| Имя | English | Возвращает |");
        let _ = writeln!(out, "|-----|---------|------------|");
        for m in &methods {
            let ret = m.return_type.as_deref().unwrap_or("—");
            let _ = writeln!(out, "| {} | {} | {ret} |", m.name, m.english_name);
        }
        out.push('\n');
    }
    if !properties.is_empty() {
        let _ = writeln!(out, "## Свойства ({})\n", properties.len());
        let _ = writeln!(out, "| Имя | English | Тип |");
        let _ = writeln!(out, "|-----|---------|-----|");
        for property in &properties {
            let types = if property.property_types.is_empty() {
                "—".to_owned()
            } else {
                property.property_types.join(", ")
            };
            let _ = writeln!(out, "| {} | {} | {types} |", property.name, property.english_name);
        }
        out.push('\n');
    }
    let member = match (methods.is_empty(), properties.is_empty()) {
        (false, true) => "ИмяМетода",
        (true, false) => "ИмяСвойства",
        (false, false) => "ИмяМетодаИлиСвойства",
        (true, true) => return out,
    };
    let _ = writeln!(
        out,
        "Подробная справка: `syntax_help` с name=\"{member}\", type_name=\"{}\".",
        display_type_name(lookup)
    );
    let has_collision = !methods.is_empty()
        && properties.iter().any(|property| {
            (!property.name.is_empty() && platform.get_method(lookup, &property.name).is_some())
                || (!property.english_name.is_empty()
                    && platform.get_method(lookup, &property.english_name).is_some())
        });
    if has_collision {
        let _ = writeln!(
            out,
            "Если метод и свойство называются одинаково, по имени откроется метод; \
             для свойства используйте `reference_id` из `list_platform`."
        );
    }

    out
}

/// Render a type's constructors (`Новый Тип(…)`). A type whose entire API is its
/// constructor (`ОписаниеОповещения`, `Граница`, `ОписаниеТипов`) would otherwise show
/// only "Методов нет." and hide its real surface.
fn format_constructors(out: &mut String, platform: &PlatformDataInner, name: &str, lookup: &str) {
    let constructors = platform.get_constructors(lookup);
    if constructors.is_empty() {
        return;
    }
    let _ = writeln!(out, "## Конструкторы ({})\n", constructors.len());
    let many = constructors.len() > 1;
    for ctor in &constructors {
        if many {
            let _ = writeln!(out, "### {}\n", constructor_name(ctor));
        }
        format_constructor(out, platform, name, ctor);
    }
}
