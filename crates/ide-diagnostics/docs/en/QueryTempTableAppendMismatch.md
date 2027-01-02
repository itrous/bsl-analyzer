# Temporary table append mismatch (QueryTempTableAppendMismatch)

## Description

This diagnostic validates the `ADD <TT>` / `ДОБАВИТЬ <ВТ>` temporary table append clause:

- compatibility mode availability (supported starting with 1C:Enterprise `8.3.25`);
- completeness of the target temporary table's column set (missing or unknown columns);
- type compatibility between appended expressions and target temporary table columns.

## Examples

Missing `Amount` column:
```sdbl
SELECT 1 AS Code, 2 AS Amount INTO TT;
SELECT 3 AS Code ADD TT
```

Incompatible type for `Code`:
```sdbl
SELECT 1 AS Code, 2 AS Amount INTO TT;
SELECT "three" AS Code, 4 AS Amount ADD TT
```

## Sources

* [1C:Enterprise query language: ADD to temporary table (8.3.25)](https://its.1c.ru/db/v8std)
