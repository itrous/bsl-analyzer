# FOR UPDATE under managed locks (QueryForUpdateUnderManagedLocks)

## Description

The `FOR UPDATE` (`ДЛЯ ИЗМЕНЕНИЯ`) clause works only when data locks are controlled automatically.
Under managed control it locks nothing, so two sessions read the same balance. Set a lock with the
`DataLock` object before the query runs instead.

The rule reports only when the data lock control mode of the configuration is "Managed". In the
"Automatic and managed" mode it stays silent: there `FOR UPDATE` follows the mode of the active
transaction (`BeginTransaction(<Mode>)` or the implicit transaction of an object being written),
which the text of the query does not show. In the "Automatic" mode, and when the mode is unknown,
nothing is reported either.

A module of an extension is judged by the mode of the main configuration. Queries locking only
`ExternalDataSource` tables are skipped because an external data source has its own data lock
control mode.

Only 1C query text is checked. A string not proven to be a query text (such as SQL for an
external data source), and a clause that the module replaces with `StrReplace` or `StrTemplate`,
are not checked.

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
