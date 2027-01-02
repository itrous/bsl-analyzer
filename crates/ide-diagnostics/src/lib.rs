mod body;
mod body_context;
mod code;
mod config;
mod context;
pub mod docs;
mod effective;
mod hir_dispatch;
mod hir_inference_dispatch;
mod metadata;
mod metadata_dispatch;
mod parameters;
mod platform_body_checks;
mod query;
mod result;
mod runner;
mod scope_gate;
mod single_pass;
pub mod slab;
mod standalone_query;
mod standards;
mod suppression;
mod types;

pub mod common_module_helpers;
pub mod handlers;
pub mod sdbl_utils;
pub mod utils;

#[cfg(test)]
pub mod test_utils;

pub use body_context::BodyContext;
pub use code::DiagnosticCode;
pub use config::{DiagnosticsConfig, EffectiveMetadata, MetadataOverride};
pub use context::{AnalysisContext, DiagnosticsContext, FOREIGN_HANDLER_BINDINGS_READERS};
pub use handlers::get_metadata;
pub use metadata::{
    CleanCodeAttribute, DiagnosticCompatibilityMode, DiagnosticMetadata, DiagnosticScope,
    DiagnosticSeverityLevel, DiagnosticType, Impact, ImpactSeverity, MetadataTag, SoftwareQuality,
};
pub use parameters::{parameters_of, ParameterKind, RuleParameter};
pub use query::{
    file_diagnostics_query, file_diagnostics_result_query, method_diagnostics_query,
    method_line_diagnostics_query, module_code_diagnostics_query, set_diagnostics_lru_sweep_mode,
};
pub use result::{DiagnosticsCompleteness, DiagnosticsIncompleteReason, DiagnosticsResult};
pub use scope_gate::diagnostic_in_scope;
pub use slab::slab_verify_mismatches;
pub use standalone_query::{sdbl_query_codes, validate_query_text, METADATA_DEPENDENT_CODES};
pub use standards::{message_with_standards, standard_url, standards};
pub use types::{Diagnostic, DiagnosticOutput, DiagnosticTag, Fix, Severity, TextEdit};

/// The main configuration's vendor support map, for a project whose raw
/// `[diagnostics]` section asks for it (`CommentedCode.skipSupported`); `None`
/// otherwise, and when the configuration was never on support. An unreadable map
/// is reported once and leaves the setting without effect.
pub fn load_vendor_support(
    diagnostics: &serde_json::Value,
    configuration_root: Option<&std::path::Path>,
) -> Option<std::sync::Arc<bsl_metadata::VendorSupport>> {
    load_vendor_support_scoped(
        diagnostics,
        configuration_root,
        &stdx::path_exclusion::ExcludedPaths::default(),
    )
}

/// Same as [`load_vendor_support`], honouring `source.exclude_globs` via `exclusions`.
pub fn load_vendor_support_scoped(
    diagnostics: &serde_json::Value,
    configuration_root: Option<&std::path::Path>,
    exclusions: &stdx::path_exclusion::ExcludedPaths,
) -> Option<std::sync::Arc<bsl_metadata::VendorSupport>> {
    if !handlers::commented_code::vendor_support_requested(diagnostics) {
        return None;
    }
    let root = configuration_root?;
    let scoped = bsl_metadata::ScopedFs::new(exclusions);
    match bsl_metadata::VendorSupport::load_in(root, &scoped) {
        Ok(Some(support)) => {
            tracing::info!(root = %root.display(), records = support.len(), "loaded vendor support map");
            Some(std::sync::Arc::new(support))
        }
        Ok(None) => {
            tracing::info!(
                root = %root.display(),
                "no vendor support map: the configuration was never on support"
            );
            None
        }
        Err(error) => {
            tracing::warn!(
                root = %root.display(),
                "{error}; CommentedCode.skipSupported has no effect"
            );
            None
        }
    }
}

pub fn all_diagnostic_codes() -> impl Iterator<Item = DiagnosticCode> {
    use strum::IntoEnumIterator;
    DiagnosticCode::iter()
}

pub fn simple_hir_diagnostic<R>(
    code: DiagnosticCode,
    message: impl Into<String>,
    range: R,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<R>> {
    if ctx.is_disabled_with_metadata(code) {
        return None;
    }
    Some(Diagnostic {
        code,
        message: message.into(),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

use hir_dispatch::collect_module_hir_diagnostics;
use hir_inference_dispatch::collect_inference_diagnostics;
use metadata_dispatch::collect_metadata_diagnostics;
use runner::{
    collect_configuration_diagnostics, collect_dataflow_diagnostics, collect_item_tree_diagnostics,
    collect_line_diagnostics, collect_module_bodies_diagnostics, collect_sdbl_hir_diagnostics,
    collect_syntax_diagnostics,
};

/// Every collector's findings for one file, ordered and deduplicated — but NOT yet
/// the file's final answer.
///
/// Two later stages can still remove findings from this list, and both are owned by
/// [`apply_extension_merge`]: a paired base module can overturn the base-sensitive
/// layer wholesale, and one finding can supersede another. Applying supersession here
/// would be irreversible in exactly the case where the merge revises the winner — the
/// loser is already gone and nothing can bring it back — so the pipeline exit does it.
pub fn diagnostics(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let mut result = safe_collect("bodies", || body::bodies_via_provider(ctx));
    result.extend(safe_collect("slab", || slab::collect_slab_diagnostics(ctx)));
    result.extend(module_diagnostics(ctx));
    normalize_diagnostics(&mut result);
    result
}

/// The file-level checks: everything that reads the file's positional state
/// or more than one body at once. Recomputed with every revision of the
/// file, unlike the per-body checks it is assembled with.
pub(crate) fn module_diagnostics(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let mut result = Vec::new();

    // The fold is shared by several rules, and whichever asks first pays for all of it,
    // so the slow-collector log would blame that rule. Build it here, only where a reader
    // would have asked anyway: a reader is enabled and this is a form module.
    if ctx.config.any_enabled(FOREIGN_HANDLER_BINDINGS_READERS) {
        safe_collect("foreign_handler_bindings", || {
            if ctx.module_metadata().module_type == bsl_metadata::ModuleType::FormModule {
                let _ = ctx.workspace_foreign_handler_bindings();
            }
            Vec::new()
        });
    }

    result.extend(safe_collect("line", || collect_line_diagnostics(ctx)));

    result.extend(safe_collect("syntax", || collect_syntax_diagnostics(ctx)));

    result.extend(safe_collect("item_tree", || collect_item_tree_diagnostics(ctx)));
    result.extend(safe_collect("module_bodies", || collect_module_bodies_diagnostics(ctx)));

    result.extend(safe_collect("configuration", || collect_configuration_diagnostics(ctx)));

    result.extend(safe_collect("sdbl_hir", || collect_sdbl_hir_diagnostics(ctx)));

    result.extend(safe_collect("hir", || collect_module_hir_diagnostics(ctx)));

    result.extend(safe_collect("dataflow", || collect_dataflow_diagnostics(ctx)));

    result.extend(safe_collect("metadata", || collect_metadata_diagnostics(ctx)));

    result.extend(safe_collect("create_query_in_cycle", || {
        handlers::create_query_in_cycle::check(ctx)
    }));

    result
}

/// File diagnostics with `&ИзменениеИКонтроль` extension merging applied.
///
/// Runs the ordinary standalone pass, then — only for an extension module that pairs to a
/// base with a usable change-and-validate splice — adds inference and query diagnostics computed
/// against the spliced effective module, remapped to the `#Вставка` ranges the author
/// wrote. Copied-base inference false positives inside change-and-validate bodies (which
/// reference base-module siblings absent from the standalone ext file) are suppressed.
///
/// For every ordinary module — and every extension file without a usable change — this is
/// byte-identical to the standalone `diagnostics` pass (`effective_target` returns `None`).
///
/// With `config.defer_scope_line_gate` the answer is the file's complete finalized set: the
/// scope's file gate still applies, its line gate is left to the caller (see
/// [`apply_extension_merge`]).
pub fn file_diagnostics(
    db: &dyn ide_db::RootDatabase,
    file_id: vfs::FileId,
    config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    file_diagnostics_result(db, file_id, config).diagnostics
}

/// Compute finalized diagnostics with an explicit completeness status.
pub fn file_diagnostics_result(
    db: &dyn ide_db::RootDatabase,
    file_id: vfs::FileId,
    config: &DiagnosticsConfig,
) -> DiagnosticsResult {
    use base_db::{DiagnosticsConfigId, FileIdInput};
    let config_id = DiagnosticsConfigId::new(db, config.to_input());
    file_diagnostics_result_query(db, FileIdInput::new(db, file_id), config_id).as_ref().clone()
}

/// Completeness for a diagnostics pass assembled by a caller with its own provider.
/// The semantic projection is not queried when its owning rule is disabled.
pub fn diagnostics_completeness(
    db: &dyn ide_db::RootDatabase,
    file_id: vfs::FileId,
    config: &DiagnosticsConfig,
) -> DiagnosticsCompleteness {
    let notify = crate::result::notify_projection_completeness(config, || {
        let input = base_db::FileIdInput::new(db, file_id);
        let standalone_incomplete =
            hir::semantic_module_call_summary_query(db, input).notify_projection_incomplete;
        let effective_incomplete = ide_db::effective_target(db, file_id).is_some_and(|eid| {
            hir::semantic_module_call_summary_effective_query(db, eid).notify_projection_incomplete
        });
        let weaving_incomplete = ide_db::weaving_target(db, file_id).is_some_and(|wid| {
            hir::semantic_module_call_summary_weaving_query(db, wid).notify_projection_incomplete
        });
        standalone_incomplete || effective_incomplete || weaving_incomplete
    });
    if notify.incomplete_reason().is_some() {
        return notify;
    }
    if !config.any_enabled(&result::QUERY_TEXT_FLOW_CONSUMERS) {
        return DiagnosticsCompleteness::Complete;
    }
    let config_path_input = ide_db::configuration_path_for_file(db, file_id);
    let weaving = ide_db::weaving_target(db, file_id);
    let effective = ide_db::effective_target(db, file_id)
        .and_then(|eid| hir::effective_module_text(db, eid).map(|effmod| (eid, effmod)));
    if weaving.is_none() && effective.is_none() {
        let provider = ide_db::SalsaProvider::new(db, config_path_input);
        let ctx = DiagnosticsContext::new(config, file_id, &provider);
        if sdbl_utils::query_text_flow_incomplete(&ctx, None) {
            return DiagnosticsCompleteness::Incomplete {
                reason: DiagnosticsIncompleteReason::QueryTextFlow,
            };
        }
        return DiagnosticsCompleteness::Complete;
    }
    let root = db.parse(file_id).syntax_node();
    let cav_bodies = hir::cav_body_ranges(&root);
    let spliced_cav_bodies: Vec<_> = match &effective {
        Some((_, effmod)) => cav_bodies
            .iter()
            .copied()
            .filter(|body_range| effmod.segments.iter().any(|s| body_range.contains_range(s.ext)))
            .collect(),
        None => Vec::new(),
    };
    if let Some(wid) = weaving {
        let provider = ide_db::SalsaProvider::new(db, config_path_input).with_weaving(wid, file_id);
        let ctx = DiagnosticsContext::new(config, file_id, &provider);
        let mut outside_spliced = |range| !effective::range_inside_any(range, &spliced_cav_bodies);
        if sdbl_utils::query_text_flow_incomplete(&ctx, Some(&mut outside_spliced)) {
            return DiagnosticsCompleteness::Incomplete {
                reason: DiagnosticsIncompleteReason::QueryTextFlow,
            };
        }
    }
    if let Some((eid, effmod)) = effective {
        let provider =
            ide_db::SalsaProvider::new(db, config_path_input).with_effective(eid, file_id);
        let ctx = DiagnosticsContext::new(config, file_id, &provider);
        let mut inside_inserted = |range| {
            effmod
                .segments
                .iter()
                .any(|s| s.origin == hir::Origin::Inserted && s.effective.contains_range(range))
        };
        if sdbl_utils::query_text_flow_incomplete(&ctx, Some(&mut inside_inserted)) {
            return DiagnosticsCompleteness::Incomplete {
                reason: DiagnosticsIncompleteReason::QueryTextFlow,
            };
        }
    }
    DiagnosticsCompleteness::Complete
}

/// A file's final findings, and the ones its in-code directives hid.
#[derive(Debug, Clone, Default)]
pub struct MergedDiagnostics {
    pub reported: Vec<Diagnostic>,
    pub suppressed: Vec<Diagnostic>,
}

/// Augment a file's already-computed standalone diagnostics with the configuration-extension
/// merge, when `file_id` is an extension module paired to a base. Two complementary base-aware
/// passes supersede the standalone (base-blind) inference diagnostics: the *weaving* pass
/// re-infers the extension's own bodies with the base module as a same-module sibling fallback
/// (`&Вместо`/`&Перед`/`&После` interceptors and helpers), and the *effective* pass splices
/// `&ИзменениеИКонтроль` `#Вставка` code into the base and remaps its diagnostics back. For
/// every other file this returns `standalone` unchanged.
///
/// Factored out of [`file_diagnostics`] so the batch CLI (which builds its provider
/// `with_file_set` and a run-global configuration path) can reuse the exact same merge while
/// keeping its own standalone provider construction — pass the same `config_path_input` and
/// `file_set` the standalone pass used so the effective pass resolves metadata/cross-module
/// context identically.
///
/// Both exits end in the one finalization, so what this returns is final: nothing after it
/// adds, supersedes, suppresses or deduplicates a finding. With
/// `config.defer_scope_line_gate` it is the file's complete set, findings on lines outside
/// the scope included — the input a baseline classifier must see whole, since it numbers the
/// file's repeated findings. The caller then keeps only the findings
/// [`diagnostic_in_scope`] admits, after the numbers are fixed.
pub fn apply_extension_merge<'db>(
    db: &'db dyn ide_db::RootDatabase,
    file_id: vfs::FileId,
    config: &DiagnosticsConfig,
    config_path_input: Option<ide_db::metadata::ConfigurationPathInput<'db>>,
    file_set: Option<&'db vfs::file_set::FileSet>,
    standalone: Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    apply_extension_merge_with_suppressed(
        db,
        file_id,
        config,
        config_path_input,
        file_set,
        standalone,
    )
    .reported
}

/// [`apply_extension_merge`] that also returns the findings in-code directives hid, for a
/// report that has to count or mark them. They passed the same steps as the reported ones, so
/// with `config.defer_scope_line_gate` the caller applies [`diagnostic_in_scope`] to both.
pub fn apply_extension_merge_with_suppressed<'db>(
    db: &'db dyn ide_db::RootDatabase,
    file_id: vfs::FileId,
    config: &DiagnosticsConfig,
    config_path_input: Option<ide_db::metadata::ConfigurationPathInput<'db>>,
    file_set: Option<&'db vfs::file_set::FileSet>,
    mut standalone: Vec<Diagnostic>,
) -> MergedDiagnostics {
    let weaving = ide_db::weaving_target(db, file_id);
    let effective = ide_db::effective_target(db, file_id)
        .and_then(|eid| hir::effective_module_text(db, eid).map(|effmod| (eid, effmod)));

    // Ordinary module (and any extension file with no resolvable base): byte-identical to the
    // standalone pass, minus any in-code suppression directives.
    if weaving.is_none() && effective.is_none() {
        let suppressed = finalize_diagnostics(db, file_id, config, file_set, &mut standalone);
        return MergedDiagnostics { reported: standalone, suppressed };
    }

    let root = db.parse(file_id).syntax_node();
    // `&ИзменениеИКонтроль` method bodies: copied-base statements reference base siblings;
    // owned by the effective pass (remapped to `#Вставка`), so excluded from the weaving pass.
    let cav_bodies = hir::cav_body_ranges(&root);
    let spliced_cav_bodies: Vec<_> = match &effective {
        Some((_, effmod)) => cav_bodies
            .iter()
            .copied()
            .filter(|body_range| effmod.segments.iter().any(|s| body_range.contains_range(s.ext)))
            .collect(),
        None => Vec::new(),
    };

    // Strip the standalone BASE-SENSITIVE diagnostics by IDENTITY, recomputed on the same
    // provider the caller used. Removing by identity — not by `DiagnosticCode` — is essential:
    // some codes (e.g. `RedundantAccessToObject`, emitted both by the syntactic `ЭтотОбъект.X`
    // lowering check AND by the inference two-level check) also reach this list from non-
    // base-sensitive collectors, and those must survive. The base-aware passes below republish
    // exactly the layer stripped here. Queries inside change-and-validate bodies also belong
    // to the effective pass; ordinary queries keep their standalone diagnostics.
    let std_provider = ide_db::SalsaProvider::with_file_set(db, config_path_input, file_set);
    let std_ctx = DiagnosticsContext::new(config, file_id, &std_provider);
    let mut std_base_sensitive =
        safe_collect("merge:standalone_base_sensitive", || collect_base_sensitive(&std_ctx));
    if effective.is_some() {
        let mut standalone_sdbl =
            safe_collect("merge:standalone_sdbl", || collect_sdbl_hir_diagnostics(&std_ctx));
        standalone_sdbl.extend(safe_collect("merge:standalone_body_sdbl", || {
            collect_body_sdbl_diagnostics(&std_ctx)
        }));
        std_base_sensitive.extend(standalone_sdbl.into_iter().filter(|diagnostic| {
            // Already collected by `collect_base_sensitive`; skip here to avoid
            // double-stripping it from `standalone`.
            !result::QUERY_TEXT_FLOW_CONSUMERS.contains(&diagnostic.code)
                && effective::range_inside_any(diagnostic.range, &cav_bodies)
        }));
    }
    standalone.retain(|d| match std_base_sensitive.iter().position(|s| s == d) {
        Some(pos) => {
            std_base_sensitive.swap_remove(pos);
            false
        }
        None => true,
    });

    // Weaving pass: re-infer the extension's own bodies with the paired base module as a
    // same-module sibling fallback. `infer_weaving` is equivalent to standalone inference
    // except where a base sibling resolves — `weaving_base` feeds only purely-additive
    // resolution sites (resolver `base_fallback` + the bare-call site), so every difference is
    // a legitimate base-sibling resolution and its downstream type cascade, never a spurious
    // one. Adopt it everywhere except change-and-validate bodies (the effective pass owns
    // those). Only base-sensitive collectors run (they read `infer` + `module_bodies`, both
    // ext-native here → one coherent source map).
    if let Some(wid) = weaving {
        let w_provider = ide_db::SalsaProvider::with_file_set(db, config_path_input, file_set)
            .with_weaving(wid, file_id);
        let w_ctx = DiagnosticsContext::new(config, file_id, &w_provider);
        let mut w_base_sensitive =
            safe_collect("merge:weaving_base_sensitive", || collect_base_sensitive(&w_ctx));
        w_base_sensitive.retain(|d| {
            if result::QUERY_TEXT_FLOW_CONSUMERS.contains(&d.code)
                || matches!(
                    d.code,
                    DiagnosticCode::SelfAssign
                        | DiagnosticCode::QueryParameterNotSet
                        | DiagnosticCode::UsingObjectNotAvailableUnix
                        | DiagnosticCode::UseSystemInformation
                        | DiagnosticCode::DeprecatedPlatformApi
                        | DiagnosticCode::CodeAfterAsyncCall
                        | DiagnosticCode::FormContextShadowing
                )
            {
                !effective::range_inside_any(d.range, &spliced_cav_bodies)
            } else {
                !effective::range_inside_any(d.range, &cav_bodies)
            }
        });
        standalone.extend(w_base_sensitive);

        // Structural applicability check: every `&Вместо`/`&Перед`/`&После` interceptor must
        // declare the same signature as the base method it weaves onto. Independent of the
        // overlay resolver — compares the extension's own symbols against the base module's.
        let weaving_checks = config.any_enabled(runner::WEAVING_DIAGNOSTICS);
        let data_exchange = !config.is_disabled(DiagnosticCode::DataExchangeLoading);
        if weaving_checks || data_exchange {
            let base_module = hir::ModuleId::new(wid.base_file(db));
            let base_symbols = std_ctx.symbol_tree_for(base_module);
            if weaving_checks {
                standalone.extend(safe_collect("merge:weaving_signature", || {
                    handlers::weaving_signature_mismatch::check(&std_ctx, &base_symbols)
                }));
                standalone.extend(safe_collect("merge:weaving_annotation", || {
                    handlers::weaving_annotation_not_applicable::check(&std_ctx, &base_symbols)
                }));
                standalone.extend(safe_collect("merge:extension_visible_mode", || {
                    handlers::extension_method_visible_mode::check(
                        &std_ctx,
                        base_module,
                        &base_symbols,
                    )
                }));
            }
            // An interceptor is judged by the base handler it targets, which only the
            // pairing knows; the standalone pass skips it.
            standalone.extend(safe_collect("merge:data_exchange_interceptors", || {
                handlers::data_exchange_loading::check_interceptors(&std_ctx, &base_symbols)
            }));
        }
    }

    // Effective pass: the `&ИзменениеИКонтроль` `#Вставка` code spliced into the base module,
    // its diagnostics remapped from effective-text coordinates back to the extension source.
    if let Some((eid, effmod)) = effective {
        let eff_provider = ide_db::SalsaProvider::with_file_set(db, config_path_input, file_set)
            .with_effective(eid, file_id);
        let eff_ctx = DiagnosticsContext::new(config, file_id, &eff_provider);
        let mut eff_base_sensitive =
            safe_collect("merge:effective_base_sensitive", || collect_base_sensitive(&eff_ctx));
        eff_base_sensitive.extend(
            safe_collect("merge:effective_sdbl", || collect_sdbl_hir_diagnostics(&eff_ctx))
                .into_iter()
                // Already collected by `collect_base_sensitive`; skip here to avoid duplicates.
                .filter(|diagnostic| !result::QUERY_TEXT_FLOW_CONSUMERS.contains(&diagnostic.code)),
        );
        eff_base_sensitive.extend(safe_collect("merge:effective_body_sdbl", || {
            collect_body_sdbl_diagnostics(&eff_ctx)
        }));
        // A directive of the effective text may stand in the base module, where the finalizer
        // does not look: what it hides is kept only if the extension's own directive hides it too.
        let eff_directives = suppression::SuppressionLookup::of(&eff_ctx);
        let (hidden, visible): (Vec<_>, Vec<_>) = eff_base_sensitive.into_iter().partition(|d| {
            d.code == DiagnosticCode::CreateQueryInCycle
                && eff_directives.is_suppressed(d.range.start(), d.code)
        });
        standalone.extend(effective::remap_inserted(visible, &effmod.segments));
        if !hidden.is_empty() {
            let own_directives = suppression::SuppressionLookup::of(&std_ctx);
            standalone.extend(
                effective::remap_inserted(hidden, &effmod.segments)
                    .into_iter()
                    .filter(|d| own_directives.is_suppressed(d.range.start(), d.code)),
            );
        }
        // Already on the extension method's name, so not remapped.
        standalone.extend(safe_collect("merge:data_exchange_change_and_validate", || {
            handlers::data_exchange_loading::check_change_and_validate(&eff_ctx, &std_ctx)
        }));
    }

    let suppressed = finalize_diagnostics(db, file_id, config, file_set, &mut standalone);
    MergedDiagnostics { reported: standalone, suppressed }
}

/// The single finalization sequence every surface reaches its answer through: both exits
/// of [`apply_extension_merge`] call this one body, so a fifth filter cannot be added to
/// one branch and forgotten in the other.
///
/// The four steps and why they stand in this order:
///
/// 1. [`supersede_dominated`] — precision, not policy: it decides what the computed set
///    *is*, dropping an imprecise account (`SelfAssign`) contradicted by the precise one
///    on the same statement (`GlobalPropertyNotWritable`). The two filters that follow
///    hide findings the user asked to stop seeing; the pair's choice is already made
///    before any of them runs, so hiding the winner later cannot swap the pair around —
///    pinned in `global_property_not_writable::tests` (suppression) and
///    `scope_gate::tests` (the line gate).
/// 2. [`scope_gate::apply`] — the source-scope policy: findings on unchanged lines do
///    not survive. It only removes, so for source diagnostics it commutes with the step
///    below; its position here is decided by what that step *adds*, not by what it
///    removes. Skipped under `config.defer_scope_line_gate`, and only this step: the
///    caller classifies the complete set against its baseline and applies the same rule
///    ([`diagnostic_in_scope`]) afterwards, which spares the metas of step 3 explicitly.
///    The file gate above it is never deferred.
/// 3. [`suppression::apply`] — the inline-directive policy and the suppression module's
///    own meta-diagnostics. The metas report a broken directive, not a code line, and
///    are protected from directives and from the baseline; the gate must not cut them
///    either, so they are born after it (github#61). Running the gate first is what
///    keeps them out of its reach — swapping these two steps drops a typo'd directive on
///    an unchanged line again, and `scope_gate::tests` pins that.
/// 4. [`normalize_diagnostics`] — the deterministic order. Last, so it sees every
///    producer's output, including the metas added in step 3.
///
/// A configuration without quick fixes then drops the fixes producers still attached;
/// none of the steps reads them, so the findings themselves stay as they are.
///
/// Returns the findings step 3 hid, in the same order and form.
fn finalize_diagnostics(
    db: &dyn ide_db::RootDatabase,
    file_id: vfs::FileId,
    config: &DiagnosticsConfig,
    file_set: Option<&vfs::file_set::FileSet>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    // Callers file-gate before computing anything, but the metas of step 3 are born after
    // the line gate, so the finalization re-checks it itself rather than trust every caller.
    if !scope_gate::file_in_scope(db, file_set, file_id, config) {
        diagnostics.clear();
        return Vec::new();
    }
    supersede_dominated(diagnostics);
    if !config.defer_scope_line_gate {
        scope_gate::apply(db, file_set, file_id, config, diagnostics);
    }
    let mut suppressed = suppression::apply(db, file_id, config, diagnostics);
    normalize_diagnostics(diagnostics);
    normalize_diagnostics(&mut suppressed);
    if !config.quick_fixes {
        diagnostics
            .iter_mut()
            .chain(&mut suppressed)
            .for_each(|diagnostic| diagnostic.fixes.clear());
    }
    suppressed
}

/// Body-level SDBL diagnostics that must be stripped from standalone `&ИзменениеИКонтроль`
/// bodies and recomputed against the spliced effective module.
fn collect_body_sdbl_diagnostics(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let check_param_source =
        !ctx.is_disabled_with_metadata(DiagnosticCode::QueryParameterSourceWithoutInto);
    let check_totals = !ctx.is_disabled_with_metadata(DiagnosticCode::QueryTotalsInValueTableInto);
    if !check_param_source && !check_totals {
        return Vec::new();
    }
    let sdbl = ctx.sdbl_hir_in_file();
    if sdbl.is_empty() {
        return Vec::new();
    }
    let owners: rustc_hash::FxHashSet<hir::DefWithBodyId> =
        sdbl.iter().map(|(id, _)| id.owner).collect();
    body::for_each_body_context_matching(
        ctx,
        |owner| owners.contains(&owner),
        |body_ctx, acc| {
            if check_param_source {
                handlers::query_parameter_source_without_into::check_body(body_ctx, acc);
            }
            if check_totals {
                handlers::query_totals_in_value_table_into::check_body(body_ctx, acc);
            }
        },
    )
}

/// The layer a paired base module can overturn, and therefore the layer every
/// base-aware pass recomputes in full.
///
/// Inference is the obvious member. The dead-store check joins it not because it is
/// an inference diagnostic, but because it asks inference the one question the base
/// changes the answer to: whether a write to a metadata-collection name declares a
/// local at all, or is refused as a write to the Global context. A collector that
/// starts consulting `ctx.infer()` belongs here — one that does not must stay out,
/// or the merge would strip a finding no base-aware pass republishes.
fn collect_base_sensitive(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let mut result = collect_inference_diagnostics(ctx);
    // Argument diagnostics (`MismatchedArgCount`, `TypeMismatch`, `WrongTypeFunctionUsage`, etc.)
    // depend on call resolution, which a paired base module can shadow or retype.
    result.extend(body::for_each_body_context(
        ctx,
        hir_inference_dispatch::collect_body_arg_diagnostics,
    ));
    result.extend(handlers::missing_notify_handler::check(ctx));
    result.extend(handlers::unused_local_variable::check(ctx));
    if !ctx.is_disabled_with_metadata(DiagnosticCode::UnusedLocalVariable) {
        result
            .extend(body::for_each_body_context(ctx, handlers::unused_local_variable::check_body));
    }
    result.extend(handlers::create_query_in_cycle::check(ctx));
    // The base can shadow a platform call even when the extension alone cannot.
    if !ctx.is_disabled_with_metadata(DiagnosticCode::TypeNameComparedAsText) {
        result.extend(body::for_each_body_context(
            ctx,
            handlers::type_name_compared_as_text::check_body,
        ));
    }
    if !ctx.is_disabled_with_metadata(DiagnosticCode::NonRecommendedPlatformMethod) {
        result.extend(body::for_each_body_context(
            ctx,
            handlers::non_recommended_platform_method::check_body,
        ));
    }
    if !ctx.is_disabled_with_metadata(DiagnosticCode::UnionMemberPartiallyAvailable) {
        result.extend(body::for_each_body_context(
            ctx,
            handlers::union_member_partially_available::check_body,
        ));
    }
    if !ctx.is_disabled_with_metadata(DiagnosticCode::NonIndexableTypeAccess) {
        result.extend(body::for_each_body_context(
            ctx,
            handlers::non_indexable_type_access::check_body,
        ));
    }
    // The base can shadow `Тип`/`Type` inside `Тип("...")` / `Новый(Тип("..."))` and
    // narrow compilation modes for `CodeAfterAsyncCall` in interceptors / `#Вставка`.
    if !ctx.is_disabled_with_metadata(DiagnosticCode::UsingObjectNotAvailableUnix)
        || !ctx.is_disabled_with_metadata(DiagnosticCode::UseSystemInformation)
        || !ctx.is_disabled_with_metadata(DiagnosticCode::DeprecatedPlatformApi)
        || !ctx.is_disabled_with_metadata(DiagnosticCode::CodeAfterAsyncCall)
    {
        result.extend(body::for_each_body_context(
            ctx,
            platform_body_checks::collect_body_base_sensitive_platform_diagnostics,
        ));
    }
    // A type comment `// см. Функция` in an extension body can reference a function defined only
    // in the paired base module.
    if !ctx.is_disabled_with_metadata(DiagnosticCode::SelfAssign) {
        result.extend(body::for_each_body_context(ctx, handlers::self_assign::check_body));
    }
    // A weaving interceptor without its own directive inherits `&НаСервереБезКонтекста` /
    // `&НаКлиентеНаСервереБезКонтекста` from the base method it targets.
    if !ctx.is_disabled_with_metadata(DiagnosticCode::FormContextShadowing) {
        result
            .extend(body::for_each_body_context(ctx, handlers::form_context_shadowing::check_body));
    }
    // Base-module variables and attributes determine whether an assignment declares a local `Запрос`.
    if !ctx.is_disabled_with_metadata(DiagnosticCode::QueryParameterNotSet) {
        result.extend(body::for_each_body_context(
            ctx,
            handlers::query_parameter_not_set::check_body,
        ));
    }
    result.extend(handlers::incorrect_use_like_in_query::check(ctx));
    result.extend(handlers::chained_in_predicate_in_query::check(ctx));
    result.extend(handlers::query_for_update_under_managed_locks::check(ctx));
    result
}

fn safe_collect(name: &str, f: impl FnOnce() -> Vec<Diagnostic>) -> Vec<Diagnostic> {
    let start = std::time::Instant::now();
    tracing::debug!(collector = name, "collector started");
    let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(diags) => diags,
        Err(e) => {
            if e.is::<salsa::Cancelled>() {
                std::panic::resume_unwind(e);
            }
            let msg = if let Some(s) = e.downcast_ref::<&'static str>() {
                (*s).to_owned()
            } else if let Some(s) = e.downcast_ref::<String>() {
                s.clone()
            } else {
                format!("<non-string panic payload: {e:?}>")
            };
            tracing::warn!(collector = name, panic = %msg, "collector panicked");
            Vec::new()
        }
    };
    let elapsed = start.elapsed();
    if elapsed.as_millis() > 100 {
        tracing::info!(
            collector = name,
            elapsed_ms = elapsed.as_millis() as u64,
            diags = result.len(),
            "Slow collector"
        );
    }
    result
}

/// Deduplicates dominated findings and puts the result into a canonical total order.
///
/// Several handlers group findings in hash collections whose iteration order varies
/// run to run; sorting once here makes every consumer (LSP publish, CLI reporters,
/// SARIF baselines compared byte-for-byte) deterministic without each handler having
/// to enforce its own emit order.
/// Pairs `(superseded, by)`: the second finding is the precise account of the same
/// statement, so the first — reported by a syntactic check that cannot know better —
/// is dropped when it spans the winner.
///
/// `Справочники = Справочники` is refused by the platform outright, and saying in the
/// same breath that a VARIABLE is assigned to itself contradicts the finding that no
/// variable is created at all.
const SUPERSEDED_ON_THE_SAME_STATEMENT: &[(DiagnosticCode, DiagnosticCode)] =
    &[(DiagnosticCode::SelfAssign, DiagnosticCode::GlobalPropertyNotWritable)];

/// Drop findings that a more precise finding on the same statement or call supersedes.
///
/// Runs at the pipeline exit and nowhere else: the winner may be a base-sensitive
/// diagnostic that a paired base module later withdraws, and a loser dropped before
/// that withdrawal can never be recovered — nothing recomputes the syntactic layer.
fn supersede_dominated(diagnostics: &mut Vec<Diagnostic>) {
    for (superseded, by) in SUPERSEDED_ON_THE_SAME_STATEMENT {
        let winners: Vec<_> =
            diagnostics.iter().filter(|d| d.code == *by).map(|d| d.range).collect();
        if winners.is_empty() {
            continue;
        }
        diagnostics.retain(|d| {
            d.code != *superseded || !winners.iter().any(|w| d.range.contains_range(*w))
        });
    }
    // `FormDataHasNoMetadataMethod` spans the whole call (`Объект.Метаданные()`) and gives
    // the exact explanation for why `Метаданные()` is missing; drop the general
    // `UnresolvedMethodCall` on the same call's callee (`Объект.Метаданные`, same start
    // offset inside the call) so only the specialized finding is shown when both are enabled.
    let metadata_calls: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod)
        .map(|d| d.range)
        .collect();
    if !metadata_calls.is_empty() {
        diagnostics.retain(|d| {
            d.code != DiagnosticCode::UnresolvedMethodCall
                || !metadata_calls
                    .iter()
                    .any(|w| d.range.start() == w.start() && w.contains_range(d.range))
        });
    }
}

pub(crate) fn normalize_diagnostics(diagnostics: &mut Vec<Diagnostic>) {
    let dedupe_codes = [DiagnosticCode::UnreachableCode];

    let (mut to_dedupe, mut keep): (Vec<_>, Vec<_>) =
        diagnostics.drain(..).partition(|d| dedupe_codes.contains(&d.code));

    if !to_dedupe.is_empty() {
        to_dedupe.sort_by(|a, b| {
            a.range.start().cmp(&b.range.start()).then_with(|| b.range.len().cmp(&a.range.len()))
        });

        let mut deduped: Vec<Diagnostic> = Vec::with_capacity(to_dedupe.len());
        for diag in to_dedupe {
            let dominated = deduped.iter().any(|existing| {
                existing.range.contains_range(diag.range)
                    || (existing.range.start() == diag.range.start()
                        || existing.range.end() == diag.range.end())
                        && ranges_overlap(existing.range, diag.range)
            });
            if !dominated {
                deduped.push(diag);
            }
        }
        keep.extend(deduped);
    }

    keep.sort_by(|a, b| {
        (a.range.start(), a.range.end(), a.code.as_str(), &a.message).cmp(&(
            b.range.start(),
            b.range.end(),
            b.code.as_str(),
            &b.message,
        ))
    });

    *diagnostics = keep;
}

fn ranges_overlap(a: ide_db::TextRange, b: ide_db::TextRange) -> bool {
    a.start() < b.end() && b.start() < a.end()
}

#[cfg(test)]
mod normalize_tests {
    use super::*;

    fn diag(code: DiagnosticCode, start: u32, end: u32, message: &str) -> Diagnostic {
        Diagnostic {
            code,
            message: message.to_string(),
            severity: Severity::Information,
            range: ide_db::TextRange::new(start.into(), end.into()),
            tags: vec![],
            fixes: vec![],
        }
    }

    #[test]
    fn normalize_orders_by_range_then_code_then_message() {
        let mut diagnostics = vec![
            diag(DiagnosticCode::LineLength, 10, 20, "b"),
            diag(DiagnosticCode::LineLength, 0, 5, "z"),
            diag(DiagnosticCode::MagicNumber, 10, 20, "a"),
            diag(DiagnosticCode::LineLength, 10, 20, "a"),
        ];

        normalize_diagnostics(&mut diagnostics);

        let keys: Vec<_> = diagnostics
            .iter()
            .map(|d| (u32::from(d.range.start()), d.code.as_str(), d.message.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (0, "LineLength", "z"),
                (10, "LineLength", "a"),
                (10, "LineLength", "b"),
                (10, "MagicNumber", "a"),
            ]
        );
    }

    /// Точный вердикт вытесняет общий на том же операторе, но только когда он
    /// действительно внутри: соседнее самоприсваивание остаётся.
    #[test]
    fn a_refused_write_supersedes_the_self_assign_on_the_same_statement() {
        let mut diagnostics = vec![
            diag(DiagnosticCode::SelfAssign, 10, 30, "self"),
            diag(DiagnosticCode::GlobalPropertyNotWritable, 10, 21, "write"),
            diag(DiagnosticCode::SelfAssign, 40, 50, "elsewhere"),
        ];

        supersede_dominated(&mut diagnostics);
        normalize_diagnostics(&mut diagnostics);

        let keys: Vec<_> =
            diagnostics.iter().map(|d| (u32::from(d.range.start()), d.code.as_str())).collect();
        assert_eq!(
            keys,
            vec![(10, "GlobalPropertyNotWritable"), (40, "SelfAssign")],
            "only the self-assign spanning the refused write is dropped"
        );
    }

    #[test]
    fn normalize_is_stable_across_input_permutations() {
        let build = || {
            vec![
                diag(DiagnosticCode::MagicNumber, 3, 7, "m"),
                diag(DiagnosticCode::LineLength, 3, 7, "m"),
                diag(DiagnosticCode::LineLength, 1, 2, "x"),
            ]
        };

        let mut forward = build();
        normalize_diagnostics(&mut forward);

        let mut reversed: Vec<_> = build().into_iter().rev().collect();
        normalize_diagnostics(&mut reversed);

        assert_eq!(forward, reversed);
    }
}

/// Ведущий BOM не добавляет и не убирает находок.
///
/// Сверка сквозная: определений тривии много, а BOM — ровно тот вид, который
/// из них выпадал, и место, забывшее его, видит невидимый символ как значимый
/// токен.
///
/// **Чего она НЕ ловит.** К сведению определений тривии к одному на слой она
/// нечувствительна: на этой фикстуре ни один из переведённых наборов состава
/// находок не меняет — разница видна только при включённом исключении
/// хвостовых комментариев, и её сторожит свой тест в `line_length`. Здесь
/// сверка стоит ради НОВЫХ мест: у неё нет списка проверяемых, поэтому она
/// заметит и то, которого ещё нет.
///
/// Сравниваются коды, а не сообщения: BOM занимает позицию в строке, и
/// сообщение о длине строки законно отличается на единицу.
#[cfg(test)]
mod byte_order_mark_tests {
    use crate::test_utils::check_file_diagnostics;

    /// Первая строка — длинный комментарий: под BOM он и различает наборы.
    ///
    /// Место, считающее BOM значимым токеном, метит первую строку как несущую
    /// код, а комментарий на строке с кодом из замера длины исключается — и
    /// находка о длине пропадает целиком. Обычная фикстура этого не
    /// показывает: BOM стоит прямым потомком корня, и обходы внутри узлов до
    /// него не добираются.
    const MODULE: &str = "// оооооооооооооооооооооочень длинный комментарий, который заведомо длиннее любого разумного предела длины строки в модуле\nпроцедура Тест(А, Б) экспорт\n\tЕсли А=1 Тогда\n\t\tВ = А+Б;\n\tКонецЕсли;\nконецпроцедуры\n";

    fn codes(source: &str) -> Vec<String> {
        let mut found: Vec<String> =
            check_file_diagnostics(source).iter().map(|d| format!("{:?}", d.code)).collect();
        found.sort();
        found
    }

    #[test]
    fn a_leading_byte_order_mark_changes_no_finding() {
        let without = codes(MODULE);
        assert!(!without.is_empty(), "фикстура обязана давать находки, иначе сверка пуста");

        let with_bom = codes(&format!("\u{feff}{MODULE}"));

        assert_eq!(with_bom, without, "BOM изменил состав находок");
    }

    /// BOM не должен скрывать описание метода от проверки документированности параметров.
    #[test]
    fn a_leading_byte_order_mark_keeps_parameter_documentation_checks() {
        for source in [MODULE.to_owned(), format!("\u{feff}{MODULE}")] {
            assert!(
                codes(&source).iter().any(|code| code == "MissingParameterDescription"),
                "описание метода должно проверяться независимо от BOM"
            );
        }
    }
}
