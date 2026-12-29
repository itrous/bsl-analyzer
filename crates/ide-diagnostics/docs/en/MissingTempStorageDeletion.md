# Missing temporary storage data deletion after using (MissingTempStorageDeletion)

## Description

This diagnostic checks `GetFromTempStorage()` / `ПолучитьИзВременногоХранилища()` calls that do not have a matching later `DeleteFromTempStorage()` / `УдалитьИзВременногоХранилища()` call in the same method or module-level body.

The current implementation is narrower than the full lifecycle guidance around temporary storage. It works as a local structural check:

- it finds every read from temporary storage;
- it looks for a later delete call in the same body;
- it compares the first call argument structurally, not by raw text.

That structural comparison allows cases such as `Result.AddressResult` to match correctly.

For that reason the rule covers cases such as `Result.ResultAddress` well, but does not prove the whole life cycle of the temporary storage outside the method.

The address is followed along every execution path together with its copies. No deletion is required when on that path the address:

- is deleted, also through a copy;
- is returned with `Return`;
- is held by an attribute of the form or the object, a module variable or a field of these when the method ends;
- was read from a field of a `DataCompositionDetailsProcessDescription` object;
- did not pass an `IsTempStorageURL(Address)` or `ValueIsFilled(Address)` check.

Once an attribute gets another address, the previous one has to be deleted, because nobody holds it any more. A store or a deletion made in one branch only does not remove the finding.

An address from the form parameters (`Parameters.SchemaAddress`) is treated as passed in, like a method parameter: after reading, delete it or store it in an attribute.

A change of the address inside a called method is not taken into account.

## Examples

### Correct

```bsl
Procedure LoadData(Address)
    Data = GetFromTempStorage(Address);
    ProcessData(Data);
    DeleteFromTempStorage(Address);
EndProcedure
```

### Incorrect

```bsl
Procedure LoadData(Address)
    Data = GetFromTempStorage(Address);
    ProcessData(Data);
EndProcedure
```

## Sources

- [Long-term operations on the server, part 3.1 - Standard 1C (RU)](https://its.1c.ru/db/v8std#content:642:hdoc)
- [Minimizing the number of server calls, part 7.3 - Standard 1C (RU)](https://its.1c.ru/db/v8std#content:487:hdoc)
- [Temporary Storage Engine - Developer's Guide (RU)](https://its.1c.ru/db/v8319doc#bookmark:dev:TI000000810)
- [v8std.ru: MissingTempStorageDeletion (RU)](https://v8std.ru/diagnostics/bslls/MissingTempStorageDeletion/)
