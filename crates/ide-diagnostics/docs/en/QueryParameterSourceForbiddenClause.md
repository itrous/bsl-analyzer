# Forbidden clause when putting an external source into a temporary table (QueryParameterSourceForbiddenClause)

## Description

This diagnostic reports `GROUP BY`, `HAVING`, and `FOR UPDATE` clauses in a query that
creates a temporary table (`INTO`) from an external parameter source (`FROM &Parameter`).

The 1C:Enterprise platform rejects `GROUP BY`, `HAVING`, and `FOR UPDATE` in a query that
loads an external source into a temporary table at run time.

Load the external source into a temporary table in one batch statement without those
clauses, and group or filter the temporary table in a subsequent statement of the batch.

## Examples

Incorrect:

```bsl
SELECT
    Items.Product AS Product,
    SUM(Items.Quantity) AS Quantity
INTO TempItems
FROM
    &Items AS Items
GROUP BY
    Items.Product
```

Correct:

```bsl
SELECT
    Items.Product AS Product,
    Items.Quantity AS Quantity
INTO TempItems
FROM
    &Items AS Items
;

SELECT
    Items.Product AS Product,
    SUM(Items.Quantity) AS Quantity
INTO TempTotals
FROM
    TempItems AS Items
GROUP BY
    Items.Product
```
