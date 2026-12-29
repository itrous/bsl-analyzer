# Posting writes modified register records (DocumentWritesModifiedRegisterRecords)

## Description

An opt-in diagnostic of the posting technique: it finds a document that can be posted, has register
records, and has the "Register records writing on posting" property set to "Write modified".

In this mode the platform automatically writes every changed record set on posting, so the `Write`
flag has no effect on automatic writing by the platform. With "Write selected" the platform
automatically writes only the sets with `Write = True` (explicit `Write()` calls are unaffected).

The finding is placed at the start of the object module of the document. An adopted document is not
reported in the module of an extension. When the dump does not state the property, its value is
unknown and nothing is reported.

The diagnostic is off by default.

## How to fix

1. Set "Register records writing on posting" of the document to "Write selected".
2. Set `RegisterRecords.<Register>.Write = True` for every record set that the platform should
   write automatically on posting (when not written explicitly with `Write()`). Without it the
   platform does not write the set automatically.

## Sources

- [#std450: Order of writing document register records](https://its.1c.ru/db/v8std#content:450:hdoc)
- [v8std.ru: #std450](https://v8std.ru/std/450/)
