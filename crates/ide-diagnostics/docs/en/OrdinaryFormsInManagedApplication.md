# Ordinary forms in a managed application (OrdinaryFormsInManagedApplication)

## Description

An opt-in diagnostic. It finds a configuration whose default run mode is "Managed application"
while the "Use ordinary forms in managed application" property is on.

The property is often turned on for a while, for example to open an ordinary form of a data
processor. If it stays on, the thick client uses ordinary forms, and the solution behaves
differently from a managed application.

The finding is reported once: at the start of the session module or, when there is none, at the
start of the managed application module. Without both modules nothing is reported. Properties of
extensions are not checked.

When the ordinary application support of the analyzer (`ordinaryAppSupport`) is on and the
configuration has a session module, `OrdinaryAppSupport` checks the same property and no second
finding is reported.

The diagnostic is off by default because the property may be on for a reason.

## How to fix

Turn off "Use ordinary forms in managed application" in the configuration properties.
