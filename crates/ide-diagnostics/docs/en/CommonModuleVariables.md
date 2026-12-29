# Module-level variables in common modules (CommonModuleVariables)

## Description

This diagnostic reports module-level variable declarations (`Var` / `Перем`)
inside common modules.

Common modules in 1C:Enterprise are intended for stateless libraries of
procedures and functions: module-level variables introduce hidden mutable state
across calls and complicate session reuse. Local variables declared inside
procedures and functions of a common module are allowed and are not reported.

## Examples

Incorrect:

```bsl
// CommonModules/MyCommonModule/Ext/Module.bsl
Var CachedData;

Procedure Initialize()
    CachedData = New Map;
EndProcedure
```

Correct:

```bsl
// CommonModules/MyCommonModule/Ext/Module.bsl
Function GetData() Export
    Var Result;
    Result = New Map;
    Return Result;
EndFunction
```
