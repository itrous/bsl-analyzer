# Platform data provenance

## Files

- `global_catalog.json` — exact global-name surface attested from the versioned
  1C:EDT platform model;
- `platform_overlays.json` — the project's curated corrections, see
  `OVERLAYS.md`;
- `platform_facts.json` — the interface facts of the platform help corpus
  without any of its texts, compiled into the analyzer (see «Built-in
  interface facts» below).

The rich API/help corpus (`platform_data.json`) is no longer in this
directory: issue #312 removed it from the tree and from builds. It remains in
the history; the last commit that carried it is `af94692c`, SHA-256 of the
file `3c759994cbd82a1522b1c497d9f2ef68c77b776d5c6723ba5a72623b570cacce`.
That exact file is the pinned input of the corpus-contract test suite and the
source `platform_facts.json` is derived from.

## Built-in interface facts

`platform_facts.json` is generated structurally from the versioned 1C:EDT
platform model archives (`com._1c.g5.v8.dt.platform_v<ver>*.jar` from 1C:EDT
2026.2.2, covering 21 platform releases `v8.3.8` through `v8.3.27` and `v8.5.1`)
without ever reading `platform.doc_v*`. Of each record it keeps the structured
interface facts only:

- type, method, function, constructor and property names in both languages;
- parameter lists (name, type, optional and variadic flags) and call variants;
- return and property types, read-only flags, iteration element types, XDTO
  names;
- the platform version an entry appeared in (`min_version`, computed across all
  21 EDT jars and the earlier dates of the platform help) and disappeared in
  (`removed_in`), plus its execution contexts;
- a synthesized signature line (`documentation.syntax`, e.g.
  `Добавить(<Значение>)`) built purely from parameter names.

A value of a system enumeration carries no execution contexts of its own: it is
available wherever its enumeration is, as in the platform help. The EDT model
lists environments on every value and leaves some of them out.

`min_version` follows the Russian name: an element EDT renamed in English only
keeps the version it first appeared in. A constructor keeps the version of the
shorter one it replaced if all the parameters added to it are optional.

An archive proves only that an element is no newer than its release, and the
oldest jar is 8.3.8. The earlier dates come from the platform help: they were
taken from the interface facts of the 8.5.4.2072 help (`platform_facts.json` at
commit `3926843b7`), and `--verify-against` carries them over from the previous
facts, so a rebuild needs that option. Of the two dates the earlier one is kept.
1 066 records the oldest jar has and the help does not date have no `min_version`:
when they appeared is unknown. The extractor refuses a type, member, global
function or constructor dated later than in the previous facts, or one that lost
its date. An element EDT has renamed in English since is compared by its Russian
name.

An asynchronous call returns `Обещание`: EDT names the result `Promise` or
`$<value type>$Promise` and gives neither a Russian name. Two constructors of the
same parameter names and types are one record, the one with fewer mandatory parameters.

EDT follows the platform with a delay, so the file also carries 809 records of
platform 8.5.4 the newest archive lacks (73 types, 117 methods, 5 global
functions, 11 constructors and 603 properties), last in every section. They come
from the interface facts of the 8.5.4.2072 help (`platform_facts.json` at commit
`3926843b7`), and `--verify-against` carries them over from the previous facts
until an archive of their release arrives. The declared version of the file stays
8.5.1: the list is an addition, not a complete 8.5.4 surface.

Because EDT model jars contain zero descriptive prose, `description`,
`param_descriptions`, `examples`, `notes`, `see_also` and `keywords` never
enter the pipeline. The file describes platform 8.5.1 (12.7 MB; 2 599 types,
7 074 methods, 515 global functions, 461 constructors and 14 884 properties).
API entries present in 8.3.27 and removed in 8.5.1/8.5.4 are retained with
explicit `removed_in` metadata (computed from EDT and supplemented in
`platform_overlays.json`) so one binary serves 8.3.27 and 8.5.x targets
(`served >= target`).

Key EDT 2026.2.2 input jars (SHA-256):
- `com._1c.g5.v8.dt.platform_v8.3.8_1.0.3100.v202609220822.jar`:
  `3abcb5fa78f7b16607963da4ddb9d67e3f9586bfbe9c09d21c8d45a4e585fe40`
- `com._1c.g5.v8.dt.platform_v8.3.27_1.0.400.v202609220822.jar`:
  `4af9e1355b14b2836df4e89ae5d6c6e834d308e4233a490c12232e7dede67e4e`
- `com._1c.g5.v8.dt.platform_v8.5.1_1.0.300.v202609220822.jar`:
  `a711b48ebb15c071b0572f9c681062661bcb7b3da1b71eda2d5e9816abc9856c`

The analyzer serves it when nothing richer is available: for
`source = "bundled"`, for library use that selected no source, and as the last
step of `auto` after the installed platform and the saved snapshot. `none`
still serves nothing. Over the facts, hover and completion answer with names,
signatures and parameters; descriptions stay empty until a local platform
installation (HBK, including newer platform minors such as 8.5.4 before EDT
ships `v8.5.4`) or a full help package is configured.

The file is generated by `scripts/extract-edt-platform-facts.py` (with
canonical naming table `scripts/edt_type_canonical_names.json` and built-in
`--verify-against` equivalence diff-gate), and the committed file is checked
again by `crates/bsl-platform/tests/bundled_facts.rs` with an allow-list of its
own: a text field of any name fails the tests instead of entering the binary.

## Origin of the help corpus

The corpus is a structured extract of the 1C:Enterprise platform
context-help archives, primarily:

  * `shcntx_ru.hbk` — platform type catalogue (types, methods,
    properties, constructors, global functions);
  * `shlang_ru.hbk` — BSL language keyword documentation.

Both archives ship with the 1C:Enterprise platform. The extraction is
performed by `crates/bsl-platform/tools/html-parser/`. The full corpus used to
be committed here for reproducible builds; it is now read at runtime from the
user's installed platform, or from a help package distributed separately
from bsl-analyzer, each package carrying its own `NOTICE.md` with the
statements below (`[platform_help]`,
`docs/configuration/PROJECT_CONFIGURATION.md`). With no platform installed,
the default `auto` source serves the built-in interface facts.

## Ownership

Content in the full help corpus originates from 1C products. In particular,
the `description`, `param_descriptions`, `examples` and `notes` fields are
the copyright of **ООО «1С-Софт»** («1C-Soft» LLC). They are not in this
repository or in the analyzer binary: a user obtains them from their own
platform installation or from a help package, under the practical assumption
that this is necessary for interoperability with the 1C:Enterprise platform
and that they are not being redistributed as a standalone documentation
product.

Structured interface facts (type and method names, parameter lists,
return types, availability context, minimum platform versions, signature
lines) describe the platform's application-programming interface and are
treated as factual information about the platform rather than protectable
expression. `platform_facts.json` contains these facts and nothing else.
Descriptive text, example code and parameter descriptions are clearly 1C's
copyrighted expression.

## Licensing

The help corpus is **not** covered by the project's MIT license. The Rust
code that parses and consumes it (in
`crates/bsl-platform/src/`, `crates/bsl-platform/tools/html-parser/` and
`crates/platform-help/`) is the project's own work and remains under the
crate license declared in `Cargo.toml`.

The bsl-analyzer binary contains only the interface facts
(`platform_facts.json`), none of the corpus texts. Whoever redistributes a
help package inherits an obligation to respect 1C's rights over its content;
the package's `NOTICE.md` states it.

## Machine-readable global catalog

`global_catalog.json` schema version 2 carries per-release attested global
catalogs structurally extracted from 1C:EDT platform resources:

1. **8.3.27** (from 1C:EDT 2026.1.2.2 — 507 functions, 100 properties, 628 system enumerations):
   - `resources/v8.3.27/GlobalContext.type`, SHA-256
     `1e1aeb9c893ade97c45a77aa74ad8b3c82847f9477a3639e51f2ad704e416349`;
   - `resources/v8.3.27/SystemEnums.type`, SHA-256
     `6291d183e5ba4bf2cc8fa1525627d8fa1f3bcbf658ee197fc6cc9b3884baa036`.
2. **8.5.1** (from 1C:EDT 2026.2.2 — 513 functions, 100 properties, 668 system enumerations):
   - `resources/v8.5.1/GlobalContext.type`, SHA-256
     `9e04ea7535a2d8383504eecb79c22ec5d15a017ff1597b8183ca2f6ff6d19f66`;
   - `resources/v8.5.1/SystemEnums.type`, SHA-256
     `f8bcd5b03bb7db8d1d23c5bc2002740079ec00507084fedd467ec9a1069f1562`.

Each release entry attests complete **name/kind/availability** coverage of the
global context and system-enumeration surface for its release line. A few
compatibility aliases intentionally collide; deterministic platform precedence
is retained and a collision can never turn a known spelling into an absence. The
availability of 99 system enumerations contradicts the platform and is corrected at
runtime by `system_enum_environment_corrections` of `platform_overlays.json`.

Capabilities are derived from the model plus the EDT compile probe documented in
`docs/architecture/UNRESOLVED_NAME_SEMANTICS.md`: functions are callable but not
values, global properties and system enumerations are readable values, and only
EDT properties marked writable are assignable.

`PlatformGlobalCatalog::status_for_target()` reports `Complete` for each
attested release in `releases` (8.3.27 and 8.5.1, including an optional fourth
build component). A different or malformed target (including 8.5.4 until EDT
ships `v8.5.4` resources) reports `UnsupportedTarget`; absence-based diagnostics
remain suppressed. When the manifest is unavailable the build emits an empty
catalog with status `Missing`.

## How to regenerate

### Built-in interface facts

Extract all `com._1c.g5.v8.dt.platform_v*.jar` plug-ins (never `platform.doc_v*`)
from a 1C:EDT distribution into one directory, then run:

```bash
python3 scripts/extract-edt-platform-facts.py \
  --jars-dir /path/to/edt-platform-jars \
  --canonical-names scripts/edt_type_canonical_names.json \
  --verify-against crates/bsl-platform/data/platform_facts.json \
  --overlays crates/bsl-platform/data/platform_overlays.json \
  --output crates/bsl-platform/data/platform_facts.json
```

When a newer EDT release adds a higher platform version (e.g. `v8.5.4`), update
`BUNDLED_PLATFORM_VERSION` in `crates/bsl-platform/src/help.rs` and run
`cargo test -p bsl-platform --test bundled_facts`. The legacy HBK stripper
(`scripts/strip-help-corpus-texts.py`) remains available for stripping custom
HBK snapshots.

### Help package

1. Make `shcntx_ru.hbk` and `shlang_ru.hbk` of the wanted platform version
   available in one directory: an installed platform, or unmodified copies
   taken out of a platform container (`docs/contributing/DEVELOPMENT_RULES.md`).
2. Run `bsl-analyzer-app platform-help package --hbk-dir <that directory>
   --corpus-id <name> -o <new directory>`. The help-archive container and its
   ZIP storage are read in-process; no 7z or other external program is
   involved. The package (corpus, manifest with SHA-256, `NOTICE.md`) is
   published separately from this repository by its owner.

### Exact EDT catalog

Extract `GlobalContext.type` and `SystemEnums.type` from the matching
`com._1c.g5.v8.dt.platform_v<version>` EDT plug-in, then run:

```bash
python3 scripts/extract-edt-platform-globals.py \
  --global-context /path/GlobalContext.type \
  --system-enums /path/SystemEnums.type \
  --platform-version 8.3.27 \
  --edt-version 2026.1.2.2 \
  --extracted-at YYYY-MM-DD \
  --expected-functions 507 \
  --expected-properties 100 \
  --expected-system-enums 628 \
  --output crates/bsl-platform/data/global_catalog.json
```

The extractor parses XML structurally, unions duplicate compatibility entries,
sorts deterministically and records both source hashes. The expected counts are
an independent attestation gate: extraction fails instead of marking a truncated
or drifted EDT resource complete, and `build.rs` rechecks the committed manifest
against those counts.

## References

  * Upstream archives (proprietary): part of the 1C:Enterprise platform
    distribution; license terms apply to each 1C installation.
  * Extraction tool: `crates/bsl-platform/tools/html-parser/` (library and
    CLI); its help-archive container reader follows v8-context-hbk, see
    `NOTICE`.
  * Build integration (EDT catalog only): `crates/bsl-platform/build.rs`;
    the interface facts are compiled in by `crates/bsl-platform/src/help.rs`.
  * Runtime loading: `crates/platform-help/`.
  * Facts generator: `scripts/strip-help-corpus-texts.py`.
