# Using the IsInRole method (UsingIsInRole)

## Description

An opt-in diagnostic (`activated_by_default = false`) that reports calls to the
global `IsInRole` (`РольДоступна`) method except for roles explicitly listed in
the `exceptionRoles` parameter.

Unlike `IsInRoleMethod` (which checks for a missing `PrivilegedMode()` guard),
this rule enforces a stricter policy of avoiding `IsInRole` altogether in favor
of checking explicit permissions with `AccessRight` (`ПравоДоступа`).

When the role name is computed dynamically, the diagnostic still recommends
using `AccessRight` without claiming that the role does not exist.

## Examples

Incorrect:

```bsl
Procedure Test()
    Allowed = IsInRole("Operator");
EndProcedure
```

Correct:

```bsl
Procedure Test()
    Allowed = AccessRight("Read", Metadata.Catalogs.Products);
EndProcedure
```

Or when the role is explicitly allowlisted in configuration:

```toml
[diagnostics.parameters.UsingIsInRole]
exceptionRoles = ["Operator"]
```

## Sources

- Source: [1C standard: Access rights checking (#std737)](https://its.1c.ru/db/v8std#content:737:hdoc)
