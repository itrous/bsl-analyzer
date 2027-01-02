# Query grouping or aggregate placement error (QueryGroupingError)

## Description

This diagnostic detects invalid aggregate placement and grouping errors in SDBL queries:

- aggregate functions (`SUM`, `AVG`, `MIN`, `MAX`, `COUNT`) inside `WHERE` or `JOIN ON` clauses (use `HAVING` instead);
- non-aggregated fields in `SELECT` or `HAVING` that are missing from `GROUP BY` when the query groups or aggregates rows.

## Examples

Aggregate inside `WHERE`:
```sdbl
SELECT T.Code AS Code, SUM(T.Amount) AS Total
FROM TT AS T
WHERE SUM(T.Amount) > 0
GROUP BY T.Code
```

Field outside `GROUP BY`:
```sdbl
SELECT T.Code AS Code, SUM(T.Amount) AS Total
FROM TT AS T
```

## Sources

* [1C:Enterprise query language: GROUP BY and HAVING](https://its.1c.ru/db/v8std)
