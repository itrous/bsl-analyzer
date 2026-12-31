# LockForUpdate of a register that does not split its totals (LockForUpdateWithoutTotalsSplitting)

## Description

The `LockForUpdate` (`БлокироватьДляИзменения`) property of a record set is meant for an
accumulation or accounting register that splits its totals. When the "Enable totals splitting"
property of the register is off, the mechanism does not work as expected.

This diagnostic finds `LockForUpdate = True` when the register is known and does not split its
totals. The register comes from:

- `RegisterRecords.<Register>`, `ThisObject.RegisterRecords.<Register>`, and `<DocumentObject>.RegisterRecords.<Register>`;
- the type of the record set (including locals and `For Each … In RegisterRecords` loops), such as `AccumulationRegisters.<Register>.CreateRecordSet()`;
- the record set module itself.

## Examples

The "Batches" accumulation register does not split its totals.

Incorrect:

```bsl
Procedure Posting(Cancel, PostingMode)
    RegisterRecords.Batches.LockForUpdate = True;
    RegisterRecords.Batches.Write = True;
EndProcedure
```

Correct: enable totals splitting of the register, or set the lock explicitly:

```bsl
Procedure Posting(Cancel, PostingMode)
    Lock = New DataLock;
    LockItem = Lock.Add("AccumulationRegister.Batches");
    LockItem.DataSource = Goods;
    LockItem.UseFromDataSource("Product", "Product");
    Lock.Lock();

    RegisterRecords.Batches.Write = True;
EndProcedure
```

## Sources

- [#std664: Totals splitting mode of accumulation registers](https://its.1c.ru/db/v8std#content:664:hdoc)
- [v8std.ru: #std664](https://v8std.ru/std/664/)
- [#std663: Totals splitting mode of accounting registers](https://its.1c.ru/db/v8std#content:663:hdoc)
- [v8std.ru: #std663](https://v8std.ru/std/663/)
