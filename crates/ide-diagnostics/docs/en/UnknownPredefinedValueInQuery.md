# Unknown predefined value in the query (UnknownPredefinedValueInQuery)

## Description

This diagnostic reports a `VALUE(...)` call that names an enumeration value or a predefined item the object does not have. The platform rejects such a query with "Неверные параметры".

The check speaks only when the object is found in the configuration and its value list is known exactly: an enumeration that lists no values, or a catalog whose predefined data was not read, stays silent. A name that is completed when the text is built, `VALUE(Catalog.Items.Name%1)`, stays silent as well. `EmptyRef` is always accepted.

## Examples

```sdbl
SELECT
    Items.Ref AS Ref
FROM
    Catalog.Items AS Items
WHERE
    Items.ItemType = VALUE(Enum.ItemTypes.NoSuchValue)
```

## Sources

* [1C:Enterprise query language: VALUE](https://its.1c.ru/db/v8std)
