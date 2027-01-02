# Direct invocation of a form event handler (InvocationFormEventHandler)

## Description

Opt-in check that detects direct programmatic calls to a procedure bound as a managed form event handler in `Form.xml` / `Form.form`. Extract shared logic into a dedicated helper procedure instead of invoking the event handler directly.

## Examples

### Wrong

```bsl
&AtClient
Procedure Command1(Command)
    OnOpen(Undefined);
EndProcedure
```

### Correct

```bsl
&AtClient
Procedure Command1(Command)
    PrepareForm();
EndProcedure
```
