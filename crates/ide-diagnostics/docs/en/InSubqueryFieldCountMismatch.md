# Subquery column count mismatch in IN predicate (InSubqueryFieldCountMismatch)

## Description

This diagnostic verifies that the number of operands on the left-hand side of `IN` / `В` matches the number of columns returned by the subquery `IN (SELECT ...)`. The platform rejects mismatched queries.

A single operand (`T.Code IN (...)`) requires a single-column subquery; a tuple (`(T.Code, T.Amount) IN (...)`) requires as many columns as tuple elements. When `*` is used over a source whose exact column count cannot be proven, the check stays silent to avoid false positives.

## Examples

One expression on the left, two columns in the subquery:
```sdbl
SELECT
	T.Code AS Code
FROM
	TT AS T
WHERE
	T.Code IN (SELECT Rows.Code AS Code, Rows.Amount AS Amount FROM TT AS Rows)
```

## Sources

* [1C:Enterprise query language: IN predicate](https://its.1c.ru/db/v8std)
