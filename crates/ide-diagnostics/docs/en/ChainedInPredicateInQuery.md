# IN (...) to the left of another query predicate (ChainedInPredicateInQuery)

## Description

This diagnostic reports a query predicate that has an `IN (...)` condition on its left. The platform accepts such a text when it parses the query, but `Query.Execute()` ends with "SDBL error" («Ошибка SDBL»). Parentheses around the left condition do not help.

Two cases are checked:

* `IN (...)`, `NOT IN (...)` or `IN HIERARCHY (...)` with an `IN (...)` on its left: directly, in parentheses or inside `IN (...) = TRUE` (`TRUE = IN (...)`);
* `BETWEEN` or `NOT BETWEEN` with an `IN (...)` on its left: directly or in parentheses.

The platform executes `NOT IN (...)`, `(NOT (... IN (...)))`, `IN (...) = FALSE` and `IN HIERARCHY (...)` on the left, so they are not reported.

## Examples

Incorrect:

```sdbl
SELECT
	Goods.Ref AS Ref
FROM
	Catalog.Goods AS Goods
WHERE
	Goods.Kind IN (&Kinds) IN (TRUE)
```

Correct:

```sdbl
SELECT
	Goods.Ref AS Ref
FROM
	Catalog.Goods AS Goods
WHERE
	Goods.Kind IN (&Kinds)
```

To compare the result of the condition with a value, use `=`:

```sdbl
WHERE
	Goods.Kind IN (&Kinds) = &Matches
```

## Sources

* [Measured on platform 8.3: issue #1230](https://github.com/itrous/bsl-analyzer/issues/1230)
