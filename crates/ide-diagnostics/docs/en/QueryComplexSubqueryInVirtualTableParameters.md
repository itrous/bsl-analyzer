# Complex subquery in virtual table parameters (QueryComplexSubqueryInVirtualTableParameters)

## Description

An opt-in performance diagnostic that reports complex subqueries inside virtual-table
parameter conditions:

- explicit table joins (`JOIN`);
- tabular-section sources (when metadata is available);
- reference field dereferencing through a dot causing an implicit join (when metadata is
  available).

A plain subquery over a temporary table is accepted. When metadata is unavailable, the
tabular-section and implicit-join checks remain silent so unproven paths are not flagged.

Disabled by default.

## Parameters

- `excludeTableNamePattern` (regex string, default `""`): case-insensitive regex matching
  full virtual-table names to exclude.

## Examples

Incorrect:

```bsl
SELECT
    B.Item AS Item
FROM
    AccumulationRegister.Stock.Balance(,
        Item IN (
            SELECT T.Item
            FROM Document.Order.Items AS T
                INNER JOIN Catalog.Items AS I
                ON T.Item = I.Ref
        )) AS B
```

Correct:

```bsl
SELECT
    B.Item AS Item
FROM
    AccumulationRegister.Stock.Balance(,
        Item IN (
            SELECT T.Item
            FROM TempItems AS T
        )) AS B
```
