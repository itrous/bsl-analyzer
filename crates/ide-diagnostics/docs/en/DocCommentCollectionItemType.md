# Missing collection element type in doc comment (DocCommentCollectionItemType)

## Description

This diagnostic checks that collection types in BSLDoc comments specify their element
type (`Array of String`, `Map of KeyAndValue`, etc.) or reference a resolvable `See`
link describing the type.

The rule is opt-in (`activated_by_default = false`). By default it checks `Array`,
`FixedArray`, `Map`, `FixedMap`, `ValueList`, `FixedCollection`, and their Russian
equivalents. `ValueTable` and `ValueTree` are not included by default; the list can be
customized via `collectionTypes`.

## Examples

Incorrect:

```bsl
// Parameters:
//  Items - Array - list of values.
Procedure Process(Items)
EndProcedure
```

Correct:

```bsl
// Parameters:
//  Items - Array of String - list of values.
Procedure Process(Items)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
