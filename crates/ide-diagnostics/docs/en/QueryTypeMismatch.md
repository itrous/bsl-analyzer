# Type mismatch in query expression (QueryTypeMismatch)

## Description

This diagnostic checks expression type compatibility in SDBL queries when operand types are known (from literals, `CAST`, temporary table schemas, or configuration metadata):

- incompatible operand types in comparisons (`=`, `<>`, `<`, `<=`, `>`, `>=`) and `BETWEEN`;
- non-string operand in `LIKE`;
- non-boolean expression in boolean conditions (`WHERE`, `HAVING`, `JOIN ON`, searched `CASE WHEN`, `AND`, `OR`, `NOT`);
- non-numeric argument in `SUM` and `AVG`.

Unknown types (e.g. query parameters or unresolved fields) and compatible composite types stay silent.

## Examples

Numeric left-hand side of `LIKE`:
```sdbl
SELECT TOP 1 Items.Ref AS Item
FROM Catalog.Items AS Items
WHERE 1 LIKE "A%"
```

Numeric field in `WHERE`:
```sdbl
SELECT 1 AS Code, 2 AS Amount INTO TT;
SELECT T.Code AS Code FROM TT AS T WHERE T.Amount
```

## Sources

* [1C:Enterprise query language: expressions and operators](https://its.1c.ru/db/v8std)
