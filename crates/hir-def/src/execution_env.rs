//! Execution-environment model: in which runtime environments (thin client,
//! web client, server, …) a given body of code can execute.
//!
//! The platform documents API availability per environment ("Доступность" in
//! the syntax helper). To compare that against a call site, the call site
//! itself needs an environment set: the intersection of where the *module*
//! runs and what the method's *compilation directive* selects. This module
//! computes that set from data already resident in [`ModuleMetadata`] and the
//! item tree — no extra queries.
//!
//! An empty [`EnvFlags`] means "don't know where this runs" — either the
//! metadata is missing (unknown) or the module and directive contradict each
//! other (impossible). Consumers must skip availability checks in both cases
//! rather than treat it as "available nowhere".
//!
//! This is deliberately finer-grained than [`call_graph::MethodDispatch`],
//! which collapses everything to can-run-on-client/server for dispatch
//! purposes; availability verdicts need the individual client kinds
//! (e.g. `ЧтениеТекста` exists on the thin client but not the web client).
//!
//! [`call_graph::MethodDispatch`]: crate::call_graph::MethodDispatch

use crate::conditional_tree::ConditionalKind;
use crate::item_tree::{Annotation, AnnotationKind};
use crate::preproc_condition::{PreprocCondition, PreprocSymbol};
use crate::ModuleMetadata;
use bsl_metadata::ModuleType;
use syntax::preproc_symbols::PreprocSymbolId;

/// Bit set of 1C:Enterprise execution environments.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct EnvFlags(u8);

impl EnvFlags {
    pub const THIN_CLIENT: EnvFlags = EnvFlags(1 << 0);
    pub const WEB_CLIENT: EnvFlags = EnvFlags(1 << 1);
    pub const THICK_CLIENT_MANAGED: EnvFlags = EnvFlags(1 << 2);
    pub const THICK_CLIENT_ORDINARY: EnvFlags = EnvFlags(1 << 3);
    pub const SERVER: EnvFlags = EnvFlags(1 << 4);
    pub const MOBILE_CLIENT: EnvFlags = EnvFlags(1 << 5);
    pub const EXTERNAL_CONNECTION: EnvFlags = EnvFlags(1 << 6);

    pub const EMPTY: EnvFlags = EnvFlags(0);
    pub const ALL: EnvFlags = EnvFlags(0x7f);
    /// Non-interactive server-side environments.
    pub const SERVER_SIDE: EnvFlags = EnvFlags(Self::SERVER.0 | Self::EXTERNAL_CONNECTION.0);
    /// Managed-application client environments — every environment
    /// `&НаКлиенте` / `ClientManagedApplication` may legally select. The
    /// legacy thick client (ordinary application) is separate: it is added
    /// through [`EnvOptions::ordinary_app_support`], or by metadata that names
    /// it (an ordinary form, a common module flagged `ClientOrdinaryApplication`).
    pub const MANAGED_CLIENTS: EnvFlags = EnvFlags(
        Self::THIN_CLIENT.0
            | Self::WEB_CLIENT.0
            | Self::THICK_CLIENT_MANAGED.0
            | Self::MOBILE_CLIENT.0,
    );
    /// Every interactive client environment, including the legacy thick
    /// client.
    pub const ALL_CLIENTS: EnvFlags =
        EnvFlags(Self::MANAGED_CLIENTS.0 | Self::THICK_CLIENT_ORDINARY.0);
    /// Environments a `ВызовСервера` common module may be invoked from without
    /// being compiled into them: every interactive client, and the external
    /// connection, which reaches such a module in the client-server variant too
    /// (checked live on 8.3.17 and 8.3.27).
    pub const SERVER_CALL_CALLERS: EnvFlags =
        EnvFlags(Self::ALL_CLIENTS.0 | Self::EXTERNAL_CONNECTION.0);

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: EnvFlags) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersects(self, other: EnvFlags) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn union(self, other: EnvFlags) -> EnvFlags {
        EnvFlags(self.0 | other.0)
    }

    pub const fn intersection(self, other: EnvFlags) -> EnvFlags {
        EnvFlags(self.0 & other.0)
    }

    /// Environments in `self` that are absent from `other` — the "missing"
    /// set an availability diagnostic reports.
    pub const fn without(self, other: EnvFlags) -> EnvFlags {
        EnvFlags(self.0 & !other.0)
    }

    /// Iterate the individual environments in the set, in declaration order.
    pub fn iter(self) -> impl Iterator<Item = EnvFlags> {
        [
            Self::THIN_CLIENT,
            Self::WEB_CLIENT,
            Self::THICK_CLIENT_MANAGED,
            Self::THICK_CLIENT_ORDINARY,
            Self::SERVER,
            Self::MOBILE_CLIENT,
            Self::EXTERNAL_CONNECTION,
        ]
        .into_iter()
        .filter(move |flag| self.contains(*flag))
    }

    /// Russian name of a single environment, in the wording of the platform
    /// syntax helper ("Доступность").
    pub fn name_ru(self) -> &'static str {
        match self {
            Self::THIN_CLIENT => "Тонкий клиент",
            Self::WEB_CLIENT => "Веб-клиент",
            Self::THICK_CLIENT_MANAGED => "Толстый клиент (управляемое приложение)",
            Self::THICK_CLIENT_ORDINARY => "Толстый клиент (обычное приложение)",
            Self::SERVER => "Сервер",
            Self::MOBILE_CLIENT => "Мобильный клиент",
            Self::EXTERNAL_CONNECTION => "Внешнее соединение",
            _ => "?",
        }
    }

    /// Availability set of a platform API entry, from its syntax-helper
    /// "Доступность" markup. The platform documents one generic thick-client
    /// availability, so it spans both the managed and the ordinary variant.
    /// `None` (no markup) maps to [`Self::ALL`] — never diagnosed.
    pub fn from_platform_context(context: Option<&bsl_platform::ContextAvailability>) -> EnvFlags {
        let ctx = bsl_platform::ContextAvailability::effective(context);
        let mut env = Self::EMPTY;
        if ctx.thin_client {
            env = env | Self::THIN_CLIENT;
        }
        if ctx.web_client {
            env = env | Self::WEB_CLIENT;
        }
        if ctx.thick_client {
            env = env | Self::THICK_CLIENT_MANAGED | Self::THICK_CLIENT_ORDINARY;
        }
        if ctx.server {
            env = env | Self::SERVER;
        }
        if ctx.mobile_client {
            env = env | Self::MOBILE_CLIENT;
        }
        if ctx.external_connection {
            env = env | Self::EXTERNAL_CONNECTION;
        }
        env
    }

    /// English name of a single environment, in EDT qualifier wording
    /// ("… is not defined [Web client]").
    pub fn name_en(self) -> &'static str {
        match self {
            Self::THIN_CLIENT => "Thin client",
            Self::WEB_CLIENT => "Web client",
            Self::THICK_CLIENT_MANAGED => "Thick client (managed application)",
            Self::THICK_CLIENT_ORDINARY => "Thick client (ordinary application)",
            Self::SERVER => "Server",
            Self::MOBILE_CLIENT => "Mobile client",
            Self::EXTERNAL_CONNECTION => "External connection",
            _ => "?",
        }
    }

    /// Parse an environment name from configuration, spelled like the
    /// preprocessor symbols developers already know (`ВебКлиент` /
    /// `WebClient`), case-insensitively. `None` — the spelling names no
    /// modelled environment.
    ///
    /// Spellings and their identity come from the preprocessor symbol
    /// registry; the mapping onto environments stays here, and it is its own
    /// table rather than one shared with `preproc_condition`: there the
    /// question is whether a symbol holds in an environment, here it is which
    /// environments a configuration name selects.
    pub fn from_config_name(name: &str) -> Option<EnvFlags> {
        let mask = Self::checked_envs_of(syntax::preproc_symbols::lookup(name)?);
        (!mask.is_empty()).then_some(mask)
    }

    /// Environments a preprocessor symbol names. An empty mask means the
    /// symbol names no modelled environment — the mobile application
    /// runtimes and the standalone mobile server are genuinely different
    /// runtimes, and `checked_environments` cannot select them.
    ///
    /// `Клиент` / `НаКлиенте` yield the managed clients, not every client:
    /// the legacy thick client (ordinary application) enters the model only
    /// through its own name, which is the contract
    /// [`EnvOptions::ordinary_app_support`] states.
    fn checked_envs_of(id: PreprocSymbolId) -> EnvFlags {
        match id {
            PreprocSymbolId::Server | PreprocSymbolId::AtServer => Self::SERVER,
            PreprocSymbolId::Client | PreprocSymbolId::AtClient => Self::MANAGED_CLIENTS,
            PreprocSymbolId::ThinClient => Self::THIN_CLIENT,
            PreprocSymbolId::WebClient => Self::WEB_CLIENT,
            PreprocSymbolId::MobileClient => Self::MOBILE_CLIENT,
            PreprocSymbolId::ThickClientManagedApplication => Self::THICK_CLIENT_MANAGED,
            PreprocSymbolId::ThickClientOrdinaryApplication => Self::THICK_CLIENT_ORDINARY,
            PreprocSymbolId::ExternalConnection => Self::EXTERNAL_CONNECTION,
            PreprocSymbolId::MobileAppClient
            | PreprocSymbolId::MobileAppServer
            | PreprocSymbolId::MobileStandaloneServer => Self::EMPTY,
        }
    }
}

impl std::ops::BitOr for EnvFlags {
    type Output = EnvFlags;
    fn bitor(self, rhs: EnvFlags) -> EnvFlags {
        self.union(rhs)
    }
}

impl std::ops::BitAnd for EnvFlags {
    type Output = EnvFlags;
    fn bitand(self, rhs: EnvFlags) -> EnvFlags {
        self.intersection(rhs)
    }
}

impl std::fmt::Debug for EnvFlags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_empty() {
            return write!(f, "EnvFlags()");
        }
        write!(f, "EnvFlags(")?;
        for (i, flag) in self.iter().enumerate() {
            if i > 0 {
                write!(f, "|")?;
            }
            write!(f, "{}", flag.name_en())?;
        }
        write!(f, ")")
    }
}

/// Project-level settings that shape environment sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EnvOptions {
    /// Interactive client environments the configuration targets. Client
    /// code (`&НаКлиенте`, client-flagged common modules) is assumed to run
    /// in exactly these. Mobile client is excluded by default: most
    /// configurations do not target it, and its availability markup in the
    /// platform data is the least reliable.
    pub client_environments: EnvFlags,
    /// Whether the legacy thick client (ordinary application) is part of the
    /// project's runtime surface. The same effective value as the
    /// diagnostics-level `ordinary_app_support` (the setting, else the main
    /// configuration's `DefaultRunMode`); naming the legacy thick client in
    /// `checked_environments` also turns it on.
    pub ordinary_app_support: bool,
    /// Environments availability diagnostics report on. Server-side modules
    /// formally compile into the external connection too, but flagging every
    /// `БиблиотекаКартинок` in a manager module as "[Внешнее соединение]" is
    /// pedantic noise for configurations that never run there — so external
    /// connection (like the mobile and legacy thick clients) is opt-in.
    pub checked_environments: EnvFlags,
    /// `UseOrdinaryFormInManagedApplication` of the main configuration: whether
    /// an ordinary form also opens in the thick client of the managed
    /// application. `None` — not known (no main configuration, as in a project
    /// of external data processors alone): both thick clients count.
    pub ordinary_forms_in_managed_app: Option<bool>,
    /// `DefaultRunMode` of the main configuration is known and is not
    /// `OrdinaryApplication` (`ManagedApplication` or `Auto`): the configuration
    /// runs as a managed application, and the thick client of the managed
    /// application compiles its object, manager, record set and value manager
    /// modules. `false` when the mode is `OrdinaryApplication` or not known.
    pub managed_run_mode: bool,
}

impl Default for EnvOptions {
    fn default() -> Self {
        Self {
            client_environments: EnvFlags::THIN_CLIENT
                | EnvFlags::WEB_CLIENT
                | EnvFlags::THICK_CLIENT_MANAGED,
            ordinary_app_support: false,
            checked_environments: EnvFlags::THIN_CLIENT
                | EnvFlags::WEB_CLIENT
                | EnvFlags::THICK_CLIENT_MANAGED
                | EnvFlags::SERVER,
            ordinary_forms_in_managed_app: None,
            managed_run_mode: false,
        }
    }
}

impl EnvOptions {
    /// Every runtime the 1C platform can compile a module for, independent of
    /// which client/run-mode profile an editor currently selects for diagnostics.
    /// Leaves `checked_environments` empty so object-family `&НаСервере` retains
    /// file-mode `EXTERNAL_CONNECTION`.
    pub const fn all_runtimes() -> Self {
        Self {
            client_environments: EnvFlags::MANAGED_CLIENTS,
            ordinary_app_support: true,
            checked_environments: EnvFlags::EMPTY,
            ordinary_forms_in_managed_app: None,
            managed_run_mode: true,
        }
    }

    /// `client_environments` restricted to what a client mask may legally
    /// contain — stray server/external bits from config are dropped, and the
    /// legacy thick client enters only through `ordinary_app_support`.
    pub fn managed_client_envs(&self) -> EnvFlags {
        self.client_environments & EnvFlags::MANAGED_CLIENTS
    }

    /// The full client set including the legacy thick client when enabled.
    pub fn client_envs(&self) -> EnvFlags {
        if self.ordinary_app_support {
            self.managed_client_envs() | EnvFlags::THICK_CLIENT_ORDINARY
        } else {
            self.managed_client_envs()
        }
    }

    fn server_envs(&self) -> EnvFlags {
        EnvFlags::SERVER_SIDE
    }

    /// Whether the external connection is among the checked environments. Its
    /// verdicts follow the client-server variant, where the external connection is
    /// a client of the server: a common module that is only `Server` is not visible
    /// there, and neither is a `&НаСервере` method of an object-family module (see
    /// [`directive_env`]). In the file variant the platform compiles server code in
    /// the external connection's own process and sees both.
    pub fn external_connection_checked(&self) -> bool {
        self.checked_environments.contains(EnvFlags::EXTERNAL_CONNECTION)
    }
}

/// Environments a module's code can execute in, before any per-method
/// directive narrows it. Empty means unknown.
pub fn module_base_env(metadata: &ModuleMetadata, opts: &EnvOptions) -> EnvFlags {
    match metadata.module_type {
        ModuleType::CommonModule => match &metadata.common_module {
            Some(cm) => common_module_env(cm, opts),
            None => EnvFlags::EMPTY,
        },
        // An ordinary form runs only in a thick client: the ordinary application's,
        // and the managed application's when the configuration allows ordinary forms
        // there. Where that is not known, both thick clients count.
        ModuleType::FormModule if metadata.is_ordinary_form_module() => {
            match opts.ordinary_forms_in_managed_app {
                Some(false) => EnvFlags::THICK_CLIENT_ORDINARY,
                Some(true) | None => {
                    EnvFlags::THICK_CLIENT_ORDINARY | EnvFlags::THICK_CLIENT_MANAGED
                }
            }
        }
        // Form and command methods pick client or server per directive; the
        // module as a whole spans both.
        ModuleType::FormModule | ModuleType::CommandModule => opts.client_envs() | EnvFlags::SERVER,
        ModuleType::ManagedApplicationModule | ModuleType::ApplicationModule => {
            opts.managed_client_envs()
        }
        ModuleType::OrdinaryApplicationModule => EnvFlags::THICK_CLIENT_ORDINARY,
        // The thick client of the managed application compiles these modules too.
        // There it is a client: in the client-server variant a common module that is
        // only `Server` is not visible and a `&НаСервере` method of the module is not
        // compiled, so the managed thick client is judged as in that variant. It is
        // added only for a configuration run as a managed application; the platform
        // also compiles them there in an `OrdinaryApplication` configuration, but
        // such a configuration is normally not run in that client.
        ModuleType::ObjectModule
        | ModuleType::ManagerModule
        | ModuleType::RecordSetModule
        | ModuleType::ValueManagerModule => {
            let mut env = EnvFlags::SERVER_SIDE;
            if opts.ordinary_app_support {
                env = env | EnvFlags::THICK_CLIENT_ORDINARY;
            }
            if opts.managed_run_mode {
                env = env | (opts.managed_client_envs() & EnvFlags::THICK_CLIENT_MANAGED);
            }
            env
        }
        ModuleType::SessionModule => EnvFlags::SERVER_SIDE,
        ModuleType::ExternalConnectionModule => EnvFlags::EXTERNAL_CONNECTION,
        ModuleType::HTTPServiceModule
        | ModuleType::WebServiceModule
        | ModuleType::IntegrationServiceModule => EnvFlags::SERVER,
        ModuleType::Unknown => EnvFlags::EMPTY,
    }
}

/// Environments a common module compiles into, from its metadata flags alone.
/// Unlike [`crate::compute_execution_context`], which collapses to a dispatch
/// verdict, this keeps the individual client kinds, because availability — not
/// naming or dispatch — is decided here.
///
/// `ClientOrdinaryApplication` always adds the ordinary thick client: where the
/// module exists is a fact of its metadata. Whether that client is *checked* is
/// decided by [`EnvOptions::checked_environments`], not here — otherwise a module
/// flagged for the ordinary thick client alone would look unknown, and a call to it
/// from code compiled in the managed thick client would go unreported.
pub fn common_module_env(cm: &bsl_metadata::CommonModule, opts: &EnvOptions) -> EnvFlags {
    let mut env = EnvFlags::EMPTY;
    if cm.is_server() || cm.is_server_call() {
        env = env | EnvFlags::SERVER;
    }
    if cm.is_external_connection() {
        env = env | EnvFlags::EXTERNAL_CONNECTION;
    }
    // `ServerCall` modules are *called from* the client but *run* on the
    // server, so client flags on them are not added here.
    if !cm.is_server_call() {
        if cm.is_client_managed_application() {
            env = env | opts.managed_client_envs();
        }
        if cm.is_client_ordinary_application() {
            env = env | EnvFlags::THICK_CLIENT_ORDINARY;
        }
    }
    env
}

/// Environments a compilation directive selects, as a mask to intersect with
/// the module's base set. `None` in a form/command module means the platform
/// default `&НаСервере`; elsewhere the module alone decides.
///
/// `&НаСервере` in an object-family module selects the server alone when the
/// external connection is checked: in the client-server variant that connection
/// does not compile such a method, and a call to it from code without a directive
/// fails there with "Процедура или функция с указанным именем не определена"
/// (checked live on 8.3.17 and 8.3.27). Without the external connection checked the
/// file variant's view is kept, where the method is compiled in that process too.
pub fn directive_env(
    kind: Option<AnnotationKind>,
    module_type: ModuleType,
    opts: &EnvOptions,
) -> EnvFlags {
    match kind {
        Some(AnnotationKind::AtClient) => opts.client_envs(),
        Some(AnnotationKind::AtServer | AnnotationKind::AtServerNoContext)
            if opts.external_connection_checked() && is_object_family(module_type) =>
        {
            EnvFlags::SERVER
        }
        Some(AnnotationKind::AtServer | AnnotationKind::AtServerNoContext) => opts.server_envs(),
        Some(AnnotationKind::AtClientAtServer | AnnotationKind::AtClientAtServerNoContext) => {
            opts.client_envs() | opts.server_envs()
        }
        // Weaving annotations carry no compilation directive of their own —
        // the effective directive comes from the intercepted base method.
        Some(
            AnnotationKind::Before
            | AnnotationKind::After
            | AnnotationKind::Instead
            | AnnotationKind::ChangeAndValidate
            | AnnotationKind::OnMethodExtensionErrorProhibitModifyModule
            | AnnotationKind::OnMethodExtensionErrorProhibitApplyExtension
            | AnnotationKind::OnMethodExtensionErrorDontWarn,
        ) => EnvFlags::ALL,
        None => match module_type {
            ModuleType::FormModule | ModuleType::CommandModule => opts.server_envs(),
            _ => EnvFlags::ALL,
        },
    }
}

/// Whether client code of a module of `module_type` may reach a server method of the
/// same module, as a form reaches its `&НаСервере` methods by a remote call. Not in
/// an object, manager, record set or value manager module: there a `&НаСервере`
/// method is simply not compiled in a client (checked live on 8.3.17 and 8.3.27).
pub fn local_server_call_is_remote(module_type: ModuleType) -> bool {
    !is_object_family(module_type)
}

/// An object, manager, record set or value manager module.
fn is_object_family(module_type: ModuleType) -> bool {
    matches!(
        module_type,
        ModuleType::ObjectModule
            | ModuleType::ManagerModule
            | ModuleType::RecordSetModule
            | ModuleType::ValueManagerModule
    )
}

/// Environment set of one method body: where the module runs, narrowed by the
/// method's compilation directive. Empty means unknown — skip availability
/// checks. `annotations` is the method's item-tree annotation slice; the
/// first compilation directive wins (more than one is itself a diagnostic,
/// see `SeveralCompilerDirectives`).
pub fn body_env(
    metadata: &ModuleMetadata,
    annotations: &[AnnotationKind],
    opts: &EnvOptions,
) -> EnvFlags {
    body_env_with_base(metadata, annotations, opts, module_base_env(metadata, opts))
}

/// [`body_env`] widened to every environment that may compile the body. Availability
/// checks need the narrow answer; the verdict "the platform compiles this nowhere"
/// needs this one, because a narrow model there silences a real finding.
pub fn possible_body_env(
    metadata: &ModuleMetadata,
    annotations: &[AnnotationKind],
    opts: &EnvOptions,
) -> EnvFlags {
    possible_body_env_with_base(metadata, annotations, opts, module_base_env(metadata, opts))
}

/// [`possible_body_env`] over a module base the caller already chose, e.g. the one of a
/// file's selected configuration context.
pub(crate) fn possible_body_env_with_base(
    metadata: &ModuleMetadata,
    annotations: &[AnnotationKind],
    opts: &EnvOptions,
    base: EnvFlags,
) -> EnvFlags {
    body_env_with_base(metadata, annotations, opts, widen_module_base_env(metadata, base))
}

pub(crate) fn body_env_with_base(
    metadata: &ModuleMetadata,
    annotations: &[AnnotationKind],
    opts: &EnvOptions,
    base: EnvFlags,
) -> EnvFlags {
    if base.is_empty() {
        return EnvFlags::EMPTY;
    }
    // A directive does not move a method of an ordinary form: `&НаСервере` there still
    // runs in a thick client, so neither it nor the form-module `&НаСервере`
    // default may narrow the environment.
    if metadata.is_ordinary_form_module() {
        return base;
    }
    let directive = annotations.iter().copied().find(is_compilation_directive);
    // A weaving-only interceptor (`&Вместо("…")` with no directive of its
    // own) inherits the intercepted method's directive, which is unknowable
    // here — so it must not fall into the form-module `&НаСервере` default.
    if directive.is_none() && annotations.iter().any(|a| !is_compilation_directive(a)) {
        return base;
    }
    base & directive_env(directive, metadata.module_type, opts)
}

/// Environment set of module-level code (top-level statements and variable
/// initializers), which never carries a directive.
pub fn module_code_env(metadata: &ModuleMetadata, opts: &EnvOptions) -> EnvFlags {
    module_base_env(metadata, opts)
}

/// [`module_code_env`] widened the way [`possible_body_env`] describes.
pub fn possible_module_code_env(metadata: &ModuleMetadata, opts: &EnvOptions) -> EnvFlags {
    widen_module_base_env(metadata, module_base_env(metadata, opts))
}

/// [`module_base_env`] plus what its model leaves out on purpose. A `ServerCall`
/// module is judged as running on the server only, which is right for the managed
/// clients but not for «Клиент (обычное приложение)»: vendor modules carrying both
/// flags hold client blocks written against the ordinary thick client's own API
/// (`ЭлементыФормы`), so that client does compile them. `base` is whatever module
/// environment applies (an empty one stays empty: the context is unknown).
pub(crate) fn widen_module_base_env(metadata: &ModuleMetadata, base: EnvFlags) -> EnvFlags {
    if base.is_empty() || metadata.module_type != ModuleType::CommonModule {
        return base;
    }
    match &metadata.common_module {
        Some(cm) if cm.is_server_call() && cm.is_client_ordinary_application() => {
            base | EnvFlags::THICK_CLIENT_ORDINARY
        }
        _ => base,
    }
}

/// [`body_env`] for a method of the item tree.
pub fn method_env(
    item_tree: &crate::item_tree::ItemTree,
    key: crate::MethodKey,
    metadata: &ModuleMetadata,
    opts: &EnvOptions,
) -> EnvFlags {
    let annotations: &[Annotation] = item_tree.method(key).map_or(&[], |m| m.annotations());
    let kinds: Vec<AnnotationKind> = annotations.iter().map(|a| a.kind).collect();
    body_env(metadata, &kinds, opts)
}

/// Full source range of a method of the item tree, for locating it inside
/// item-level preprocessor regions.
pub fn method_source_range(
    item_tree: &crate::item_tree::ItemTree,
    key: crate::MethodKey,
) -> Option<text_size::TextRange> {
    Some(item_tree.method(key)?.source_range())
}

/// Environment mask claimed by the `#Если` branches enclosing `range`, relative
/// to [`EnvFlags::ALL`]. Module-level preprocessor regions wrap whole method
/// definitions, so a method's body environment is its directive-derived set
/// intersected with this mask. An item outside any region keeps [`EnvFlags::ALL`];
/// branches whose condition is undecidable poison the whole chain (see
/// [`crate::preproc_condition::PreprocCondition::narrow_branch`]).
pub fn conditional_env(
    tree: &crate::conditional_tree::ConditionalTree,
    range: text_size::TextRange,
) -> EnvFlags {
    conditional_env_where(tree, |node| node.contains_range(range)).0
}

/// [`conditional_env`] together with the environments that may reach the
/// range but are not definitely admitted by every enclosing chain.
pub fn conditional_env_tracking(
    tree: &crate::conditional_tree::ConditionalTree,
    range: text_size::TextRange,
) -> (EnvFlags, EnvFlags) {
    let (definite, undecided, _) = conditional_env_where(tree, |node| node.contains_range(range));
    (definite, undecided)
}

/// [`conditional_env_tracking`] together with whether any enclosing `#Если` /
/// `#ИначеЕсли` condition is a boolean contradiction (`Сервер И Не Сервер`).
pub fn conditional_env_info(
    tree: &crate::conditional_tree::ConditionalTree,
    range: text_size::TextRange,
) -> (EnvFlags, EnvFlags, bool) {
    conditional_env_where(tree, |node| node.contains_range(range))
}

/// Like [`conditional_env_info`], also returning the environments compatible
/// with `Сервер = true` and `Сервер = false` respectively.
pub fn conditional_env_modes(
    tree: &crate::conditional_tree::ConditionalTree,
    range: text_size::TextRange,
) -> (EnvFlags, EnvFlags, bool, EnvFlags, EnvFlags) {
    let (definite, undecided, contradiction, modes) = declaration_envs(tree, range);
    let (all_st, all_sf) = initial_server_mode_envs(EnvFlags::ALL);
    (definite, undecided, contradiction, modes.possible[1] & all_st, modes.possible[0] & all_sf)
}

/// [`conditional_env`] for a cursor point, with half-open containment: the
/// position right after `#КонецЕсли` is already outside the chain.
pub fn conditional_env_at(
    tree: &crate::conditional_tree::ConditionalTree,
    offset: text_size::TextSize,
) -> EnvFlags {
    conditional_env_where(tree, |node| node.contains(offset)).0
}

/// Initial `(server_true, server_false)` masks for a given set of possible environments.
pub fn initial_server_mode_envs(possible: EnvFlags) -> (EnvFlags, EnvFlags) {
    const CAN_HAVE_SERVER_TRUE: EnvFlags = EnvFlags::SERVER
        .union(EnvFlags::THICK_CLIENT_MANAGED)
        .union(EnvFlags::THICK_CLIENT_ORDINARY)
        .union(EnvFlags::EXTERNAL_CONNECTION);
    (possible & CAN_HAVE_SERVER_TRUE, possible.without(EnvFlags::SERVER))
}

fn conditional_env_where(
    tree: &crate::conditional_tree::ConditionalTree,
    encloses: impl Fn(&text_size::TextRange) -> bool,
) -> (EnvFlags, EnvFlags, bool) {
    let (definite, undecided, contradiction, _, _) =
        conditional_env_for_node_full(tree, enclosing_node(tree, encloses), None, &mut || true)
            .unwrap_or((EnvFlags::EMPTY, EnvFlags::ALL, false, 0, MOBILE_ALL));
    (definite, undecided, contradiction)
}

fn enclosing_node(
    tree: &crate::conditional_tree::ConditionalTree,
    encloses: impl Fn(&text_size::TextRange) -> bool,
) -> Option<crate::conditional_tree::ConditionalIdx> {
    // The innermost enclosing node is the smallest containing range: an `If`
    // node's range covers its ElsIf/Else clauses, so depth alone cannot
    // distinguish the then-branch from a sibling clause.
    let mut node = None;
    let mut best_len = None;
    for (idx, data) in tree.conditionals() {
        if encloses(&data.range) {
            let len = data.range.len();
            if best_len.is_none_or(|best| len < best) {
                best_len = Some(len);
                node = Some(idx);
            }
        }
    }

    node
}

pub const MOBILE_APP_CLIENT: u8 = 1 << 0;
pub const MOBILE_APP_SERVER: u8 = 1 << 1;
pub const MOBILE_STANDALONE_SERVER: u8 = 1 << 2;
pub const MOBILE_SERVER: u8 = MOBILE_APP_SERVER | MOBILE_STANDALONE_SERVER;
pub const MOBILE_ALL: u8 = MOBILE_APP_CLIENT | MOBILE_SERVER;

pub(crate) const MOBILE_RUNTIMES: [(u8, PreprocSymbol); 3] = [
    (MOBILE_APP_CLIENT, PreprocSymbol::MobileAppClient),
    (MOBILE_APP_SERVER, PreprocSymbol::MobileAppServer),
    (MOBILE_STANDALONE_SERVER, PreprocSymbol::MobileStandaloneServer),
];

/// Full compilation-mode mask: `[server=false, server=true]` desktop/server
/// environments plus mobile runtimes (`MobileAppClient`, `MobileAppServer`,
/// `MobileStandaloneServer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompilationModes {
    pub desktop: [EnvFlags; 2],
    pub mobile: u8,
}

impl CompilationModes {
    pub const ALL: Self = Self { desktop: [EnvFlags::ALL; 2], mobile: MOBILE_ALL };
    pub const EMPTY: Self = Self { desktop: [EnvFlags::EMPTY; 2], mobile: 0 };

    pub const fn is_empty(self) -> bool {
        self.desktop[0].is_empty() && self.desktop[1].is_empty() && self.mobile == 0
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.desktop[0].intersects(other.desktop[0])
            || self.desktop[1].intersects(other.desktop[1])
            || (self.mobile & other.mobile) != 0
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self {
            desktop: [
                self.desktop[0].intersection(other.desktop[0]),
                self.desktop[1].intersection(other.desktop[1]),
            ],
            mobile: self.mobile & other.mobile,
        }
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            desktop: [
                self.desktop[0].union(other.desktop[0]),
                self.desktop[1].union(other.desktop[1]),
            ],
            mobile: self.mobile | other.mobile,
        }
    }

    pub const fn without(self, other: Self) -> Self {
        Self {
            desktop: [
                self.desktop[0].without(other.desktop[0]),
                self.desktop[1].without(other.desktop[1]),
            ],
            mobile: self.mobile & !other.mobile,
        }
    }
}

/// Definite and possible masks for client/server, file infobase, and mobile modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeEnvs {
    pub definite: [EnvFlags; 2],
    pub possible: [EnvFlags; 2],
    pub definite_mobile: u8,
    pub possible_mobile: u8,
}

impl ModeEnvs {
    pub const ALL: Self = Self {
        definite: [EnvFlags::ALL; 2],
        possible: [EnvFlags::ALL; 2],
        definite_mobile: MOBILE_ALL,
        possible_mobile: MOBILE_ALL,
    };

    /// Definite and possible compilation modes for a method across all platform
    /// runtimes, narrowed by its module type and compilation directives.
    pub fn method_modes(
        self,
        metadata: &ModuleMetadata,
        directives: &[AnnotationKind],
    ) -> (CompilationModes, CompilationModes) {
        let env = possible_body_env(metadata, directives, &EnvOptions::all_runtimes());
        self.narrow_by_env(env)
    }

    /// Definite and possible compilation modes for a module variable across all
    /// platform runtimes, narrowed by its module type and any compilation directive.
    pub fn variable_modes(
        self,
        metadata: &ModuleMetadata,
        directives: &[AnnotationKind],
    ) -> (CompilationModes, CompilationModes) {
        let opts = EnvOptions::all_runtimes();
        let env = if directives.iter().any(is_compilation_directive) {
            possible_body_env(metadata, directives, &opts)
        } else {
            possible_module_code_env(metadata, &opts)
        };
        self.narrow_by_env(env)
    }

    fn narrow_by_env(self, env: EnvFlags) -> (CompilationModes, CompilationModes) {
        let env = if env.is_empty() { EnvFlags::ALL } else { env };
        let (server_true, server_false) = initial_server_mode_envs(env);
        let mobile_base =
            match (env.intersects(EnvFlags::ALL_CLIENTS), env.intersects(EnvFlags::SERVER_SIDE)) {
                (false, true) => MOBILE_SERVER,
                (true, false) => MOBILE_APP_CLIENT,
                _ => MOBILE_ALL,
            };
        let definite = CompilationModes {
            desktop: [self.definite[0] & server_false, self.definite[1] & server_true],
            mobile: self.definite_mobile & mobile_base,
        };
        let possible = CompilationModes {
            desktop: [self.possible[0] & server_false, self.possible[1] & server_true],
            mobile: self.possible_mobile & mobile_base,
        };
        (definite, possible)
    }
}

pub(crate) fn declaration_envs(
    tree: &crate::conditional_tree::ConditionalTree,
    range: text_size::TextRange,
) -> (EnvFlags, EnvFlags, bool, ModeEnvs) {
    let node = enclosing_node(tree, |r| r.contains_range(range));
    let masks = |server| {
        conditional_env_for_node_full(tree, node, server, &mut || true).unwrap_or((
            EnvFlags::EMPTY,
            EnvFlags::ALL,
            false,
            0,
            MOBILE_ALL,
        ))
    };
    let (definite, undecided, contradiction, definite_mobile, possible_mobile) = masks(None);
    let modes = if undecided.is_empty() {
        ModeEnvs {
            definite: [definite; 2],
            possible: [definite; 2],
            definite_mobile,
            possible_mobile,
        }
    } else {
        let parts = [false, true].map(|server| masks(Some(server)));
        ModeEnvs {
            definite: parts.map(|p| p.0),
            possible: parts.map(|p| p.0 | p.1),
            definite_mobile,
            possible_mobile,
        }
    };
    (definite, undecided, contradiction, modes)
}

/// Environment of an already located conditional node. Callers that index the tree
/// once use this instead of rescanning every conditional per query.
pub fn conditional_env_for_node(
    tree: &crate::conditional_tree::ConditionalTree,
    node: Option<crate::conditional_tree::ConditionalIdx>,
) -> (EnvFlags, EnvFlags) {
    conditional_env_for_node_with_work(tree, node, &mut || true)
        .unwrap_or((EnvFlags::EMPTY, EnvFlags::ALL))
}

/// Bounded counterpart to [`conditional_env_for_node`]. `spend` is called for each
/// conditional node and each sibling branch inspected; `None` means the caller's
/// work budget was exhausted before the environment could be established.
pub fn conditional_env_for_node_with_work(
    tree: &crate::conditional_tree::ConditionalTree,
    node: Option<crate::conditional_tree::ConditionalIdx>,
    spend: &mut dyn FnMut() -> bool,
) -> Option<(EnvFlags, EnvFlags)> {
    let (definite, undecided, _, _, _) = conditional_env_for_node_full(tree, node, None, spend)?;
    Some((definite, undecided))
}

fn conditional_env_for_node_full(
    tree: &crate::conditional_tree::ConditionalTree,
    node: Option<crate::conditional_tree::ConditionalIdx>,
    server: Option<bool>,
    spend: &mut dyn FnMut() -> bool,
) -> Option<(EnvFlags, EnvFlags, bool, u8, u8)> {
    let mut env = EnvFlags::ALL;
    let mut possible = EnvFlags::ALL;
    let mut contradiction = false;
    let mut definite_mobile = MOBILE_ALL;
    let mut possible_mobile = MOBILE_ALL;
    let track_mobile = server.is_none();
    let mut cur = node;
    while let Some(idx) = cur {
        if !spend() {
            return None;
        }
        let chain_if = match tree.conditional(idx).kind {
            ConditionalKind::If => idx,
            // ElsIf/Else clauses always point at their chain's `If`.
            ConditionalKind::ElsIf | ConditionalKind::Else => match tree.parent(idx) {
                Some(parent) => parent,
                None => return Some((EnvFlags::EMPTY, EnvFlags::ALL, false, 0, MOBILE_ALL)),
            },
        };

        let mut remaining = EnvFlags::ALL;
        let mut possible_remaining = EnvFlags::ALL;
        let mut remaining_mobile = MOBILE_ALL;
        let mut possible_remaining_mobile = MOBILE_ALL;
        for branch in
            std::iter::once(chain_if).chain(tree.conditional(chain_if).siblings.iter().copied())
        {
            if !spend() {
                return None;
            }
            let data = tree.conditional(branch);
            let (
                branch_env,
                branch_possible,
                branch_contradiction,
                branch_def_mob,
                branch_poss_mob,
            ) = match data.kind {
                ConditionalKind::If | ConditionalKind::ElsIf => {
                    let condition = data
                        .condition_text
                        .as_deref()
                        .map_or(PreprocCondition::Unknown, PreprocCondition::parse);
                    let (def_mob, poss_mob) = if track_mobile {
                        eval_mobile_branch(
                            &condition,
                            &mut remaining_mobile,
                            &mut possible_remaining_mobile,
                        )
                    } else {
                        (0, 0)
                    };
                    (
                        condition.narrow_in_mode(&mut remaining, server),
                        condition.possible_in_mode(&mut possible_remaining, server),
                        track_mobile && condition.is_contradiction(),
                        def_mob,
                        poss_mob,
                    )
                }
                ConditionalKind::Else => (
                    remaining,
                    possible_remaining,
                    false,
                    remaining_mobile,
                    possible_remaining_mobile,
                ),
            };
            if branch == idx {
                env = env & branch_env;
                possible = possible & branch_possible;
                contradiction = contradiction || branch_contradiction;
                if track_mobile {
                    definite_mobile &= branch_def_mob;
                    possible_mobile &= branch_poss_mob;
                }
                break;
            }
        }
        cur = tree.parent(chain_if);
    }
    Some((env, possible.without(env), contradiction, definite_mobile, possible_mobile))
}

fn eval_mobile_branch(
    condition: &PreprocCondition,
    remaining: &mut u8,
    possible_remaining: &mut u8,
) -> (u8, u8) {
    let mut def = 0u8;
    let mut poss = 0u8;
    for (bit, runtime) in MOBILE_RUNTIMES {
        match condition.eval_mobile_app(runtime) {
            Some(true) => {
                def |= *remaining & bit;
                *remaining &= !bit;
                poss |= *possible_remaining & bit;
                *possible_remaining &= !bit;
            }
            Some(false) => {}
            None => {
                *remaining &= !bit;
                poss |= *possible_remaining & bit;
            }
        }
    }
    (def, poss)
}

fn is_compilation_directive(kind: &AnnotationKind) -> bool {
    matches!(
        kind,
        AnnotationKind::AtClient
            | AnnotationKind::AtServer
            | AnnotationKind::AtServerNoContext
            | AnnotationKind::AtClientAtServer
            | AnnotationKind::AtClientAtServerNoContext
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn form_metadata() -> ModuleMetadata {
        ModuleMetadata::unknown(ModuleType::FormModule)
    }

    fn common_metadata(cm: bsl_metadata::CommonModule) -> ModuleMetadata {
        let mut metadata = ModuleMetadata::unknown(ModuleType::CommonModule);
        metadata.execution_context = Some(crate::compute_execution_context(&cm));
        metadata.common_module = Some(Arc::new(cm));
        metadata
    }

    const CLIENTS: EnvFlags = EnvFlags(
        EnvFlags::THIN_CLIENT.0 | EnvFlags::WEB_CLIENT.0 | EnvFlags::THICK_CLIENT_MANAGED.0,
    );

    #[test]
    fn form_module_directives() {
        let opts = EnvOptions::default();
        let md = form_metadata();

        assert_eq!(body_env(&md, &[AnnotationKind::AtClient], &opts), CLIENTS);
        assert_eq!(body_env(&md, &[AnnotationKind::AtServer], &opts), EnvFlags::SERVER);
        assert_eq!(body_env(&md, &[AnnotationKind::AtServerNoContext], &opts), EnvFlags::SERVER);
        assert_eq!(
            body_env(&md, &[AnnotationKind::AtClientAtServer], &opts),
            CLIENTS | EnvFlags::SERVER
        );
        assert_eq!(
            body_env(&md, &[AnnotationKind::AtClientAtServerNoContext], &opts),
            CLIENTS | EnvFlags::SERVER
        );
    }

    #[test]
    fn form_module_without_directive_defaults_to_server() {
        let opts = EnvOptions::default();
        assert_eq!(body_env(&form_metadata(), &[], &opts), EnvFlags::SERVER);

        let cmd = ModuleMetadata::unknown(ModuleType::CommandModule);
        assert_eq!(body_env(&cmd, &[], &opts), EnvFlags::SERVER);
    }

    #[test]
    fn weaving_annotation_does_not_narrow() {
        let opts = EnvOptions::default();
        let md = form_metadata();
        assert_eq!(
            body_env(&md, &[AnnotationKind::Before, AnnotationKind::AtClient], &opts),
            CLIENTS
        );
        // Weaving-only: the interceptor inherits the base method's directive,
        // so nothing narrows — the whole module base stays.
        assert_eq!(body_env(&md, &[AnnotationKind::Instead], &opts), CLIENTS | EnvFlags::SERVER);
    }

    #[test]
    fn server_common_module() {
        let opts = EnvOptions::default();
        let cm = bsl_metadata::CommonModuleBuilder::default()
            .server(true)
            .external_connection(true)
            .build();
        let md = common_metadata(cm);
        assert_eq!(body_env(&md, &[], &opts), EnvFlags::SERVER_SIDE);
    }

    #[test]
    fn client_server_common_module() {
        let opts = EnvOptions::default();
        let cm = bsl_metadata::CommonModuleBuilder::default()
            .server(true)
            .client_managed_application(true)
            .build();
        let md = common_metadata(cm);
        assert_eq!(body_env(&md, &[], &opts), CLIENTS | EnvFlags::SERVER);
    }

    #[test]
    fn client_only_common_module() {
        let opts = EnvOptions::default();
        let cm =
            bsl_metadata::CommonModuleBuilder::default().client_managed_application(true).build();
        let md = common_metadata(cm);
        assert_eq!(body_env(&md, &[], &opts), CLIENTS);
    }

    #[test]
    fn server_call_module_runs_on_server_only() {
        let opts = EnvOptions::default();
        let cm = bsl_metadata::CommonModuleBuilder::default()
            .server(true)
            .server_call(true)
            .client_managed_application(true)
            .build();
        let md = common_metadata(cm);
        assert_eq!(body_env(&md, &[], &opts), EnvFlags::SERVER);
    }

    /// The checks keep judging a `ServerCall` module as server-only; only the verdict
    /// "compiled nowhere" counts the ordinary client the module is flagged for, and
    /// only that one (the managed clients stay out, as above).
    #[test]
    fn possible_env_of_a_server_call_module_adds_only_the_ordinary_client() {
        let opts = EnvOptions::default();
        let build = |ordinary: bool| {
            bsl_metadata::CommonModuleBuilder::default()
                .server(true)
                .server_call(true)
                .client_managed_application(true)
                .client_ordinary_application(ordinary)
                .build()
        };
        let with = common_metadata(build(true));
        assert_eq!(body_env(&with, &[], &opts), EnvFlags::SERVER);
        assert_eq!(
            possible_body_env(&with, &[], &opts),
            EnvFlags::SERVER | EnvFlags::THICK_CLIENT_ORDINARY
        );
        let without = common_metadata(build(false));
        assert_eq!(body_env(&without, &[], &opts), EnvFlags::SERVER);
        assert_eq!(possible_body_env(&without, &[], &opts), EnvFlags::SERVER);
    }

    #[test]
    fn ordinary_form_module_is_thick_client_only_whatever_the_directive() {
        let opts = EnvOptions::default();
        let thick = EnvFlags::THICK_CLIENT_ORDINARY | EnvFlags::THICK_CLIENT_MANAGED;
        let mut ordinary = ModuleMetadata::unknown(ModuleType::FormModule);
        ordinary.form = Some(Arc::new(bsl_metadata::Form::ordinary_without_dialog("Форма")));
        assert!(ordinary.is_ordinary_form_module());
        assert_eq!(module_base_env(&ordinary, &opts), thick);
        assert_eq!(module_code_env(&ordinary, &opts), thick);
        assert_eq!(body_env(&ordinary, &[], &opts), thick);
        for directive in [
            AnnotationKind::AtServer,
            AnnotationKind::AtServerNoContext,
            AnnotationKind::AtClient,
            AnnotationKind::AtClientAtServer,
        ] {
            assert_eq!(body_env(&ordinary, &[directive], &opts), thick, "{directive:?}");
        }

        // A managed form keeps the form-module default (`&НаСервере`) and its directives.
        let mut managed = ModuleMetadata::unknown(ModuleType::FormModule);
        managed.form = Some(Arc::new(bsl_metadata::Form::new(
            "Форма".to_string(),
            bsl_metadata::FormType::Managed,
            Default::default(),
        )));
        assert!(!managed.is_ordinary_form_module());
        assert_eq!(body_env(&managed, &[], &opts), EnvFlags::SERVER);
        assert_ne!(body_env(&managed, &[AnnotationKind::AtClient], &opts), EnvFlags::SERVER);
        // A form whose metadata could not be read stays as before.
        let unknown = ModuleMetadata::unknown(ModuleType::FormModule);
        assert!(!unknown.is_ordinary_form_module());
        assert_eq!(body_env(&unknown, &[], &opts), EnvFlags::SERVER);
    }

    /// The managed thick client opens an ordinary form only when the configuration
    /// allows ordinary forms in the managed application.
    #[test]
    fn ordinary_form_in_managed_thick_client_follows_the_configuration() {
        let mut ordinary = ModuleMetadata::unknown(ModuleType::FormModule);
        ordinary.form = Some(Arc::new(bsl_metadata::Form::ordinary_without_dialog("Форма")));
        let with =
            |flag| EnvOptions { ordinary_forms_in_managed_app: flag, ..EnvOptions::default() };
        let thick = EnvFlags::THICK_CLIENT_ORDINARY | EnvFlags::THICK_CLIENT_MANAGED;

        assert_eq!(body_env(&ordinary, &[], &with(None)), thick);
        assert_eq!(body_env(&ordinary, &[], &with(Some(true))), thick);
        assert_eq!(body_env(&ordinary, &[], &with(Some(false))), EnvFlags::THICK_CLIENT_ORDINARY);
        assert_eq!(
            body_env(&ordinary, &[AnnotationKind::AtClient], &with(Some(false))),
            EnvFlags::THICK_CLIENT_ORDINARY
        );
        assert_eq!(module_code_env(&ordinary, &with(Some(false))), EnvFlags::THICK_CLIENT_ORDINARY);

        // A managed form does not depend on the property.
        let managed = form_metadata();
        for flag in [None, Some(true), Some(false)] {
            assert_eq!(body_env(&managed, &[AnnotationKind::AtClient], &with(flag)), CLIENTS);
            assert_eq!(body_env(&managed, &[], &with(flag)), EnvFlags::SERVER);
        }
    }

    /// `ClientOrdinaryApplication` is where the module exists, whatever
    /// `ordinary_app_support` says; that option only decides what is checked.
    #[test]
    fn ordinary_client_flag_does_not_depend_on_the_option() {
        let server_and_ordinary = || {
            bsl_metadata::CommonModuleBuilder::default()
                .server(true)
                .client_ordinary_application(true)
                .build()
        };
        let ordinary_only = || {
            bsl_metadata::CommonModuleBuilder::default().client_ordinary_application(true).build()
        };
        let on = EnvOptions { ordinary_app_support: true, ..EnvOptions::default() };
        for opts in [EnvOptions::default(), on] {
            assert_eq!(
                body_env(&common_metadata(server_and_ordinary()), &[], &opts),
                EnvFlags::SERVER | EnvFlags::THICK_CLIENT_ORDINARY
            );
            let md = common_metadata(ordinary_only());
            assert_eq!(body_env(&md, &[], &opts), EnvFlags::THICK_CLIENT_ORDINARY);
            assert!(!md.compiles_nowhere());
        }
    }

    #[test]
    fn common_module_without_metadata_is_unknown() {
        let opts = EnvOptions::default();
        let md = ModuleMetadata::unknown(ModuleType::CommonModule);
        assert!(body_env(&md, &[], &opts).is_empty());

        let cm = bsl_metadata::CommonModuleBuilder::default().build();
        assert!(body_env(&common_metadata(cm), &[], &opts).is_empty());
    }

    #[test]
    fn directive_in_common_module_does_not_widen() {
        // A stray &НаКлиенте in a server-only common module must not make the
        // body client-capable: the module base wins on intersection.
        let opts = EnvOptions::default();
        let cm = bsl_metadata::CommonModuleBuilder::default().server(true).build();
        let md = common_metadata(cm);
        assert_eq!(body_env(&md, &[AnnotationKind::AtClient], &opts), EnvFlags::EMPTY);
    }

    #[test]
    fn object_family_modules_are_server_side() {
        let opts = EnvOptions::default();
        for ty in [
            ModuleType::ObjectModule,
            ModuleType::ManagerModule,
            ModuleType::RecordSetModule,
            ModuleType::ValueManagerModule,
        ] {
            let md = ModuleMetadata::unknown(ty);
            assert_eq!(body_env(&md, &[], &opts), EnvFlags::SERVER_SIDE, "{ty:?}");
        }

        let on = EnvOptions { ordinary_app_support: true, ..EnvOptions::default() };
        let md = ModuleMetadata::unknown(ModuleType::ObjectModule);
        assert_eq!(
            body_env(&md, &[], &on),
            EnvFlags::SERVER_SIDE | EnvFlags::THICK_CLIENT_ORDINARY
        );
    }

    /// A configuration run as a managed application compiles object-family modules in
    /// the managed thick client too; a `&НаСервере` method is then server-side only.
    #[test]
    fn object_family_modules_run_in_the_managed_thick_client_of_a_managed_configuration() {
        let managed = EnvOptions { managed_run_mode: true, ..EnvOptions::default() };
        let thick = EnvFlags::SERVER_SIDE | EnvFlags::THICK_CLIENT_MANAGED;
        for ty in [
            ModuleType::ObjectModule,
            ModuleType::ManagerModule,
            ModuleType::RecordSetModule,
            ModuleType::ValueManagerModule,
        ] {
            let md = ModuleMetadata::unknown(ty);
            assert_eq!(body_env(&md, &[], &managed), thick, "{ty:?}");
            assert_eq!(module_code_env(&md, &managed), thick, "{ty:?}");
            assert_eq!(
                body_env(&md, &[AnnotationKind::AtServer], &managed),
                EnvFlags::SERVER_SIDE,
                "{ty:?}"
            );
            assert_eq!(
                body_env(&md, &[AnnotationKind::AtClient], &managed),
                EnvFlags::THICK_CLIENT_MANAGED,
                "{ty:?}"
            );
            assert!(!local_server_call_is_remote(ty), "{ty:?}");
        }

        // Not without the managed thick client among the client environments.
        let without = EnvOptions {
            managed_run_mode: true,
            client_environments: EnvFlags::THIN_CLIENT | EnvFlags::WEB_CLIENT,
            ..EnvOptions::default()
        };
        let md = ModuleMetadata::unknown(ModuleType::ObjectModule);
        assert_eq!(body_env(&md, &[], &without), EnvFlags::SERVER_SIDE);

        // The ordinary thick client still follows `ordinary_app_support` alone.
        let both = EnvOptions {
            managed_run_mode: true,
            ordinary_app_support: true,
            ..EnvOptions::default()
        };
        assert_eq!(body_env(&md, &[], &both), thick | EnvFlags::THICK_CLIENT_ORDINARY);

        // Form, command and common modules keep the remote server call.
        for ty in [ModuleType::FormModule, ModuleType::CommandModule, ModuleType::CommonModule] {
            assert!(local_server_call_is_remote(ty), "{ty:?}");
        }
    }

    /// With the external connection checked, it is judged as in the client-server
    /// variant: a `&НаСервере` method of an object-family module leaves it, and a
    /// `ВызовСервера` common module is reachable from it.
    #[test]
    fn external_connection_is_judged_as_in_the_client_server_variant() {
        let checked = EnvOptions {
            checked_environments: EnvOptions::default().checked_environments
                | EnvFlags::EXTERNAL_CONNECTION,
            ..EnvOptions::default()
        };
        assert!(checked.external_connection_checked());
        assert!(!EnvOptions::default().external_connection_checked());
        for ty in [
            ModuleType::ObjectModule,
            ModuleType::ManagerModule,
            ModuleType::RecordSetModule,
            ModuleType::ValueManagerModule,
        ] {
            let md = ModuleMetadata::unknown(ty);
            for directive in [AnnotationKind::AtServer, AnnotationKind::AtServerNoContext] {
                assert_eq!(body_env(&md, &[directive], &checked), EnvFlags::SERVER, "{ty:?}");
                assert_eq!(
                    body_env(&md, &[directive], &EnvOptions::default()),
                    EnvFlags::SERVER_SIDE,
                    "{ty:?}: unchanged without the external connection checked"
                );
            }
            assert_eq!(body_env(&md, &[], &checked), EnvFlags::SERVER_SIDE, "{ty:?}");
        }
        // A form keeps `&НаСервере` on the server side as before.
        let form = ModuleMetadata::unknown(ModuleType::FormModule);
        assert_eq!(
            directive_env(Some(AnnotationKind::AtServer), form.module_type, &checked),
            EnvFlags::SERVER_SIDE
        );
        assert!(EnvFlags::SERVER_CALL_CALLERS.contains(EnvFlags::ALL_CLIENTS));
        assert!(EnvFlags::SERVER_CALL_CALLERS.contains(EnvFlags::EXTERNAL_CONNECTION));
        assert!(!EnvFlags::SERVER_CALL_CALLERS.intersects(EnvFlags::SERVER));
    }

    #[test]
    fn service_and_app_modules() {
        let opts = EnvOptions::default();
        for ty in [
            ModuleType::HTTPServiceModule,
            ModuleType::WebServiceModule,
            ModuleType::IntegrationServiceModule,
        ] {
            assert_eq!(
                body_env(&ModuleMetadata::unknown(ty), &[], &opts),
                EnvFlags::SERVER,
                "{ty:?}"
            );
        }
        assert_eq!(
            body_env(&ModuleMetadata::unknown(ModuleType::SessionModule), &[], &opts),
            EnvFlags::SERVER_SIDE
        );
        assert_eq!(
            body_env(&ModuleMetadata::unknown(ModuleType::ExternalConnectionModule), &[], &opts),
            EnvFlags::EXTERNAL_CONNECTION
        );
        assert_eq!(
            body_env(&ModuleMetadata::unknown(ModuleType::ManagedApplicationModule), &[], &opts),
            CLIENTS
        );
        assert_eq!(
            body_env(&ModuleMetadata::unknown(ModuleType::OrdinaryApplicationModule), &[], &opts),
            EnvFlags::THICK_CLIENT_ORDINARY
        );
        assert!(body_env(&ModuleMetadata::unknown(ModuleType::Unknown), &[], &opts).is_empty());
    }

    #[test]
    fn external_only_common_module() {
        let opts = EnvOptions::default();
        let cm = bsl_metadata::CommonModuleBuilder::default().external_connection(true).build();
        assert_eq!(body_env(&common_metadata(cm), &[], &opts), EnvFlags::EXTERNAL_CONNECTION);
    }

    #[test]
    fn server_call_without_server_flag_still_runs_on_server() {
        let opts = EnvOptions::default();
        let cm = bsl_metadata::CommonModuleBuilder::default().server_call(true).build();
        assert_eq!(body_env(&common_metadata(cm), &[], &opts), EnvFlags::SERVER);
    }

    #[test]
    fn application_modules_are_managed_clients() {
        let opts = EnvOptions::default();
        assert_eq!(
            body_env(&ModuleMetadata::unknown(ModuleType::ApplicationModule), &[], &opts),
            CLIENTS
        );
        // ordinary_app_support widens forms and object modules, but never the
        // managed-application module itself.
        let on = EnvOptions { ordinary_app_support: true, ..EnvOptions::default() };
        assert_eq!(
            body_env(&ModuleMetadata::unknown(ModuleType::ManagedApplicationModule), &[], &on),
            CLIENTS
        );
    }

    #[test]
    fn client_environments_config_is_masked() {
        // Stray non-client bits from config must not leak into client masks,
        // and the legacy thick client enters only via ordinary_app_support.
        let opts = EnvOptions {
            client_environments: EnvFlags::THIN_CLIENT
                | EnvFlags::SERVER
                | EnvFlags::EXTERNAL_CONNECTION
                | EnvFlags::THICK_CLIENT_ORDINARY,
            ..EnvOptions::default()
        };
        assert_eq!(opts.client_envs(), EnvFlags::THIN_CLIENT);

        let md = form_metadata();
        assert_eq!(body_env(&md, &[AnnotationKind::AtClient], &opts), EnvFlags::THIN_CLIENT);
    }

    #[test]
    fn mobile_client_opt_in() {
        let opts = EnvOptions {
            client_environments: EnvFlags::THIN_CLIENT
                | EnvFlags::WEB_CLIENT
                | EnvFlags::THICK_CLIENT_MANAGED
                | EnvFlags::MOBILE_CLIENT,
            ..EnvOptions::default()
        };
        let md = form_metadata();
        assert_eq!(
            body_env(&md, &[AnnotationKind::AtClient], &opts),
            CLIENTS | EnvFlags::MOBILE_CLIENT
        );
    }

    #[test]
    fn platform_context_conversion() {
        assert_eq!(EnvFlags::from_platform_context(None), EnvFlags::ALL);

        let ctx = bsl_platform::ContextAvailability {
            thick_client: true,
            thin_client: true,
            web_client: false,
            server: true,
            mobile_client: false,
            external_connection: true,
        };
        let env = EnvFlags::from_platform_context(Some(&ctx));
        assert_eq!(
            env,
            EnvFlags::THIN_CLIENT
                | EnvFlags::THICK_CLIENT_MANAGED
                | EnvFlags::THICK_CLIENT_ORDINARY
                | EnvFlags::SERVER
                | EnvFlags::EXTERNAL_CONNECTION
        );
        assert!(!env.contains(EnvFlags::WEB_CLIENT));

        let nowhere = bsl_platform::ContextAvailability {
            thick_client: false,
            thin_client: false,
            web_client: false,
            server: false,
            mobile_client: false,
            external_connection: false,
        };
        assert!(EnvFlags::from_platform_context(Some(&nowhere)).is_empty());
    }

    #[test]
    fn method_env_reads_item_tree_annotations() {
        let parse = parser::parse(
            "&НаКлиенте\nПроцедура Клиентская()\nКонецПроцедуры\n\
             &НаСервере\nПроцедура Серверная()\nКонецПроцедуры\n",
        );
        let item_tree = crate::item_tree::ItemTree::from_parse(&parse);
        let opts = EnvOptions::default();
        let md = form_metadata();
        let key = crate::MethodKey::first;
        assert_eq!(method_env(&item_tree, key("Клиентская"), &md, &opts), CLIENTS);
        assert_eq!(method_env(&item_tree, key("Серверная"), &md, &opts), EnvFlags::SERVER);
        // An unknown method behaves like "no directive".
        assert_eq!(method_env(&item_tree, key("Нет"), &md, &opts), EnvFlags::SERVER);
    }

    fn conditional_env_for(source: &str, method_idx: u32) -> EnvFlags {
        let parse = parser::parse(source);
        let item_tree = crate::item_tree::ItemTree::from_parse(&parse);
        let tree = crate::conditional_tree::lower_conditionals(&parse.syntax_node());
        let key = item_tree.methods().nth(method_idx as usize).expect("method must exist").key();
        let range = method_source_range(&item_tree, key).expect("method must exist");
        conditional_env(&tree, range)
    }

    #[test]
    fn conditional_env_outside_regions_keeps_all() {
        let env = conditional_env_for("Процедура П()\nКонецПроцедуры\n", 0);
        assert_eq!(env, EnvFlags::ALL);
    }

    #[test]
    fn conditional_env_narrows_guarded_method() {
        let env = conditional_env_for(
            "#Если НЕ ВебКлиент Тогда\nПроцедура П()\nКонецПроцедуры\n#КонецЕсли\n",
            0,
        );
        assert_eq!(env, EnvFlags::ALL.without(EnvFlags::WEB_CLIENT));
    }

    #[test]
    fn conditional_env_else_gets_complement() {
        let source = "#Если ВебКлиент Тогда\nПроцедура Веб()\nКонецПроцедуры\n\
                      #Иначе\nПроцедура НеВеб()\nКонецПроцедуры\n#КонецЕсли\n";
        assert_eq!(conditional_env_for(source, 0), EnvFlags::WEB_CLIENT);
        assert_eq!(conditional_env_for(source, 1), EnvFlags::ALL.without(EnvFlags::WEB_CLIENT));
    }

    #[test]
    fn conditional_env_elsif_chain_partitions() {
        let source = "#Если ВебКлиент Тогда\nПроцедура Веб()\nКонецПроцедуры\n\
                      #ИначеЕсли ТонкийКлиент Тогда\nПроцедура Тонкий()\nКонецПроцедуры\n\
                      #Иначе\nПроцедура Прочие()\nКонецПроцедуры\n#КонецЕсли\n";
        assert_eq!(conditional_env_for(source, 0), EnvFlags::WEB_CLIENT);
        assert_eq!(conditional_env_for(source, 1), EnvFlags::THIN_CLIENT);
        assert_eq!(
            conditional_env_for(source, 2),
            EnvFlags::ALL.without(EnvFlags::WEB_CLIENT | EnvFlags::THIN_CLIENT)
        );
    }

    #[test]
    fn conditional_env_nested_regions_intersect() {
        let env = conditional_env_for(
            "#Если Клиент Тогда\n#Если НЕ ВебКлиент Тогда\n\
             Процедура П()\nКонецПроцедуры\n#КонецЕсли\n#КонецЕсли\n",
            0,
        );
        assert!(!env.contains(EnvFlags::WEB_CLIENT));
        assert!(!env.contains(EnvFlags::SERVER));
        assert!(env.contains(EnvFlags::THIN_CLIENT));
    }

    #[test]
    fn conditional_env_undecidable_condition_poisons_chain() {
        let source = "#Если Линукс Тогда\nПроцедура А()\nКонецПроцедуры\n\
                      #Иначе\nПроцедура Б()\nКонецПроцедуры\n#КонецЕсли\n";
        assert_eq!(conditional_env_for(source, 0), EnvFlags::EMPTY);
        assert_eq!(conditional_env_for(source, 1), EnvFlags::EMPTY);
    }

    #[test]
    fn config_names_parse_bilingually_and_case_insensitively() {
        assert_eq!(EnvFlags::from_config_name("ВебКлиент"), Some(EnvFlags::WEB_CLIENT));
        assert_eq!(EnvFlags::from_config_name("webclient"), Some(EnvFlags::WEB_CLIENT));
        assert_eq!(EnvFlags::from_config_name("СЕРВЕР"), Some(EnvFlags::SERVER));
        assert_eq!(
            EnvFlags::from_config_name("ТолстыйКлиентУправляемоеПриложение"),
            Some(EnvFlags::THICK_CLIENT_MANAGED)
        );
        assert_eq!(EnvFlags::from_config_name("Линукс"), None);
    }

    /// Ответ на каждое написание реестра разобран поимённо, в обе стороны:
    /// и что принимается, и что нет.
    ///
    /// Таблица здесь, а не в реестре: реестр знает написания, а какие среды
    /// они выбирают — решение этого слоя, и его надо предъявить целиком.
    #[test]
    fn every_registry_spelling_has_a_decided_config_answer() {
        use syntax::preproc_symbols::PreprocSymbolId as Id;

        let expected = |id: Id| match id {
            Id::Server | Id::AtServer => Some(EnvFlags::SERVER),
            Id::Client | Id::AtClient => Some(EnvFlags::MANAGED_CLIENTS),
            Id::ThinClient => Some(EnvFlags::THIN_CLIENT),
            Id::WebClient => Some(EnvFlags::WEB_CLIENT),
            Id::MobileClient => Some(EnvFlags::MOBILE_CLIENT),
            Id::ThickClientManagedApplication => Some(EnvFlags::THICK_CLIENT_MANAGED),
            Id::ThickClientOrdinaryApplication => Some(EnvFlags::THICK_CLIENT_ORDINARY),
            Id::ExternalConnection => Some(EnvFlags::EXTERNAL_CONNECTION),
            // Отдельные среды исполнения, моделью не покрытые.
            Id::MobileAppClient | Id::MobileAppServer | Id::MobileStandaloneServer => None,
        };

        for &id in Id::ALL {
            for spelling in id.spellings() {
                assert_eq!(
                    EnvFlags::from_config_name(spelling),
                    expected(id),
                    "{spelling:?}: ответ конфигурации не тот"
                );
                assert_eq!(
                    EnvFlags::from_config_name(&spelling.to_uppercase()),
                    expected(id),
                    "{spelling:?}: регистр изменил ответ"
                );
            }
        }
    }

    /// `Клиент` не включает устаревший толстый клиент обычного приложения:
    /// тот входит в модель только собственным именем.
    #[test]
    fn client_names_the_managed_clients_only() {
        let clients = EnvFlags::from_config_name("Клиент").expect("Клиент — имя сред");
        assert_eq!(clients, EnvFlags::MANAGED_CLIENTS);
        assert!(!clients.contains(EnvFlags::THICK_CLIENT_ORDINARY));
        assert_eq!(EnvFlags::from_config_name("НаКлиенте"), Some(EnvFlags::MANAGED_CLIENTS));
        assert_eq!(EnvFlags::from_config_name("НаСервере"), Some(EnvFlags::SERVER));
        assert_eq!(
            EnvFlags::from_config_name("ТолстыйКлиентОбычноеПриложение"),
            Some(EnvFlags::THICK_CLIENT_ORDINARY)
        );
    }

    /// ОС-символы источника не имеют, и конфигурация их не принимает — тот
    /// же ответ, что у остальных потребителей реестра.
    #[test]
    fn os_symbols_are_not_configuration_environments() {
        for os in ["Linux", "Windows", "MacOS", "linux"] {
            assert_eq!(EnvFlags::from_config_name(os), None, "{os:?} принят как среда");
        }
    }

    /// Написание сравнивается по правилу лексера: `ſ` за `s` проходит.
    #[test]
    fn config_names_fold_case_the_way_the_lexer_does() {
        assert_eq!(EnvFlags::from_config_name("\u{17F}erver"), Some(EnvFlags::SERVER));
        assert_eq!(EnvFlags::from_config_name("\u{1C83}ервер"), Some(EnvFlags::SERVER));
        assert_eq!(EnvFlags::from_config_name("Thi\u{131}Client"), None);
    }

    #[test]
    fn set_operations_and_names() {
        let e = EnvFlags::SERVER | EnvFlags::WEB_CLIENT;
        assert!(e.contains(EnvFlags::SERVER));
        assert!(!e.contains(EnvFlags::THIN_CLIENT));
        assert!(e.intersects(EnvFlags::WEB_CLIENT));
        assert_eq!(e.without(EnvFlags::SERVER), EnvFlags::WEB_CLIENT);
        assert_eq!(e.iter().count(), 2);
        assert_eq!(EnvFlags::WEB_CLIENT.name_en(), "Web client");
        assert_eq!(EnvFlags::WEB_CLIENT.name_ru(), "Веб-клиент");
        assert_eq!(format!("{:?}", e), "EnvFlags(Web client|Server)");
        assert_eq!(format!("{:?}", EnvFlags::EMPTY), "EnvFlags()");
    }
}
