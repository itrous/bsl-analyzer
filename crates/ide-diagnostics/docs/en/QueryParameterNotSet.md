# Query parameter has no value (QueryParameterNotSet)

## Description

The query text has a parameter `&Name` that certainly has no value set with `SetParameter`
by the time of `Execute()` or `ExecuteBatch()`. The diagnostic points at the first place of
the parameter in the query text.

The rule checks a `Query` object whose whole life is visible in one method or in the module
body:

- the variable is local and the query object is created inside this body;
- the text is a string literal given to the constructor or to the `Text` property;
- before execution the object only gets parameters and a temporary tables manager and is executed.

The rule is silent when the text is built from parts, the query is passed to another method,
its `Parameters` property is used, a parameter name is not a literal, or `Execute(<String>)`
or `Eval` runs before the execution. A value set in only one branch of `If` counts as set.

## Examples

### Incorrect

```bsl
Query = New Query("SELECT &Date AS Date");
Result = Query.Execute();
```

### Correct

```bsl
Query = New Query("SELECT &Date AS Date");
Query.SetParameter("Date", CurrentSessionDate());
Result = Query.Execute();
```
