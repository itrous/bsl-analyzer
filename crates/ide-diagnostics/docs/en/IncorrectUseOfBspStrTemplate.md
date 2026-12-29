# Incorrect use of BSP string template function (IncorrectUseOfBspStrTemplate)

## Description

An opt-in diagnostic (`activated_by_default = false`) that validates positional
placeholders `%1`–`%9` in BSP string template helper functions. By default it
checks:

- `СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку`
- `StringFunctionsClientServer.SubstituteParametersInString`

The list of checked functions can be customized with `templateFunctions`
(qualified `Module.Method` names or unqualified local wrapper names). The
built-in `StrTemplate` (`СтрШаблон`) function is handled separately by
`IncorrectUseOfStrTemplate` and is never duplicated by this rule.

Under the classic BSP contract:

- only positional placeholders `%1`–`%9` (up to 9 arguments) are supported;
- `%%` escapes a literal `%` character;
- `%(1)` parenthesized syntax from `StrTemplate` as well as `%0` and `%10+` are
  rejected;
- missing arguments, extra arguments, and skipped placeholder numbers are
  reported.

String literals, multilingual `NStr` (`НСтр`) branches, and local variables
with a statically unique template value are checked; dynamic unknown templates
are ignored.

## Examples

Incorrect:

```bsl
Text = StringFunctionsClientServer.SubstituteParametersInString("Order %2", 17);
```

Correct:

```bsl
Text = StringFunctionsClientServer.SubstituteParametersInString("Order %1", 17);
```

## Sources

- [1C-Company/ssl-support#86](https://github.com/1C-Company/ssl-support/issues/86)
