# Register totals aggregated from the main table instead of a virtual table (QueryRegisterTotalsFromMainTable)

## Description

This diagnostic reports queries that aggregate (`SUM`, `COUNT`) rows of the main table of
an accumulation or accounting register instead of using a totals virtual table (`Balance`,
`Turnovers`, `BalanceAndTurnovers`, `DrCrTurnovers`).

Totals virtual tables read precomputed totals tables, while aggregating the main table
scans every register record.

It does not fire:

- when a top-level `WHERE` (or `INNER JOIN ... ON`) conjunct restricts `Recorder`;
- when the query projects or groups by main-table-only fields (`Recorder`, `LineNumber`,
  `Active`, or register record attributes) or explicitly filters inactive records (`NOT Active`,
  `Active = FALSE`);
- on virtual register tables, information registers, or calculation registers.

## Examples

Incorrect:

```bsl
SELECT
    T.Item AS Item,
    SUM(T.Quantity) AS Quantity
FROM
    AccumulationRegister.Stock AS T
WHERE
    T.Period BETWEEN &Start AND &End
GROUP BY
    T.Item
```

Correct:

```bsl
SELECT
    T.Item AS Item,
    T.QuantityTurnover AS Quantity
FROM
    AccumulationRegister.Stock.Turnovers(&Start, &End) AS T
```
