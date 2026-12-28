# Real-time posting of a document that writes a calculation register (DocumentRealTimePostingOfCalculations)

## Description

Calculations belong to a registration period, not to the current moment, so a document that writes
to a calculation register is not posted in real time. This diagnostic finds a document that can be
posted, has a calculation register among its register records, and has the "Real-time posting"
property set to "Allow".

The finding is placed at the start of the object module of the document. An adopted document is not
reported in the module of an extension, because the main configuration sets the property. When the
dump does not state the property, its value is unknown and nothing is reported.

## How to fix

Set the "Real-time posting" property of the document to "Deny".
