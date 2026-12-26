# Variable is assigned to itself (SelfAssign)

## Description

Assigning a variable or property to itself has no effect and usually indicates a typo or a mistaken copy-paste edit.

The current implementation is narrow and HIR-based:

- it reports assignments where the left and right sides resolve to the same path;
- matching is case-insensitive, because BSL identifiers are case-insensitive;
- simple property self-assignments such as `Object.Field = Object.Field` are also reported.

Unary operators are preserved during comparison: `Amount = -Amount` and `Row.Amount = -Row.Amount` compute a new value and are not reported as self-assignments.

A type declaration is not reported either: a self-assignment followed on the same line by a comment that starts with the value's type. This is how a type is given to a variable with no other place to describe it, such as a loop variable or a handler's parameter. The same holds for a property and for an element taken by index:

```bsl
Context = Context; // see NewContext
Object = Object; // CatalogObject.Currencies
Form.Filter = Form.Filter; // Structure
```

These count as a type:

- a kind of metadata value with the object's name: `CatalogRef.Currencies`, `InformationRegisterRecord.Rates`, `DocumentTabularSectionRow.Order.Goods`;
- a platform type name of several words written together: `ValueTable`, `CatalogObject`;
- one capitalized word, if it is `String`, `Number`, `Date`, `Boolean`, `Undefined`, `Array`, `Structure` or `Map`;
- a collection with the type of its element: `Array of String`, `Map of KeyAndValue`;
- a `see` reference to an existing function: of this module (`see NewContext`), of a common module (`see Module.Function`), of a manager module (`see Catalogs.Currencies.Function`), or to a parameter of a common module's method (`see Module.Method.Parameter`). A procedure returns nothing, so a reference to one names no type.

Several types may be listed through a comma and explained after ` - `. When only one-word types are named there must be no explanation: `Date - fix later` is a note, not a type. Any other comment, including `Filter`, `see below` and `see README.md`, leaves the diagnostic in place.

## Examples

### Incorrect

```bsl
Amount = Amount;
Structure.Field = Structure.Field;
```

### Correct

```bsl
Amount = TotalAmount;
Structure.Field = NewValue;
```

## Sources

- General BSL assignment semantics.
- [v8std.ru: SelfAssign](https://v8std.ru/diagnostics/bslls/SelfAssign/)
