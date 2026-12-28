# All public methods must have a description (PublicMethodsDescription)

## Description

This diagnostic reports exported methods that do not have a documentation
comment.

The public rationale comes from the 1C recommendations for describing
procedures and functions. In the current project, the default behavior is
narrower than “all exported methods”: by default the diagnostic checks only
methods in the `ПрограммныйИнтерфейс` / `Public` region. If
`checkAllRegion = true`, it checks exported methods regardless of region.

If `checkEmptyPurpose = true`, it also reports methods whose comment exists but
starts straight with a service section (`Parameters:`, `Returns:`, `Example:`,
`Call options:`), leaving the purpose of the method undescribed. Such a finding
has its own message, and a method without a comment is not reported twice.

The purpose does not count as empty if:

- the comment starts with a `См.` / `See` reference or consists of it;
- the comment starts with an `Устарела` / `Deprecated` mark: the text after it
  belongs to the mark, and a purpose written there is not recognised;
- any other text precedes the sections, a suppression directive included.

## Parameters

- `checkAllRegion` — check exported methods in every region and outside regions,
  not only in the top-level `ПрограммныйИнтерфейс` / `Public`. It applies to
  `checkEmptyPurpose` as well. Default `false`.
- `checkEmptyPurpose` — report a comment that does not describe the purpose of the
  method. Default `false`.

## Examples

Incorrect:

```bsl
#Область Public

Function GetRate(Currency, Date) Export
EndFunction

#EndRegion
```

Incorrect with `checkEmptyPurpose = true`:

```bsl
#Region Public

// Parameters:
//  Code - Number - Code.
Procedure Process(Code) Export
EndProcedure

#EndRegion
```

Correct:

```bsl
#Область Public

// Returns the exchange rate for the specified date.
Function GetRate(Currency, Date) Export
EndFunction

// Processes the record with the given code.
//
// Parameters:
//  Code - Number - Code.
Procedure Process(Code) Export
EndProcedure

#EndRegion
```

## Sources

- Source: [1C standard: Description of procedures and functions (#std453)](https://its.1c.ru/db/v8std#content:453:hdoc)
- Secondary reference: [v8std.ru: PublicMethodsDescription](https://v8std.ru/diagnostics/bslls/PublicMethodsDescription/)
