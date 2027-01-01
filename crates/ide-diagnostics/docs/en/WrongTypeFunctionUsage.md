# Incorrect usage of platform method "Type()" (WrongTypeFunctionUsage)

## Description

This diagnostic reports calls to the global platform function `Type(arg)` / `Тип(аргумент)`
when the argument is proven not to be a `String` — a common mistake where `TypeOf(arg)` /
`ТипЗнч(аргумент)` was intended.

The rule is enabled by default (`activated_by_default = true`).

Behavior:
- String literals and `String` expressions (`Type("String")`, `Type(TypeName)`) pass.
- `Unknown`/`Any` arguments, unions overlapping `String`, open user-function results, and
  user-defined functions named `Type` / `Тип` do not trigger false positives.
- Generic `TypeMismatch` does not fire on `Type(...)` because general platform coercion permits
  values to coerce to `String`; disabling `WrongTypeFunctionUsage` silences the check completely.

## Examples

Incorrect:

```bsl
T = Type(RefObject);
```

Correct:

```bsl
T = TypeOf(RefObject);
StringType = Type("String");
```
