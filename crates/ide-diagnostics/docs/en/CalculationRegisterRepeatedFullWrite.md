# Calculated records of a calculation register written again without WriteOnly (CalculationRegisterRepeatedFullWrite)

## Description

Writing a record set of a calculation register with an action period fills the main table and the
table of the actual action period. A typical calculation has three steps: write the records, read
the schedule or the base, assign the resources and write the set again. The second write changes the
resources only, so there is no need to calculate the actual action period again. The second
parameter of the `Write` method set to `True`, or the third one set to `False`, avoids it.

The diagnostic reports a write when all of the following holds:

- the module is the object module of a document, and the set comes from its `RegisterRecords`;
- the calculation register has an action period;
- the set is already written in full on every path to this write;
- a resource was assigned after that write;
- nothing else in the set was changed.

The set is followed through variables, parameters and methods of the same module. The diagnostic is
silent when records were added or deleted after the first write, when a period, a calculation type
or a dimension was changed, when the set was passed to another module, and when the parameters of
`Write` are not constants. A shared write called from several methods is reported only if it is
redundant at every call.

## Examples

Incorrect:

```bsl
Procedure Posting(Cancel, PostingMode)
    FillRecords();
    RegisterRecords.Accruals.Write();
    Calculate();
    RegisterRecords.Accruals.Write();
EndProcedure

Procedure Calculate()
    For Each Record In RegisterRecords.Accruals Do
        Record.Result = RecordResult(Record.LineNumber);
    EndDo;
EndProcedure
```

Correct:

```bsl
Procedure Posting(Cancel, PostingMode)
    FillRecords();
    RegisterRecords.Accruals.Write();
    Calculate();
    RegisterRecords.Accruals.Write(, True);
EndProcedure
```

## Sources

- Syntax assistant: `CalculationRegisterRecordSet.<Calculation register name>.Write`.
- [Frequent mistakes of the "1C:Specialist" platform exam](https://static.1c.ru/rus/partners/training/files/ATT83PL.rtf),
  the section on complex periodic calculations. There is no separate development standard.
