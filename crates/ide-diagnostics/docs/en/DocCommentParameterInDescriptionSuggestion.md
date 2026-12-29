# Parameter description placed in root description (DocCommentParameterInDescriptionSuggestion)

## Description

This diagnostic reports lines on the second or subsequent line of the root method
description that start with an actual formal parameter name followed by a dash
(`ParamName - ...`) when no `Parameters:` section is present.

The rule is opt-in (`activated_by_default = false`). The first description line,
unknown names, and comments that already contain a `Parameters:` section are excluded.

## Examples

Incorrect:

```bsl
// Processes a record.
//  Code - Number - Record code.
Procedure Process(Code)
EndProcedure
```

Correct:

```bsl
// Processes a record.
//
// Parameters:
//  Code - Number - Record code.
Procedure Process(Code)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
