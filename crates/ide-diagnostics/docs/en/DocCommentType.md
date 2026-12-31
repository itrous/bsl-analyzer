# Check type names in doc comments (DocCommentType)

## Description

This diagnostic checks that every declared type name in `Parameters:`, `Returns:`,
nested `* Field - Type` items, map entries, and collection element types (`Array of Type`)
resolves to a known built-in type, platform type, defined type, or configuration metadata
object.

The rule is opt-in (`activated_by_default = false`). When platform help or configuration
metadata is unavailable, external types are treated as `Incomplete` rather than producing
false positives.

## Examples

Incorrect:

```bsl
// Parameters:
//  Data - ValuList - typo in platform type name.
//  Item - CatalogRef.MissingCatalog - absent from configuration.
Procedure Process(Data, Item)
EndProcedure
```

Correct:

```bsl
// Parameters:
//  Data - ValueList - valid platform type.
//  Item - CatalogRef.Products - existing metadata object.
Procedure Process(Data, Item)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
