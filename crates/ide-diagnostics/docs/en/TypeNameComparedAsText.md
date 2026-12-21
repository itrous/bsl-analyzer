# Type name compared as text (TypeNameComparedAsText)

## Description

The expression `String(TypeOf(Value))` turns a type name into text, and that text depends on the interface language: the same value renders differently in the Russian and the English interface. If a decision is taken on such text, then when the language changes the condition silently stops matching: there is no error, the intended branch just no longer runs.

The platform does not catch it: the comparison runs without an error and gives the expected result in the developer's language. This is a code-quality finding, not a runtime error.

The correct way to compare types is `Type()`: `TypeOf(Value) = Type("CatalogRef.Products")`. Such a comparison does not depend on the interface language.

The diagnostic reports `=` and `<>` between the text of a type name and a string literal, in either order. The literal may come through a local variable if every path supplies a literal. The strings need not be identical.

What counts as the text of a type name is not decided by the spelling of a function. It is decided by following where the value came from: it must be the text of a type name on EVERY path by which execution reaches the comparison. So a value that arrives through a local variable, or through a branch, is reported as well, provided every assignment that reaches the comparison yields such text. The text is preserved by the functions the platform data marks as preserving it: `String`, `Upper`, `Lower`, `Title`, `TrimAll`, `TrimL`, `TrimR` (and their Russian spellings), nested in any order.

The finding sits on the call that produces the type name, or on the whole comparison if the name comes through a variable.

A translation selected by `NStr("en='Document'")` also counts as a literal. The description must be a string literal in the call itself, not a variable, even one holding a literal. The result can be assigned to a local. The language code is not the text source.

The diagnostic also reports searches for a literal **in** a type name, not the reverse. It highlights the whole search call:

- `Find` must be compared directly with a numeric literal on either side (`=`, `<>`, `<`, `<=`, `>`, `>=`). Storing the position, doing arithmetic or comparing against a variable does not count.
- `StrStartsWith` and `StrEndsWith` perform the comparison themselves. Each is reported once, even under `Not`, in an assignment or when compared to `True`.

```bsl
Name = String(TypeOf(Value));
Label = NStr("en='Document'");
If 0 < Find(Name, Label) Then
    ProcessDocument(Value);
EndIf;
Matched = StrStartsWith(Name, "Doc");
```

### When there is NO finding

- The text of a type name is only printed, logged, put into an exception text, concatenated, returned or stored: nothing depends on the text there.
- A preprocessor `#If` splits an expression or another construct and the syntax tree retains only one alternative. In that body the walk does not follow locals or report split expressions. It still checks direct comparisons in intact headers and statements. If a method header is split, the rule does not rely on its parameter passing modes or treat a call with that name as a platform call.
- A path supplies a non-literal or an unknown value. For example, `Label = "Document"; If Flag Then Label = Input; EndIf;` leaves the origin of `Label` uncertain if `Input` is a parameter.
- Between producing the text and the comparison the value may have been overwritten in a way the walk cannot see through: a call PROVEN to take the argument by reference, a call whose passing direction for the argument is not established (for example, a procedure the walk could not resolve), or `Execute`. Proven by-value passing does not suppress the finding. For a call through a variable, the receiver's inferred type alone is not enough: different branches may select methods with different parameter modes. When every path leads to the same common module or manager, the walk also recognizes the parameter mode through local copies of the receiver.
- The value comes from a parameter, an object or form attribute, a module variable, a loop variable, or a call the walk could not resolve. Assigning to a reference parameter cannot prove its value: another parameter may alias it. Assignments to a `Val` parameter count as local writes.

### Comparing a prefix

The diagnostic highlights the whole `Left` call only when its result is compared directly to a literal with `=` or `<>`, in either order. The length can be an expression:

```bsl
Name = String(TypeOf(Value));
Label = "Document";
If Label <> Left(Name, StrLen(Label)) Then
    Return;
EndIf;
```

A prefix is not a complete name. The diagnostic does not follow it through a variable or a wrapper, or report searches inside it. `Right` and other ways of taking part of the text are outside the rule.

If the analyzer cannot rule out shadowing of a platform function (for example, in an unknown module type), it does not use that call as evidence.

## Examples

Incorrect:

```bsl
If String(TypeOf(Value)) = "CatalogRef.Products" Then
    ProcessProduct(Value);
EndIf;
```

The same through a variable and through a text-preserving wrapper (also reported):

```bsl
Name = Upper(String(TypeOf(Object)));
Label = "CATALOGREF.PRODUCTS";
If Name = Label Then
    ProcessProduct(Object);
EndIf;
```

Correct:

```bsl
If TypeOf(Value) = Type("CatalogRef.Products") Then
    ProcessProduct(Value);
EndIf;
```

Not reported (the type name is only shown to a person):

```bsl
Raise "Unexpected type: " + String(TypeOf(Value));
```
