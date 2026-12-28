# Empty procedure or function (EmptyMethod)

## Description

A method without a single statement is usually left over from unfinished work or removed code. If the empty body is intended, a comment inside the method should say so.

The diagnostic is off by default: an empty method can be a valid contract, and the project decides whether to allow it.

A body is empty when it holds nothing but semicolons, region directives, and `#If` blocks whose branches are all empty. A body with a `Var` declaration is not empty: `UnusedLocalVariable` reports the unused variable.

Empty methods annotated with `&Before`, `&After`, or `&Around` are checked like any other. A method with `&ChangeAndValidate` is skipped, because its body repeats the method of the base configuration. A method with a parse error is skipped too.

## Parameters

- `allowMethodComments` (boolean, default `true`): do not report an empty method that has a comment in its body. The content of the comment is not judged. The body starts after the header, so the description before the method and comments between parameters do not count. With `false`, a comment does not prevent the report.
- `excludeNames` (string, empty by default): a regular expression for the names of methods that must not be reported. It is matched against the whole name, ignoring case. An invalid expression is not applied, and a warning is written to the log.

```toml
[diagnostics.parameters.EmptyMethod]
allowMethodComments = false
excludeNames = "Attachable_.*|OnOpen"
```

To enable the rule without parameters, set `EmptyMethod = true` in `[diagnostics.parameters]`.

## Examples

Incorrect:

```bsl
Procedure Process()
EndProcedure
```

Correct:

```bsl
Procedure Process()
    SaveResult();
EndProcedure
```

Allowed with `allowMethodComments = true`:

```bsl
Procedure BeforeWrite(Cancel)
    // No checks are needed, the subsystem calls this method.
EndProcedure
```
