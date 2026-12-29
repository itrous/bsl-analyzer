# Invalid or duplicate field name in doc comment (DocCommentFieldName)

## Description

This diagnostic validates nested field names (`* Field - Type`) in BSLDoc comments:

- the field name must be a valid BSL identifier;
- sibling fields at the same nesting level must not have duplicate names
  (case-insensitive);
- `KeyAndValue` (`КлючИЗначение`) containers, including `Map of KeyAndValue:`, may
  declare only `Key` and `Value` (`Ключ` and `Значение`) fields.

The rule is opt-in (`activated_by_default = false`).

## Examples

Incorrect:

```bsl
// Parameters:
//  Data - Structure:
//   * 1Code - Number - Invalid name.
//   * Code - Number - Code.
//   * code - Number - Duplicate.
Procedure Process(Data)
EndProcedure
```

Correct:

```bsl
// Parameters:
//  Data - Structure:
//   * Code - Number - Code.
//   * Name - String - Name.
Procedure Process(Data)
EndProcedure
```

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
