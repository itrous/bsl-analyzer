# Use hyphen-minus instead of dash in doc comment (DocCommentUseMinus)

## Description

This diagnostic checks that ASCII hyphen-minus (`-`) is used instead of Unicode dash
characters (`—`, `–`, `−`, etc.) in parameter, field, and type descriptions of BSLDoc
comments.

The rule is opt-in (`activated_by_default = false`). It inspects separators and the
first text part of a parameter, field, or type description up to the first non-text part
(such as a `See` / `См.` link). The root method description and `Examples:` /
`Call options:` sections are excluded.

## Examples

Incorrect:

```bsl
// Parameters:
//  Data - Structure:
//   * Code — Number - Code.
Procedure Process(Data)
EndProcedure
```

Correct:

```bsl
// Description — an em-dash is allowed in the root description.
//
// Parameters:
//  Data - Structure:
//   * Code - Number - Code.
Procedure Process(Data)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
