# Await in a method without Async (AwaitOutsideAsync)

## Description

The `Await` operator is allowed only in a procedure or function declared `Async`. In an
ordinary method it is an error. The diagnostic points at the word `Await` itself.

`Await` is not a reserved word: a variable or a method may have this name. That is why
`Await(A)`, `Await.Field` and `Await + 1` are not reported, and neither is code the platform
does not compile: `#If` branches of other environments and `#Delete` blocks.

## Examples

### Incorrect

```bsl
&AtClient
Procedure ShowTotal(Command)
    Await DoMessageBoxAsync("Done");
EndProcedure
```

### Correct

```bsl
&AtClient
Async Procedure ShowTotal(Command)
    Await DoMessageBoxAsync("Done");
EndProcedure
```
