# Temporary table created without an index (QueryTempTableWithoutIndex)

## Description

An opt-in performance diagnostic that reports `SELECT ... INTO` statements creating a
temporary table without an `INDEX BY` clause.

Omitting an index on a temporary table that is later joined or filtered forces full table
scans. When `TOP N` is present and `N < maxTop`, the diagnostic stays silent.

Disabled by default.

## Parameters

- `maxTop` (non-negative integer, default `1000`): threshold for `TOP N`; values strictly
  below `maxTop` do not require an index, while `TOP >= maxTop` or no `TOP` is reported
  (a non-literal `TOP &Param` has an unknown runtime limit and stays silent).
- `excludeTableNamePattern` (regex string, default `""`): case-insensitive pattern of
  temporary table names to exclude.

## Examples

Incorrect:

```bsl
SELECT
    T.Code AS Code
INTO TempData
FROM
    Catalog.Items AS T
```

Correct:

```bsl
SELECT
    T.Code AS Code
INTO TempData
FROM
    Catalog.Items AS T
INDEX BY
    Code
```
