# Redundant complex type before a link in doc comment (DocCommentComplexTypeWithLink)

## Description

This diagnostic reports a parameter, field, or return slot that declares a single
complex type without own nested fields or element type together with a single
resolvable `See` / `См.` link (`Data - Structure - see Schemas.Create`). Write the
direct link instead (`Data - see Schemas.Create`).

The rule is opt-in (`activated_by_default = false`). Unresolved targets and incomplete
workspaces do not trigger this diagnostic. The list of complex types is configurable via
`complexTypes`.

## Examples

Incorrect:

```bsl
// Parameters:
//  Data - Structure - see Schemas.Create
Procedure Process(Data)
EndProcedure
```

Correct:

```bsl
// Parameters:
//  Data - see Schemas.Create
Procedure Process(Data)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
