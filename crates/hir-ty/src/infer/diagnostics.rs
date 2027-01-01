use super::*;

/// What made the platform take the presentation of a reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefPresentationCause {
    /// `Строка(ссылка)`.
    Cast,
    /// `+` with a string operand.
    Concat,
    /// A platform global that prints its argument (`Сообщить`, `СтрШаблон`).
    Call { name: Name },
}

/// The implicit database operation a typed expression may perform in a loop body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplicitDatabaseReadKind {
    RefAttribute { field: Name },
    RefPresentation { cause: RefPresentationCause },
    ManagerFind { method: Name },
}

/// Why an argument count is refused more narrowly than the platform signature says: the project's
/// minimum platform predates the parameter that would take the extra argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgCountVersionLimit {
    pub parameter: smol_str::SmolStr,
    pub introduced: smol_str::SmolStr,
    pub minimum: bsl_platform::PlatformVersion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InferenceDiagnostic {
    /// A static performance candidate, not a count of SQL queries at runtime.
    ImplicitDatabaseRead {
        expr: ExprId,
        kind: ImplicitDatabaseReadKind,
    },

    UnresolvedName {
        expr: ExprId,
        name: Name,
    },

    UnresolvedMethodCall {
        expr: ExprId,
        receiver_name: Name,
        method_name: Name,
        kind: UnresolvedMethodKind,
    },

    /// A bare `Имя(...)` — no receiver — whose name is owned by nothing: not a
    /// method of this module, not a method of the module's implicit receiver, not
    /// an export of a global common or application module, not a platform global.
    /// Separate from [`InferenceDiagnostic::UnresolvedMethodCall`], which always
    /// names the receiver the method was looked for on; there is no receiver here.
    ///
    /// Reported only on the `Absent` verdict of the bare-name cascade, so a miss
    /// under any [`BareNameGap`] says nothing.
    UnresolvedBareCall {
        expr: ExprId,
        name: Name,
    },

    MismatchedArgCount {
        call_expr: ExprId,
        required_count: usize,
        total_count: usize,
        found: usize,
        /// Set when `total_count` was lowered by the project's minimum platform.
        version_limit: Option<ArgCountVersionLimit>,
    },

    TypeMismatch {
        expr: ExprId,
        expected: TypeId,
        actual: TypeId,
        from_doc_comment: bool,
    },

    /// Platform global `Тип(x)` / `Type(x)` called with a proven non-string argument,
    /// where `ТипЗнч(x)` / `TypeOf(x)` was intended instead.
    WrongTypeFunctionUsage {
        expr: ExprId,
        callee: ExprId,
        expected: TypeId,
        actual: TypeId,
        is_english: bool,
    },

    /// A known writable platform property rejects part of the assigned value's type.
    PropertyAssignmentTypeMismatch {
        expr: ExprId,
        expected: TypeId,
        actual: TypeId,
    },

    UnresolvedField {
        expr: ExprId,
        receiver_ty: TypeId,
        field_name: Name,
    },

    /// The string literal a platform function takes as a metadata path
    /// (`Тип("СправочникСсылка.X")`, `ПредопределенноеЗначение("Перечисление.X.Y")`,
    /// `ОткрытьФорму("Справочник.X.ФормаСписка")`) names an object or a predefined
    /// value the configuration does not have. `expr` is the literal itself.
    UnresolvedMetadataPath {
        expr: ExprId,
        missing: crate::metadata_path::MissingMetadata,
    },

    ReadOnlyPropertyAssignment {
        lhs: ExprId,
        receiver_ty: TypeId,
        field_name: Name,
    },

    /// Assignment to a bare Global-context property (`Справочники = …`). The
    /// platform refuses the write and declares no local, so the statement has no
    /// effect a reader could rely on — and the name keeps denoting the global.
    GlobalPropertyNotWritable {
        lhs: ExprId,
        name: Name,
    },

    /// Assignment `БлокироватьДляИзменения = Истина` (`LockForUpdate = True`) on a record set
    /// whose register(s) disable totals splitting (`EnableTotalsSplitting = false`).
    LockForUpdateWithoutTotalsSplitting {
        lhs: ExprId,
        registers: Vec<(bsl_metadata::MdoType, Name)>,
    },

    DeprecatedPlatformMember {
        expr: ExprId,
        type_name: Name,
        member_name: Name,
        is_property: bool,
    },

    RedundantAccessToObjectTwoLevel {
        expr: ExprId,
        module: Name,
    },

    MissedRequiredParameterCommonModule {
        expr: ExprId,
        callee: Name,
        module: Name,
        args: Vec<bool>,
    },

    /// A manager-module call missing a required parameter. Mirrors
    /// `MissedRequiredParameterCommonModule`: inference decides that the chain IS a
    /// manager call (which the ownership verdict settles), the adapter reads the
    /// signature and names what is missing.
    MissedRequiredParameterManagerModule {
        expr: ExprId,
        callee: Name,
        mdo_type: Name,
        mdo_name: Name,
        args: Vec<bool>,
    },

    /// `Справочники.Товары.Метод()` written INSIDE the manager module of `Товары`:
    /// the object is already the module's own, so the chain is a detour. Decided here
    /// and not in lowering, because it takes the ownership verdict — a module variable
    /// named `Справочники` makes the same three tokens something else entirely, and
    /// lowering cannot know that.
    RedundantAccessToObjectThreeLevel {
        expr: ExprId,
        mdo_type: Name,
        mdo_name: Name,
    },

    /// A resolved platform member the catalog dates later than the project's
    /// minimum platform release. A bare global call then breaks compilation of the
    /// module on that release («Процедура или функция с указанным именем не
    /// определена», checked live on 8.3.17); a member of a typed value is late-bound
    /// and fails when executed. Raised only when `min_platform_version` is set and
    /// the member's version is known.
    PlatformMemberNewerThanMinVersion {
        expr: ExprId,
        name: Name,
        introduced: bsl_platform::PlatformVersion,
        minimum: bsl_platform::PlatformVersion,
    },

    /// A platform name the configuration's compatibility mode hides: below
    /// `visible_from` the platform does not see it at all, whatever its release. A
    /// global then breaks compilation of the module («Процедура или функция с
    /// указанным именем не определена», «Переменная не определена»); the one hidden
    /// type member (`Запрос.ТребуемаяАктуальностьДанных`) fails when executed. Raised
    /// only when the mode is known (setting or `Configuration.xml`).
    PlatformMemberHiddenByCompatibilityMode {
        expr: ExprId,
        name: Name,
        mode: bsl_platform::PlatformVersion,
        visible_from: bsl_platform::PlatformVersion,
    },

    /// `Новый <Имя>` names a type the platform does not have. The platform
    /// refuses to compile the whole module on it («Тип не определен»). `expr` is
    /// the constructor expression.
    UnknownTypeInNew {
        expr: ExprId,
        name: Name,
    },

    /// A resolved platform member is not available in some of the execution
    /// environments this body runs in (`missing` — the EDT-style
    /// "[Web client]" qualifier set).
    UnavailableInEnvironment {
        expr: ExprId,
        name: Name,
        member_kind: EnvMemberKind,
        missing: hir_def::execution_env::EnvFlags,
    },

    /// User code (a common module or a same-module method) is called from an
    /// execution environment it is not compiled for: a server-only common
    /// module without `ВызовСервера` called from client code, or a
    /// `&НаКлиенте` form method called from server-side code.
    ModuleAccessibility {
        expr: ExprId,
        name: Name,
        callee_kind: EnvCalleeKind,
        missing: hir_def::execution_env::EnvFlags,
    },
    /// A call the security registry guards, already judged by who owns the
    /// name: a bare call only when nothing in the workspace shadows it, a
    /// qualified one only when the receiver is a declared owner. Platform types
    /// spell methods like the guarded ones without doing what they do, so the
    /// spelling alone never decides. The category travels as data — the
    /// diagnostic code is picked by the projection, not by this crate.
    GuardedCall {
        expr: ExprId,
        category: bsl_platform::security::Category,
    },
    /// A manager's search by a value written in the code. `callee` and `method` place the
    /// finding: it starts at the method name, not at the receiver.
    SearchByLiteral {
        expr: ExprId,
        callee: ExprId,
        method: Name,
    },
    /// A read of an implicit local that some executable path reaches with no
    /// assignment to it; `path` names what that path does.
    UninitializedRead {
        expr: ExprId,
        name: Name,
        path: UninitializedPath,
    },
}

/// The kind of path on which a read finds its variable unassigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UninitializedPath {
    /// The first pass of the enclosing loop: only assignments made on later
    /// passes reach the read.
    FirstIteration,
    /// The loop before the read may run zero times.
    LoopNotRun,
    /// A branch of an `Если` before the read assigns nothing.
    Branch,
    OtherPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvMemberKind {
    Method,
    Property,
    GlobalFunction,
    GlobalProperty,
    GlobalVariable,
    Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvCalleeKind {
    CommonModule,
    LocalMethod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedMethodKind {
    MethodNotFound,
    MethodNotExport,
    /// `ЭтотОбъект.Метод()` / `ЭтаФорма.Метод()` in a form module reaches a
    /// method of the module that is not exported: the platform exposes only
    /// exported methods through the self reference.
    SelfMethodNotExport,
    /// A body of the callee module exists but could not be read. Travels as a
    /// resolution outcome only: the call is left undiagnosed, because everything
    /// that could be said about it would be said about the wrong file.
    BodyUnread,
    ReceiverNotResolved,
    /// The receiver root is proven absent. IDE dispatch keeps this legacy
    /// fallback only while the replacement `UnresolvedName` rule is disabled.
    ReceiverNameAbsent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArgBinding {
    pub owner: DefWithBodyId,

    pub call_expr: ExprId,

    pub args: Vec<ExprId>,

    pub candidate: CandidateCallBinding,

    /// The call sits in a `#Если` branch no environment of the body compiles
    /// (`InferenceContext::in_dead_branch`). The binding still answers
    /// resolution readers; the argument judgement leaves it alone, because the
    /// platform drops such a branch before it could check a single argument.
    pub in_dead_branch: bool,
    /// The project's minimum platform release the candidates were judged against, if any.
    pub min_platform: Option<bsl_platform::PlatformVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateCallBinding {
    pub candidates: crate::call_resolution::CallCandidateSet,

    pub resolution: crate::call_resolution::CallResolution,
}
