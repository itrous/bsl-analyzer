# Cognitive complexity (CognitiveComplexity)

<!-- Блоки выше заполняются автоматически, не трогать -->
## Description

This diagnostic reports procedures and functions whose cognitive complexity is
higher than the configured threshold.

Cognitive complexity is a readability metric. It grows when the reader has to
keep more execution branches, nested blocks, and boolean conditions in mind.
Large methods with deeply nested logic are usually harder to review, debug, and
change safely.

## How the score grows

The implementation follows the public SonarSource specification.

- `If`, `#If`, a loop, `Except`, and a ternary expression add one point plus one
  for every level of nesting. `Try` itself does not count.
- `ElseIf` and `Else` add one point without the nesting penalty. Their bodies are
  nested one level, like the body of `If`.
- A run of the same logical operator adds one point as a whole: `A And B And C`
  is one, `A And B Or C` is two. `Not (...)` starts a new run.
- Each `Goto` adds one point; a recursive method adds one more point.

## Recommendations

- split long methods into smaller routines with clear names;
- use guard clauses to reduce indentation depth;
- simplify composite conditions when they combine unrelated checks;
- move repeated branch-specific logic into helper procedures or functions.

## Example

```bsl
Функция ПодготовитьДанные(Данные)
    Если Данные = Неопределено Тогда
        Возврат Неопределено;
    КонецЕсли;

    Для Каждого Элемент Из Данные Цикл
        Если Элемент.Актуален Тогда
            Если Элемент.НужнаПроверка Тогда
                Если Элемент.Значение > 0 Тогда
                    Возврат Элемент;
                КонецЕсли;
            КонецЕсли;
        КонецЕсли;
    КонецЦикла;

    Возврат Неопределено;
КонецФункции
```

## Sources

Primary source: [SonarSource Cognitive Complexity specification v1.4](https://www.sonarsource.com/docs/CognitiveComplexity.pdf)
