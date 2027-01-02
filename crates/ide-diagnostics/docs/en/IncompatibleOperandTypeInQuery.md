# Operand type not allowed in a query (IncompatibleOperandTypeInQuery)

## Description

The `LIKE` (`ПОДОБНО`) operator matches a string against a string pattern. If the value on the left or the pattern can never be a string, the platform rejects the query with «Неверные параметры "ПОДОБНО"».

The diagnostic reports an operand whose type is known and has no string in it: a number, a date, a boolean, a reference, a UUID, a value storage. Constants, fields of configuration tables, `CAST` and aggregate functions are considered.

Nothing is reported when the type cannot be established (a query parameter, `CASE`, a computed column of a temporary table) or when a composite type includes a string.

Comparison of unlimited-length strings is checked by `UnlimitedLengthStringUsageInQuery`.

## Examples

Diagnostic:
```sdbl
SELECT
	Goods.Ref AS Item
FROM
	Catalog.Goods AS Goods
WHERE
	1 LIKE "A%"
```

Correct:
```sdbl
SELECT
	Goods.Ref AS Item
FROM
	Catalog.Goods AS Goods
WHERE
	Goods.Description LIKE "A%"
```

## Sources

* [ITS: query language (RU)](https://its.1c.ru/db/pubqlang)
