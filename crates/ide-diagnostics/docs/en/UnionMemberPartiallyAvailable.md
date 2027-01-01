# Member not available in all union variants (UnionMemberPartiallyAvailable)

## Description

An opt-in diagnostic that flags method calls and field accesses on a union of two or more
known closed types when the member exists in only some variants and is proven absent in
others.

The rule is opt-in (`activated_by_default = false`).

Behavior:
- Leaves permissive member lookup and completion unchanged.
- Respects flow-sensitive narrowing guards (`TypeOf(...) = Type(...)`,
  `TypeOf(...) <> Type(...)`, early returns) and execution environments.
- Stays silent if any variant is `Unknown`, `Any`, a COM object, an open structure, or an
  unread module.
- Does not duplicate `UnresolvedMethodCall` / `UnresolvedField` when a member is missing
  from all variants.

## Examples

Incorrect:

```bsl
// Parameters:
//  Value - Array, Structure
Procedure Process(Value)
    Value.Property("Key");
EndProcedure
```

Correct:

```bsl
// Parameters:
//  Value - Array, Structure
Procedure Process(Value)
    If TypeOf(Value) = Type("Structure") Then
        Value.Property("Key");
    EndIf;
EndProcedure
```
