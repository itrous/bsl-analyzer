# Check "See" links in doc comments (DocCommentRefLink)

## Description

This diagnostic validates formal `See` / `См.` references in method doc comments —
whole-method hyperlinks (`// See Module.Method`), references inside descriptions,
nested fields, return values, and collection item types (`Array of See MissingFunc`).

The rule is opt-in (`activated_by_default = false`).

Behavior:
- URLs (`http://`, `https://`, `ftp://`) and `Examples:` / `Call options:` code sections
  are excluded.
- Incomplete workspaces or unreadable target modules do not trigger false positives.
- `allowSeeInDescription` (default `true`) exempts only single-word prose links inside
  descriptions (e.g. `см. выше`); qualified links (`Module.MissingMethod`) and type-slot
  links are always checked.

## Examples

Incorrect:

```bsl
// See WarehouseAPI.MissingMethod
//
// Parameters:
//  Data - Array of See MissingFunc
Procedure Process(Data)
EndProcedure
```

Correct:

```bsl
// See WarehouseAPI.GetBalances
// Details: see https://example.com
Procedure Process(Data)
EndProcedure
```

## Parameters

- `allowSeeInDescription` (`bool`, default `true`) — allow single-word `см.` / `see`
  references inside free-text descriptions.

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
