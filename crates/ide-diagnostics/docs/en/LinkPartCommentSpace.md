# Missing space after link marker in doc comment (LinkPartCommentSpace)

## Description

This diagnostic checks that a space or tab separates the `См.` link marker from a
recognizable reference target (`См. Схемы.Создать`, not `См.Схемы.Создать`).

The rule is opt-in (`activated_by_default = false`). `Examples:` and `Call options:`
sections are excluded.

## Examples

Incorrect:

```bsl
// См.Schemas.Create
Procedure Process()
EndProcedure
```

Correct:

```bsl
// См. Schemas.Create
Procedure Process()
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
