# Form command modifies data with ModifiesSavedData disabled (FormCommandModifiesData)

## Description

When a managed form command handler modifies data of the form's main attribute (e.g. `Object.Comment = ...` or mutating a tabular section `Object.Items.Add()`), the command must have `ModifiesSavedData` enabled. Otherwise the platform does not mark the form as modified or enforce edit rights before executing the command.

## Examples

### Wrong

```bsl
// Command "FillNote" has ModifiesSavedData = false
&AtClient
Procedure FillNote(Command)
    Object.Comment = "Checked";
EndProcedure
```

### Correct

Enable `ModifiesSavedData = true` on the form command.
