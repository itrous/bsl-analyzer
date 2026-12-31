# Missing field, parameter, or return type in doc comment (DocCommentFieldType)

## Description

This diagnostic checks that parameters, nested structure fields (`* Field - Type`), map
keys, and function return sections in BSLDoc comments declare a type rather than omitting
the type section or providing prose only.

The rule is opt-in (`activated_by_default = false`) and is independent of
`MissingParameterDescription.allowShortDescriptionParameters`. Resolving declared type
names is handled separately by `DocCommentType`.

## Examples

Incorrect:

```bsl
// Parameters:
//  Data - Structure:
//   * Code
//   * Title - free text without type
//
// Returns:
//  result description without type
Function Process(Data)
    Return Undefined;
EndFunction
```

Correct:

```bsl
// Parameters:
//  Data - Structure:
//   * Code - Number - record code.
//   * Title - String - title.
//
// Returns:
//  Boolean - success flag.
Function Process(Data)
    Return True;
EndFunction
```

## Parameters

- `checkReturnSection` (`bool`, default `true`) — check that function `Returns:` sections
  declare a type.
- `checkAnnotationInModuleDescription` (`bool`, default `false`) — check that module-level
  variable (`Var`) doc comments declare a type.

## Sources

- Source: [1C standard: Procedure and function descriptions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
