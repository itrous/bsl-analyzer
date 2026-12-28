# Unresolved name (UnresolvedName)

Reports a bare-name read only when the name is proven absent from every applicable
local, module, user-global, and platform surface.

The rule stays silent when any surface is incomplete, for example when a global
common-module body could not be read, the bundled platform catalog version is
not attested, or the object's common attributes could not be read.

For bare calls (`Name(...)`), every module kind with a readable surface is checked
(common, application/session/command/service modules, object modules — including data
processors, reports, and external processors/reports — manager modules, record-set
modules, constant value-manager modules, and managed form modules). For bare value
reads (`A = Name`), managed and ordinary form modules stay conservatively silent
because their properties can be extended dynamically (`ChangeAttributes`, form
extensions, dialog controls). A missing member of a known object belongs to a
different diagnostic.

## Example

```bsl
Result = UnknownName.Property;
```

Correct the spelling or declare the corresponding variable, method, or global
symbol.
