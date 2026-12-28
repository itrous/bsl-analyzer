# FOR UPDATE under managed locks (QueryForUpdateUnderManagedLocks)

## Description

The `FOR UPDATE` (`ДЛЯ ИЗМЕНЕНИЯ`) clause works only when data locks are controlled automatically.
Under managed control it locks nothing, so two sessions read the same balance. Set a lock with the
`DataLock` object before the query runs instead.

The mode comes from the metadata:

- the configuration is "Managed": every `FOR UPDATE` is reported;
- the configuration is "Automatic and managed": the mode of the table named after `FOR UPDATE`
  decides. When no table is named, every table of the query has to be in the managed mode;
- the configuration is "Automatic", or its mode is unknown: nothing is reported.

A module of an extension is judged by the mode of the main configuration.

## Examples

Incorrect:

```bsl
Query.Text =
"SELECT
|    Balance.QuantityBalance AS Quantity
|FROM
|    AccumulationRegister.Batches.Balance(&Moment, Product = &Product) AS Balance
|FOR UPDATE
|    AccumulationRegister.Batches.Balance";
```

Correct:

```bsl
Lock = New DataLock;
LockItem = Lock.Add("AccumulationRegister.Batches");
LockItem.SetValue("Product", Product);
Lock.Lock();

Query.Text =
"SELECT
|    Balance.QuantityBalance AS Quantity
|FROM
|    AccumulationRegister.Batches.Balance(&Moment, Product = &Product) AS Balance";
```

## Sources

- [#std460: Using the managed lock mode](https://its.1c.ru/db/v8std#content:460:hdoc)
- [v8std.ru: #std460](https://v8std.ru/std/460/)
