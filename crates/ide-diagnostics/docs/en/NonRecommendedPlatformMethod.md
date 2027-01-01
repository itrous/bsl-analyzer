# Use of non-recommended global platform method (NonRecommendedPlatformMethod)

## Description

An opt-in policy rule for flagging a configurable list of non-recommended global platform
methods (configured via `nonRecommendedMethods`).

The rule is opt-in (`activated_by_default = false`) and reports nothing when the list is
empty.

Behavior:
- Reports only bare calls proven to resolve to a global platform method; local
  procedures, module methods, and object methods (`Obj.Method()`) are ignored.
- Supports both Russian and English spellings case-insensitively: listing `"GetFile"`
  matches both `GetFile(...)` and `ПолучитьФайл(...)`.
- Does not duplicate active specialized diagnostics (`DeprecatedPlatformApi`,
  `GetFormMethod`) on the same call site.

## Examples

With `nonRecommendedMethods = ["GetFile"]`:

Incorrect:

```bsl
GetFile("http://example.com/data.xml");
```

Correct:

```bsl
// Use a project-approved wrapper instead of the direct global call
FileSystemClient.GetFile("http://example.com/data.xml");
```

## Parameters

- `nonRecommendedMethods` (`list<string>`, default `[]`) — list of non-recommended global
  platform method names (Russian or English).
