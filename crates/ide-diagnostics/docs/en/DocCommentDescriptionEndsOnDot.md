# Multiline description in doc comment does not end with a dot (DocCommentDescriptionEndsOnDot)

## Description

This diagnostic checks that multiline descriptions in BSLDoc comments (method purpose,
parameter, field, and return descriptions) do not end on a bare word without a trailing
dot or punctuation mark.

The rule is opt-in (`activated_by_default = false`). Single-line descriptions and
`Examples:` / `Call options:` sections are excluded.

The `requireTrailingEmptyLine` parameter (default `false`) additionally checks for an
empty `//` separator line between a multiline documentation comment and the method
declaration.

## Examples

Incorrect:

```bsl
// Processes records
// without a trailing dot
Procedure Process()
EndProcedure
```

Correct:

```bsl
// Processes records
// with a trailing dot.
Procedure Process()
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
