# Different number of fields in united queries (UnionFieldCountMismatch)

## Description

This diagnostic reports a part of a `UNION` / `UNION ALL` chain that selects a different number of columns than the first part. The platform rejects such a query with "Разное количество полей в объединяемых запросах".

Columns are counted, not tokens: a part that selects `*` or `Source.*` counts as the columns of that source. The check speaks only when the count of every part is known exactly, so a `*` over a metadata or temporary table, whose expansion the analyzer cannot enumerate, keeps the whole chain silent. Only a derived table (a nested query in parentheses) is counted through `*`. A parameter counts as one column, but when it has no alias and the same method holds the text to replace it (`"&Fields"`), a list of fields may come in its place, so the chain stays silent as well.

Type compatibility of the united columns is not checked.

## Examples

The second part selects one field, the first one two:
```sdbl
SELECT
    Items.Description AS Description,
    Items.DeletionMark AS DeletionMark
FROM
    Catalog.Items AS Items
UNION ALL
SELECT
    Other.Description AS Description
FROM
    Catalog.Items AS Other
```

## Sources

* [1C:Enterprise query language: UNION](https://its.1c.ru/db/v8std)
