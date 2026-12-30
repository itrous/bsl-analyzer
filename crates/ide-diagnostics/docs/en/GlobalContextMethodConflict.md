# Method name is taken by the platform (GlobalContextMethodConflict)

The platform does not compile a module that declares a method whose name is already taken in the context of that module. This diagnostic checks declarations against the current platform catalog and points at the method name.

Russian and English names are compared without regard to case:

- in a form module, the names of platform global functions;
- in a managed form module, the methods of the form itself (`Open`, `Close`, `CheckFilling`), excluding form extension methods;
- in object, manager, register record set and constant value manager modules, the methods of the corresponding type (`Write`, `CreateItem`, `Unload`).

## Examples

```bsl
// Managed form module
&AtClient
Procedure Open(Command)
EndProcedure
```

```bsl
// Catalog object module
Procedure Write()
EndProcedure
```

Rename the method, for example to `OpenDocument`.

## When nothing is reported

- A match against an own method of the form under `&AtServerNoContext` or `&AtClientAtServerNoContext`: the method has no form context (conflicts with platform global functions are still reported under these directives).
- The built-in method is not available in the environments where the declaration is compiled (taking compilation directives and `#If` preprocessor regions into account): `FormAttributeToValue`, for example, exists only on the server and does not affect `&AtClient`, while `BeginEditingItem` exists only on the mobile client.
- Common modules, command modules and application modules: a matching name does not by itself prohibit the declaration.
