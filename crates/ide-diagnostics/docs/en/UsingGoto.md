# "goto" statement should not be used (UsingGoto)

<!-- Блоки выше заполняются автоматически, не трогать -->
## Description

`goto` is an unstructured control flow statement. It makes code less readable and maintainable.  
Structured control flow statements such as `if`, `for`, `while`, `continue` or `break` should be used instead.

The rule also reports a label that no `goto` in the same method or module body names, and offers to remove it. A label followed by a comment on the same line is left out of the batch fix. A label that has a jump is not reported separately: the finding is on the `goto` itself. Methods annotated with `&ChangeAndValidate` are not checked for leftover labels, because their text must match the original.

## Examples

Bad:

```bsl
I = 0;
 ~loop: Message(StrTemplate("i = %1", i));
 i = i + 1;

 If i < 10 Then

     Goto ~Loop;

 EndIf;
```

Good:

```bsl
For Counter = 0 To 10 Do

   Message(StrTemplate("Counter = %1", Counter))

EndDo;
```

## Sources

* [Standard: Using Goto (RU)](https://its.1c.ru/db/v8std/content/547/hdoc/_top/)
* [v8std: UsingGoto](https://v8std.ru/diagnostics/bslls/UsingGoto/)
