use super::{
    BodySource, ReferenceHit, ReferenceKind, ReferencesOutcome, ReferencesRequest, ReferencesResult,
};
use crate::metadata_rename::{
    MetadataPreviewError, MetadataPreviewIssue, MetadataPreviewIssueKind,
    MetadataReferenceLanguage, MetadataRenamePreview,
};
use hir::metadata_symbol::{
    MetadataIdentityError, MetadataIdentityResolver, MetadataPathResolution,
    MetadataSymbolIdentity, MetadataSymbolPath,
};
use hir::Name;
use ide_db::base_db::{RootQueryDb, SourceDatabase, BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT};
use ide_db::database::ReferenceSnapshot;
use ide_db::RootDatabaseImpl;
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use salsa::Database;
use syntax::{TextRange, TextSize};
use vfs::FileId;

// Completed batches release their Salsa storage, including outside-batch dependencies.
const BATCH_SIZE: usize = 96;

#[derive(Default)]
struct Budget {
    files: FxHashSet<FileId>,
    max: usize,
}
impl Budget {
    fn admit(&mut self, file: FileId) -> bool {
        self.files.contains(&file) || (self.files.len() < self.max && self.files.insert(file))
    }
}

pub(super) fn at(
    db: &RootDatabaseImpl,
    file_id: FileId,
    offset: TextSize,
    request: &ReferencesRequest,
) -> Option<ReferencesResult> {
    let target = match crate::metadata_rename::metadata_target_at(db, file_id, offset) {
        Ok(target) => target,
        Err(MetadataPreviewError::NotMetadata) => {
            return (db.file_source_root_input(file_id).source_root_id(db) == METADATA_SOURCE_ROOT)
                .then(|| {
                    ReferencesResult::outcome_only(
                        ReferencesOutcome::NotFound,
                        BodySource::Resident,
                    )
                })
        }
        Err(MetadataPreviewError::Identity(reason)) => {
            return Some(unresolved(file_id, offset, reason))
        }
        Err(
            MetadataPreviewError::InvalidIdentifier | MetadataPreviewError::UnsupportedEdtRename,
        ) => return None,
    };
    let mut budget = Budget { max: request.max_files, ..Budget::default() };
    if !budget.admit(file_id) {
        return Some(limited(&budget));
    }
    let snapshot = db.reference_snapshot();
    Some(search(db, &snapshot, target.identity, target.path, file_id, budget, request))
}

fn address_kind(name: &str) -> Option<&str> {
    let (kind, members) = name.split_once('.')?;
    if members.split('.').any(str::is_empty) {
        return None;
    }
    kind.parse::<bsl_metadata::MdoType>()
        .ok()
        .or_else(|| bsl_metadata::MdoType::from_plural(kind))?;
    Some(kind)
}

pub(super) fn by_name(
    db: &RootDatabaseImpl,
    name: &str,
    request: &ReferencesRequest,
) -> Option<ReferencesResult> {
    address_kind(name)?;
    let mut files = all_files(db);
    if let Some(anchors) = &request.anchor_files {
        files.retain(|file| anchors.contains(file));
    }
    // Fully qualified addresses resolve identically throughout one visibility context.
    let mut contexts = FxHashSet::default();
    files.retain(|file| {
        let visible = db.visible_config_root_ranks(*file);
        let unknown = visible.is_none().then_some(*file);
        contexts.insert((
            visible,
            db.file_compilation_context(*file)
                .and_then(|context| context.configuration_root.clone()),
            unknown,
        ))
    });
    let snapshot = db.reference_snapshot();
    let mut budget = Budget { max: request.max_files, ..Budget::default() };
    let mut targets = Vec::new();
    let mut unresolved_metadata = None;
    for chunk in files.chunks(BATCH_SIZE) {
        db.unwind_if_revision_cancelled();
        let batch = snapshot.open_batch();
        for &file_id in chunk {
            db.unwind_if_revision_cancelled();
            // An unvisited context could contain another identity.
            if !budget.admit(file_id) {
                return Some(limited(&budget));
            }
            let resolution = in_batch(db, &batch, || {
                match hir::metadata_symbol::metadata_path_for_address(&batch, file_id, name) {
                    MetadataPathResolution::Resolved(path) => {
                        batch.metadata_identity(file_id, &path).map(|id| Some((id, file_id, path)))
                    }
                    MetadataPathResolution::Unresolved => {
                        Err(MetadataIdentityError::MissingDeclaration)
                    }
                    MetadataPathResolution::Ambiguous => {
                        Err(MetadataIdentityError::AmbiguousDeclaration)
                    }
                    MetadataPathResolution::NonMetadata => Ok(None),
                }
            });
            match resolution {
                Ok(Some(target)) => {
                    if !targets.iter().any(|(id, _, _)| id == &target.0) {
                        targets.push(target);
                    }
                }
                Ok(None) => {}
                Err(MetadataIdentityError::AmbiguousDeclaration) => {
                    return Some(ReferencesResult::outcome_only(
                        ReferencesOutcome::Ambiguous,
                        BodySource::Resident,
                    ))
                }
                Err(reason) => unresolved_metadata = Some((file_id, reason)),
            }
            if targets.len() > 1 {
                return Some(ReferencesResult::outcome_only(
                    ReferencesOutcome::Ambiguous,
                    BodySource::Resident,
                ));
            }
        }
    }
    match targets.pop() {
        Some((identity, file_id, path)) => {
            let mut answer = search(db, &snapshot, identity, path, file_id, budget, request);
            if let Some((file, reason)) = unresolved_metadata {
                let issue = MetadataPreviewIssue {
                    file_id: Some(file),
                    range: None,
                    kind: MetadataPreviewIssueKind::UnresolvedReference(reason),
                };
                match &mut answer.outcome {
                    ReferencesOutcome::Partial { reasons } => reasons.push(issue),
                    _ => answer.outcome = ReferencesOutcome::Partial { reasons: vec![issue] },
                }
            }
            Some(answer)
        }
        None => unresolved_metadata.map(|(file, reason)| {
            let mut result = unresolved(file, 0.into(), reason);
            result.files_scanned = budget.files.len();
            result
        }),
    }
}

fn all_files(db: &RootDatabaseImpl) -> Vec<FileId> {
    let mut files = Vec::new();
    for root in [BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT] {
        if let Some(input) = db.try_source_root_input(root) {
            files.extend(input.root(db).iter());
        }
    }
    files.sort_unstable_by_key(|file| file.0);
    files.dedup();
    files
}
fn unresolved(
    file_id: FileId,
    offset: TextSize,
    reason: MetadataIdentityError,
) -> ReferencesResult {
    ReferencesResult::outcome_only(
        ReferencesOutcome::Partial {
            reasons: vec![MetadataPreviewIssue {
                file_id: Some(file_id),
                range: Some(TextRange::empty(offset)),
                kind: MetadataPreviewIssueKind::UnresolvedReference(reason),
            }],
        },
        BodySource::Resident,
    )
}
fn limited(budget: &Budget) -> ReferencesResult {
    let mut result = ReferencesResult::outcome_only(
        ReferencesOutcome::Partial {
            reasons: vec![MetadataPreviewIssue {
                file_id: None,
                range: None,
                kind: MetadataPreviewIssueKind::FileLimit,
            }],
        },
        BodySource::Resident,
    );
    result.files_scanned = budget.files.len();
    result.files_capped = true;
    result
}

/// A match only admits semantic work; indirect and escaped forms stay conservative.
fn may_reference(text: &str, needles: &[String], xml: bool, object_target: bool) -> bool {
    let text = stdx::case::fold_lower_per_char(text);
    let identifier_part =
        |ch: char| ch == '_' || ch.is_ascii_digit() || lexer::is_identifier_letter(ch);
    needles.iter().any(|name| {
        text.match_indices(name).any(|(start, matched)| {
            !text[..start].chars().next_back().is_some_and(identifier_part)
                && !text[start + matched.len()..].chars().next().is_some_and(identifier_part)
        })
    }) || if object_target {
        // Indirect form/output paths resolve members; an owner occurrence has
        // its own name span. Only character entities can hide its letters.
        xml && (text.contains("&#") || text.contains("<!doctype"))
    } else if xml {
        text.contains('&')
            || text.contains("query")
            || text.contains("datapath")
            || text.contains("datafield")
            || text.contains("field>")
    } else {
        text.contains('[')
            || text.contains("select")
            || text.contains("выбрать")
            || text.contains("query")
            || text.contains("запрос")
            || text.contains(".text")
            || text.contains(".текст")
            || (text.contains('"') && text.contains('+'))
    }
}

fn search(
    db: &RootDatabaseImpl,
    snapshot: &ReferenceSnapshot<'_>,
    target: MetadataSymbolIdentity,
    path: MetadataSymbolPath,
    anchor: FileId,
    mut budget: Budget,
    request: &ReferencesRequest,
) -> ReferencesResult {
    let prefilter_started = std::time::Instant::now();
    let names = hir::metadata_symbol::metadata_reference_names(db, anchor, &path);
    let mut needles =
        names.iter().map(|name| stdx::case::fold_lower_per_char(name.as_str())).collect::<Vec<_>>();
    needles.extend([
        stdx::case::fold_lower_per_char(path.owner_name.as_str()),
        target.declaration_uuid.to_string().to_lowercase(),
        target.owner_uuid.to_string().to_lowercase(),
    ]);
    let mut candidates = [Vec::new(), Vec::new()];
    let mut skipped_bsl = false;
    let files = all_files(db);
    let prefilter_files = files.len();
    for file in files {
        db.unwind_if_revision_cancelled();
        let xml = db.file_source_root_input(file).source_root_id(db) == METADATA_SOURCE_ROOT;
        let candidate = db.file_is_unread(file)
            || may_reference(
                &ide_db::base_db::file_text_unmemoized(db, file),
                &needles,
                xml,
                path.members.is_empty(),
            );
        if candidate {
            candidates[usize::from(xml)].push(file);
        } else {
            skipped_bsl = true;
        }
    }
    // Neither nonempty area waits behind the entirety of the other one.
    let mut order = Vec::new();
    for index in 0..candidates[0].len().max(candidates[1].len()) {
        for area in &candidates {
            if let Some(&file) = area.get(index) {
                order.push(file);
            }
        }
    }
    let candidate_count = order.len();
    let prefilter_ms = prefilter_started.elapsed().as_millis() as u64;
    tracing::info!(
        bsl_candidates = candidates[0].len(),
        xml_candidates = candidates[1].len(),
        prefilter_files,
        prefilter_ms,
        "Metadata reference candidates selected"
    );
    let mut result =
        ReferencesResult::outcome_only(ReferencesOutcome::Resolved, BodySource::Resident);
    let mut reasons = vec![MetadataPreviewIssue {
        file_id: None,
        range: None,
        kind: MetadataPreviewIssueKind::XmlCoverageRequired,
    }];
    let mut batches = 0;
    if skipped_bsl {
        reasons.push(MetadataPreviewIssue {
            file_id: None,
            range: None,
            kind: MetadataPreviewIssueKind::UnverifiedSources,
        });
    }
    for chunk in order.chunks(BATCH_SIZE) {
        db.unwind_if_revision_cancelled();
        let batch = snapshot.open_batch();
        batches += 1;
        let mut admitted = Vec::with_capacity(chunk.len());
        let mut capped = false;
        for &file in chunk {
            db.unwind_if_revision_cancelled();
            if !budget.admit(file) {
                reasons.push(MetadataPreviewIssue {
                    file_id: Some(file),
                    range: None,
                    kind: MetadataPreviewIssueKind::FileLimit,
                });
                capped = true;
                break;
            }
            admitted.push(file);
        }
        let pieces = admitted
            .par_iter()
            .map_with((db.clone(), batch), |(source, batch), &file| {
                let source = &*source;
                let batch = &*batch;
                source.unwind_if_revision_cancelled();
                in_batch(source, batch, || {
                    let xml = batch.file_source_root_input(file).source_root_id(batch)
                        == METADATA_SOURCE_ROOT;
                    let (hits, issues) = if xml {
                        xml_hits(batch, file, &target, request)
                    } else {
                        bsl_hits(batch, file, &names, &target, &path)
                    };
                    let mut piece = ReferencesResult::outcome_only(
                        ReferencesOutcome::Resolved,
                        BodySource::Resident,
                    );
                    if hits.is_empty() {
                        return (piece, issues);
                    }
                    let text = batch.file_text(file);
                    let index = line_index::LineIndex::new(&text);
                    let path = crate::resolve_file_range(batch, file, None, None).path;
                    for hit in hits {
                        if request.area.files.as_ref().is_some_and(|files| !files.contains(&file))
                            || request
                                .kinds
                                .as_ref()
                                .is_some_and(|kinds| !kinds.contains(&hit.kind))
                        {
                            continue;
                        }
                        piece.resolved.insert(
                            (file, hit.range),
                            super::ReferenceCoordinates {
                                place: crate::ResolvedPlace {
                                    path: path.clone(),
                                    range: index.utf16_line_col_range(&text, hit.range),
                                    enclosing_range: hit
                                        .enclosing_range
                                        .and_then(|range| index.utf16_line_col_range(&text, range)),
                                },
                                utf8_range: (
                                    index.line_col(hit.range.start()),
                                    index.line_col(hit.range.end()),
                                ),
                            },
                        );
                        piece.hits.push(hit);
                    }
                    (piece, issues)
                })
            })
            .collect::<Vec<_>>();
        db.unwind_if_revision_cancelled();
        for (piece, issues) in pieces {
            result.hits.extend(piece.hits);
            result.resolved.extend(piece.resolved);
            reasons.extend(issues);
        }
        if capped {
            break;
        }
    }
    result.hits.sort_unstable_by_key(|hit| (hit.file_id, hit.range.start(), hit.range.end()));
    result.hits.dedup_by_key(|hit| (hit.file_id, hit.range));
    result.per_file = super::order_and_count_by_file(db, &mut result.hits);
    result.files_scanned = budget.files.len();
    result.files_capped =
        reasons.iter().any(|issue| issue.kind == MetadataPreviewIssueKind::FileLimit);
    if !reasons.is_empty() {
        result.outcome = ReferencesOutcome::Partial { reasons };
    }
    tracing::info!(
        batch_size = BATCH_SIZE,
        batches,
        live_batches = usize::from(batches > 0),
        candidate_files = candidate_count,
        prefilter_files,
        filtered_out = prefilter_files.saturating_sub(candidate_count),
        prefilter_ms,
        files_scanned = result.files_scanned,
        "Metadata reference batches completed"
    );
    result
}

fn in_batch<T>(source: &RootDatabaseImpl, batch: &RootDatabaseImpl, f: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        salsa::attach_allow_change(batch, f)
    })) {
        Ok(result) => result,
        Err(payload) => {
            // The caller's retry policy observes its own storage's disk-drift signal.
            if batch.disk_drift_count() > 0 {
                source.note_disk_drift();
            }
            std::panic::resume_unwind(payload)
        }
    }
}

fn bsl_hits(
    db: &RootDatabaseImpl,
    file: FileId,
    names: &[Name],
    target: &MetadataSymbolIdentity,
    path: &MetadataSymbolPath,
) -> (Vec<ReferenceHit>, Vec<MetadataPreviewIssue>) {
    let spelling =
        path.members.last().map(|member| member.name.as_str()).unwrap_or(path.owner_name.as_str());
    let mut preview = MetadataRenamePreview {
        target: target.clone(),
        path: path.clone(),
        edits: Vec::new(),
        files_read: Vec::new(),
        issues: Vec::new(),
    };
    crate::metadata_rename::collect_metadata_references_file(
        db,
        file,
        names,
        spelling,
        &mut preview,
    );
    let hits = preview
        .edits
        .into_iter()
        .filter_map(|reference| {
            let parse = db.parse(file);
            let root = parse.syntax_node();
            let token = root.token_at_offset(reference.range.start()).right_biased()?;
            Some(ReferenceHit {
                file_id: file,
                range: reference.range,
                enclosing_range: super::enclosing_method_range(&token),
                kind: match reference.language {
                    MetadataReferenceLanguage::Bsl => super::classify_reference_token(&token),
                    MetadataReferenceLanguage::Sdbl => ReferenceKind::Read,
                },
            })
        })
        .collect();
    (hits, preview.issues)
}
fn xml_hits(
    db: &RootDatabaseImpl,
    file: FileId,
    target: &MetadataSymbolIdentity,
    request: &ReferencesRequest,
) -> (Vec<ReferenceHit>, Vec<MetadataPreviewIssue>) {
    match crate::metadata_rename::xml_target::metadata_uses_in_xml(db, file, None) {
        Ok(resolved) => {
            let hits = resolved
                .uses
                .into_iter()
                .filter(|reference| &reference.identity == target)
                .filter_map(|reference| {
                    let declaration = resolved.declarations.contains(
                        &(usize::from(reference.range.start())..usize::from(reference.range.end())),
                    );
                    if declaration && !request.include_declaration {
                        return None;
                    }
                    Some(ReferenceHit {
                        file_id: file,
                        range: reference.range,
                        enclosing_range: None,
                        kind: if declaration {
                            ReferenceKind::Declaration
                        } else {
                            ReferenceKind::Read
                        },
                    })
                })
                .collect();
            let issues = if resolved.incomplete {
                vec![MetadataPreviewIssue {
                    file_id: Some(file),
                    range: None,
                    kind: MetadataPreviewIssueKind::XmlCoverageRequired,
                }]
            } else {
                Vec::new()
            };
            (hits, issues)
        }
        Err(MetadataPreviewError::Identity(reason)) => (
            Vec::new(),
            vec![MetadataPreviewIssue {
                file_id: Some(file),
                range: None,
                kind: MetadataPreviewIssueKind::UnresolvedReference(reason),
            }],
        ),
        _ => (Vec::new(), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_disk_drift_reaches_the_request_retry_policy() {
        let source = RootDatabaseImpl::default();
        let snapshot = source.reference_snapshot();
        let batch = snapshot.open_batch();
        let worker_source = source.clone();
        let worker_batch = batch.clone();
        let cancelled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            in_batch(&worker_source, &worker_batch, || {
                worker_batch.note_disk_drift();
                std::panic::resume_unwind(Box::new(salsa::Cancelled::PendingWrite));
            })
        }));
        assert!(matches!(
            cancelled.unwrap_err().downcast_ref::<salsa::Cancelled>(),
            Some(salsa::Cancelled::PendingWrite)
        ));
        assert_eq!(source.disk_drift_count(), 1);
        assert_eq!(source.reference_snapshot().open_batch().disk_drift_count(), 0);
    }

    #[test]
    fn prefilter_keeps_indirect_members_and_encoded_xml_but_skips_unrelated_object_queries() {
        let names = vec!["partners".to_owned()];
        let other_query = "Q = Новый Запрос(\"SELECT C FROM Catalog.Customers AS C\"); X = P[Key];";
        assert!(!may_reference(other_query, &names, false, true));
        assert!(may_reference(other_query, &names, false, false));
        assert!(may_reference("X = Catalog.PaRtNeRs", &names, false, true));
        assert!(!may_reference(
            "X = Catalog.PartnersOther; Y = OtherPartners; Z = Partners_1",
            &names,
            false,
            true
        ));
        assert!(!may_reference("<value>Catalog.PartnersOther</value>", &names, true, true));
        assert!(may_reference("X = Catalogs[\"Partners\"];", &names, false, true));
        let greek = vec![stdx::case::fold_lower_per_char("ΟΣ")];
        assert!(may_reference("X = Catalog.οσ;", &greek, false, true));
        assert!(may_reference("<name>Catalog.ΟΣ</name>", &greek, true, true));
        assert!(may_reference("<value>Catalog.Partn&#101;rs</value>", &names, true, true));
        assert!(may_reference("<DataPath>Alias.Field</DataPath>", &names, true, false));
        assert!(!may_reference("<query>SELECT C FROM Catalog.Customers AS C</query><DataPath>Alias.Field</DataPath><Title>A &amp; B</Title>", &names, true, true));
    }
}
