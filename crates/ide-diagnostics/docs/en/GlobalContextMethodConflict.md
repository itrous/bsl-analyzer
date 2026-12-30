# Method name is taken by the platform (GlobalContextMethodConflict)

The platform does not compile a module that declares a method whose name is already taken in the context of that module. This diagnostic checks declarations against the current platform catalog and points at the method name.

Russian and English names are compared without regard to case:

- in a form module, the names of platform global functions;
- in a managed form module, the methods of the form itself (`Open`, `Close`, `CheckFilling`);
- in object, manager, record set and constant value manager modules, the methods of the corresponding type (`Write`, `CreateItem`, `Unload`).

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

- The form method is declared with `&AtServerNoContext` or `&AtClientAtServerNoContext`: it has no form context.
- The form method of the platform is not available where the declaration is compiled: `FormAttributeToValue`, for example, exists only on the server and does not affect a method with `&AtClient`.
- Common modules, command modules and application modules: a matching name does not by itself prohibit the declaration.
