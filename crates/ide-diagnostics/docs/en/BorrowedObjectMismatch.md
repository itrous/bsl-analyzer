# Borrowed object not found in the extended configuration (BorrowedObjectMismatch)

<!-- Блоки выше заполняются автоматически, не трогать -->
## Description

An extension borrows an object of the extended configuration together with the attributes,
dimensions, resources, tabular sections and enumeration values it needs. When an update of the
configuration removes, renames or recreates such an element, the platform refuses to apply the
extension, even if the extension code never reads the element.

The rule compares the XML of the extension with the XML of the extended configuration and
reports that:

- there is no element of this name, a renamed one included;
- the name belongs to another element: its identifier differs from the
  `ExtendedConfigurationObject` value;
- the name differs in letter case.

The extension property `KeepMappingToExtendedConfigurationObjectsByIDs` does not change the
result: platform 8.3.27 checks both the name and the identifier whatever its value.

The finding stands at the start of the object's module or, when the object has no module in the
extension, of the module closest to the extension root. The message gives the full name and the
descriptor file. Nothing is checked without the extended configuration. Objects whose descriptor
is unread or absent from the dump are not reported; the `analyze` command lists them in a warning.

## Examples

The extension borrows `Документ.ЗаявкаНаАванс.Реквизит.Сумма`, and the vendor has removed the
`Сумма` attribute from the document. Remove the attribute from the extension or restore it in the
configuration.

## Sources

- [1C:Enterprise — Configuration extensions (RU)](https://its.1c.ru/db/v8327doc#bookmark:dev:TI000001535)
