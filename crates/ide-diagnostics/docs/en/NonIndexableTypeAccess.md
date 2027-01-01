# Index access on a non-indexable type (NonIndexableTypeAccess)

## Description

This diagnostic reports `[...]` index operations (both reads and writes) whose receiver
is proven to have a non-indexable type in 1C:Enterprise (`Number`, `String`, `Date`,
`Boolean`, `Null`, `Undefined`, `UUID`, metadata references, common modules, and other
scalar platform types).

The rule is enabled by default (`activated_by_default = true`).

Behavior:
- `Unknown`, `Any`, COM objects, and platform types not proven to be non-indexable stay
  silent.
- Mixed unions (such as `Number | Array`) do not emit a strict error; a finding is
  reported only when every reachable branch is proven non-indexable.
- Nested index expressions (`Num[0][1]`) do not emit cascading duplicates.

## Examples

Incorrect:

```bsl
OrderCount = 12;
Value = OrderCount[0];
```

Correct:

```bsl
Codes = New Array;
Codes.Add(12);
Value = Codes[0];
```
