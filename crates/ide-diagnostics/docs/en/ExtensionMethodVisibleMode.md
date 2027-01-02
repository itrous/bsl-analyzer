# Extension method execution context mismatch (ExtensionMethodVisibleMode)

## Description

The set of execution environments in which an extension interceptor or override (`&Instead`, `&Before`, `&After`, `&ChangeAndValidate`) compiles must be a subset of the intercepted base method's execution environments. Compiling the interceptor in an environment where the base method does not exist breaks extension applicability.

## Examples

### Wrong

```bsl
// Base method is only compiled on Server (#If Server Then ... #EndIf)
&Instead("Calculate")
Procedure Ext_Calculate()
    ProceedWithCall();
EndProcedure
```

### Correct

```bsl
#If Server Then
&Instead("Calculate")
Procedure Ext_Calculate()
    ProceedWithCall();
EndProcedure
#EndIf
```
