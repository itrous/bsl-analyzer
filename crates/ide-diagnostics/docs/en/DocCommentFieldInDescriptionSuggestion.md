# Field description placed inside free-text description (DocCommentFieldInDescriptionSuggestion)

## Description

This diagnostic reports `* FieldName - Type` lines that landed in the root method
description or as orphan lines inside `Parameters:` / `Returns:` instead of being
parsed as nested fields of a type definition (such as `Structure:`).

The rule is opt-in (`activated_by_default = false`). Ordinary bulleted prose lists
before a `Parameters:` section are not reported.

## Examples

Incorrect:

```bsl
// Method description.
//  * Code - Number - Record code.
Procedure Process()
EndProcedure
```

Correct:

```bsl
// Method description.
//
// Parameters:
//  Data - Structure:
//   * Code - Number - Record code.
Procedure Process(Data)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
