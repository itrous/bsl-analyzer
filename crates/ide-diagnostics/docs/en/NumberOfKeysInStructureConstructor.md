# Limit on the number of keys in the structure constructor (NumberOfKeysInStructureConstructor)

## Description

This diagnostic checks the number of keys in the first statically known string
argument of the `Structure` (`Структура`) constructor, regardless of how many
property values are passed.

The rule complements `NumberOfValuesInStructureConstructor` as a separate opt-in
check (`activated_by_default = false`): a long list of keys in the constructor
call is hard to read and maintain even when values are assigned later. Prefer
creating an empty structure and populating it with `Insert`.

Only mutable `Structure` (`Структура`) is checked. `FixedStructure`
(`ФиксированнаяСтруктура`) is excluded because it cannot be populated with
`Insert` after creation. Dynamically computed first arguments are ignored.

By default up to `3` keys are allowed; the limit can be configured with
`maxKeysCount`.

## Examples

Incorrect:

```bsl
Data = New Structure("A, B, C, D");
```

Correct:

```bsl
Data = New Structure;
Data.Insert("A");
Data.Insert("B");
Data.Insert("C");
Data.Insert("D");
```

## Sources

- Source: [1C standard: Using objects of type Structure (#std693)](https://its.1c.ru/db/v8std#content:693:hdoc)
