# Parameter or local variable shadows form context (FormContextShadowing)

## Description

Detects method parameters and explicit local `Var` (`Перем`) declarations in a managed form module whose names collide with a form attribute or a standard property of the form context (`Parameters`, `Items`, `Commands`, `Title`, etc.).

## Parameters

- `excludedNames` (list of strings, empty by default) — names excluded from the check.

## Examples

### Wrong

```bsl
// Form has attribute Total
&AtClient
Procedure Calculate(Total)
    Message(Total);
EndProcedure
```

### Correct

```bsl
&AtClient
Procedure Calculate(NewTotal)
    Total = NewTotal;
EndProcedure
```
