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
use ide_db::base_db::{
    RootQueryDb, SourceDatabase, SourceRoot, BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT,
};
use ide_db::database::ReferenceSnapshot;
use ide_db::RootDatabaseImpl;
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use salsa::Database;
use syntax::{TextRange, TextSize};
use vfs::{FileId, VfsPath};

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
    if let Some(input) = db.try_source_root_input(BSL_SOURCE_ROOT) {
        files.extend(input.root(db).iter());
    }
    if let Some(input) = db.try_source_root_input(METADATA_SOURCE_ROOT) {
        let designer_roots = designer_config_roots(db, input);
        let root = input.root(db);
        files.extend(root.iter().filter(|file| !is_dump_manifest(root, *file, &designer_roots)));
    }
    files.sort_unstable_by_key(|file| file.0);
    files.dedup();
    files
}

fn designer_config_roots(
    db: &RootDatabaseImpl,
    metadata_root: ide_db::base_db::SourceRootInput,
) -> Vec<std::path::PathBuf> {
    use bsl_metadata::source_layout::{header_candidates_with_format, SourceFormat};

    let snapshot = db.workspace_configs_snapshot();
    let prepared = snapshot.prepared_roots();
    let mut roots = Vec::new();
    for idx in snapshot.designer_order() {
        let Some((_, configured, canonical)) = prepared.get(idx) else { continue };
        let mut spellings = vec![configured.as_path()];
        if canonical != configured {
            spellings.push(canonical.as_path());
        }
        let format = spellings
            .iter()
            .find_map(|root| {
                header_candidates_with_format(root).into_iter().find_map(|(fmt, cand, modes)| {
                    ide_db::base_db::resolve_vfs_path_ci_query(
                        db,
                        metadata_root,
                        cand.to_string_lossy().into_owned(),
                        modes,
                    )
                    .map(|_| fmt)
                })
            })
            .unwrap_or(SourceFormat::Designer);
        if format == SourceFormat::Designer {
            roots.extend(spellings.into_iter().map(std::path::Path::to_path_buf));
        }
    }
    roots
}

/// The dump manifest names every object but yields no reference hits, and on a large
/// configuration it is tens of megabytes: scanning it would only slow each search down.
fn is_dump_manifest(
    root: &SourceRoot,
    file: FileId,
    designer_roots: &[std::path::PathBuf],
) -> bool {
    use bsl_conventions::{conventional_of, ConventionalName};
    let Some(path) = root.file_set().path_for_file(&file).map(VfsPath::as_path) else {
        return false;
    };
    path.file_name().and_then(|name| name.to_str()).and_then(conventional_of)
        == Some(ConventionalName::ConfigDumpInfoXml)
        && path.parent().is_some_and(|parent| designer_roots.iter().any(|root| root == parent))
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

    #[test]
    fn edt_read_only_references_find_mdo_form_and_cmi_while_rename_stays_blocked() {
        let temp = stdx::test_temp::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let cfg_mdo_path = root.join("Configuration/Configuration.mdo");
        std::fs::create_dir_all(cfg_mdo_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg_mdo_path,
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="30000000-0000-0000-0000-000000000001"><name>Demo</name><catalogs>Catalog.Partners</catalogs></mdclass:Configuration>"#,
        )
        .unwrap();

        let partners_mdo = r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="30000000-0000-0000-0000-000000000010">
            <name>Partners</name>
            <attributes uuid="30000000-0000-0000-0000-000000000011">
                <name>Caption</name>
                <type><types>String</types></type>
            </attributes>
            <forms uuid="30000000-0000-0000-0000-000000000012"><name>Card</name></forms>
        </mdclass:Catalog>"#;
        let form_form = r#"<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:form="http://g5.1c.ru/v8/dt/form">
            <items xsi:type="form:FormField">
                <name>CaptionField</name><id>1</id>
                <dataPath><segments>Object.Caption</segments></dataPath>
            </items>
            <attributes>
                <name>Object</name>
                <valueType><types>CatalogObject.Partners</types></valueType>
            </attributes>
        </form:Form>"#;
        let cmi = r#"<cmi:CommandInterface xmlns:cmi="http://g5.1c.ru/v8/dt/cmi">
            <commandsVisibility>
                <visibilityFragments>
                    <command>Catalog.Partners.StandardCommand.OpenList</command>
                    <visible><for><value>true</value><role>Role.Admin</role></for></visible>
                </visibilityFragments>
            </commandsVisibility>
        </cmi:CommandInterface>"#;
        let common_attr_mdo = r#"<mdclass:CommonAttribute xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="30000000-0000-0000-0000-000000000020">
            <name>SharedPartner</name>
            <type><types>CatalogRef.Partners</types></type>
        </mdclass:CommonAttribute>"#;
        let role_mdo = r#"<mdclass:Role xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="30000000-0000-0000-0000-000000000099"><name>Admin</name></mdclass:Role>"#;
        let stray_designer_form = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems><InputField name='Old' id='1'><DataPath>Object.Caption</DataPath></InputField></ChildItems><Attributes/></Form>";
        let journal_form = "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><attributes><name>P</name><valueType><types>CatalogRef.Partners</types></valueType></attributes><items xsi:type='f:FormField'><name>Field</name><id>1</id><dataPath><segments>P.Caption</segments></dataPath></items></f:Form>";
        // Identical UUID copied into an unrelated file (`Other.mdo`) must still be rejected.
        let spoofed_mdo = "<m:Catalog xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='30000000-0000-0000-0000-000000000010'><name>Partners</name></m:Catalog>";

        let mut db = RootDatabaseImpl::new();
        db.set_all_config_paths(vec![(None, root.clone())], None);
        db.use_prepared_metadata_inputs();
        let partners_fid = FileId::from_raw(300);
        let form_fid = FileId::from_raw(301);
        let cmi_fid = FileId::from_raw(302);
        let common_attr_fid = FileId::from_raw(303);
        let role_fid = FileId::from_raw(304);
        let stray_designer_fid = FileId::from_raw(305);
        let journal_form_fid = FileId::from_raw(306);
        let spoofed_fid = FileId::from_raw(308);
        db.set_metadata_listing(
            &root.to_string_lossy(),
            ide_db::metadata::MetadataListingData {
                entries: vec![
                    ide_db::metadata::MdoEntry {
                        kind: bsl_metadata::MdoType::Catalog,
                        name: "Partners".into(),
                        main: partners_fid,
                        predefined: None,
                    },
                    ide_db::metadata::MdoEntry {
                        kind: bsl_metadata::MdoType::Catalog,
                        name: "Other".into(),
                        main: spoofed_fid,
                        predefined: None,
                    },
                ],
                roles: vec![ide_db::metadata::RoleEntry {
                    name: "Admin".into(),
                    main: role_fid,
                    rights: None,
                }],
                ..ide_db::metadata::MetadataListingData::default()
            },
        );
        let mut files = vfs::file_set::FileSet::new();
        for (fid, rel, text) in [
            (partners_fid, "Catalogs/Partners/Partners.mdo", partners_mdo),
            (form_fid, "Catalogs/Partners/Forms/Card/Form.form", form_form),
            (cmi_fid, "Configuration/CommandInterface.cmi", cmi),
            (common_attr_fid, "CommonAttributes/SharedPartner/SharedPartner.mdo", common_attr_mdo),
            (role_fid, "Roles/Admin/Admin.mdo", role_mdo),
            (stray_designer_fid, "Catalogs/Partners/Forms/Card/Ext/Form.xml", stray_designer_form),
            (journal_form_fid, "DocumentJournals/J/Forms/F/Form.form", journal_form),
            (spoofed_fid, "Catalogs/Other/Other.mdo", spoofed_mdo),
        ] {
            files.insert(fid, vfs::VfsPath::new(root.join(rel)));
            db.set_file_source_root(fid, METADATA_SOURCE_ROOT);
            db.set_file_text(fid, text);
        }
        db.set_source_root(METADATA_SOURCE_ROOT, ide_db::base_db::SourceRoot::new_metadata(files));

        let req = |file_id| ReferencesRequest {
            anchor: crate::ReferenceAnchor::Position { file_id, line: 0, column: 0 },
            anchor_files: None,
            area: crate::ReferenceArea { files: None },
            kinds: None,
            include_declaration: true,
            max_files: 100,
        };
        let offset = TextSize::from(partners_mdo.find("Partners").unwrap() as u32);
        let refs = at(&db, partners_fid, offset, &req(partners_fid)).unwrap();
        let hit_files: std::collections::BTreeSet<FileId> =
            refs.hits.iter().map(|h| h.file_id).collect();
        assert!(hit_files.contains(&partners_fid), "expected declaration hit in .mdo");
        assert!(hit_files.contains(&form_fid), "expected type hit in Form.form");
        assert!(hit_files.contains(&cmi_fid), "expected command hit in CommandInterface.cmi");
        assert!(
            hit_files.contains(&common_attr_fid),
            "expected type hit in non-MdoType CommonAttribute.mdo"
        );
        assert!(
            hit_files.contains(&journal_form_fid),
            "expected type hit in DocumentJournal Form.form"
        );
        assert!(
            !hit_files.contains(&spoofed_fid),
            "mismatched UUID declaration in Other.mdo must not match Partners"
        );

        // Cursor on direct CatalogRef.Partners inside journal_form resolves even when dataPath fails.
        let journal_target = crate::metadata_rename::metadata_target_at(
            &db,
            journal_form_fid,
            TextSize::from(journal_form.find("Partners").unwrap() as u32),
        )
        .unwrap();
        assert_eq!(journal_target.identity.declaration_file, partners_fid);

        let role_target = crate::metadata_rename::metadata_target_at(
            &db,
            cmi_fid,
            TextSize::from(cmi.find("Admin").unwrap() as u32),
        )
        .unwrap();
        assert_eq!(role_target.identity.declaration_file, role_fid);

        // by_name resolves Role.Admin across CommandInterface.cmi.
        let by_name_role = by_name(&db, "Role.Admin", &req(role_fid)).unwrap();
        assert!(by_name_role.hits.iter().any(|h| h.file_id == cmi_fid));

        let attr_offset = TextSize::from(partners_mdo.find("Caption").unwrap() as u32);
        let attr_refs = at(&db, partners_fid, attr_offset, &req(partners_fid)).unwrap();
        assert!(
            attr_refs.hits.iter().any(|h| h.file_id == form_fid),
            "expected Form.form dataPath hit for Caption"
        );
        assert!(
            !attr_refs.hits.iter().any(|h| h.file_id == stray_designer_fid),
            "stray Ext/Form.xml must not borrow Form.form attributes"
        );

        assert_eq!(
            crate::metadata_rename::metadata_rename_preview_at(
                &db,
                partners_fid,
                offset,
                "Clients",
                100,
            ),
            Err(MetadataPreviewError::UnsupportedEdtRename)
        );

        // Removing inline <forms> from Partners.mdo excludes leftover Forms/Card/Form.form.
        let partners_without_form: String =
            partners_mdo.lines().filter(|l| !l.contains("<forms")).collect::<Vec<_>>().join("\n");
        db.set_file_text(partners_fid, &partners_without_form);
        let refs_after_delete = at(&db, partners_fid, offset, &req(partners_fid)).unwrap();
        assert!(
            !refs_after_delete.hits.iter().any(|h| h.file_id == form_fid),
            "leftover Form.form after inline form removal must not produce reference hits"
        );
    }

    #[test]
    fn edt_addressing_attribute_matches_between_at_and_by_name() {
        let mut db = RootDatabaseImpl::new();
        let root = std::path::PathBuf::from("/edt-task");
        db.set_all_config_paths(vec![(None, root.clone())], None);
        db.use_prepared_metadata_inputs();
        let task_fid = FileId::from_raw(10);
        let task_mdo = r#"<m:Task xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000020"><name>Work</name><addressingAttributes uuid="10000000-0000-0000-0000-000000000021"><name>Координатор</name><type><types>String</types></type></addressingAttributes></m:Task>"#;
        let mut meta = vfs::file_set::FileSet::new();
        meta.insert(task_fid, vfs::VfsPath::new(root.join("Tasks/Work/Work.mdo")));
        db.set_source_root(METADATA_SOURCE_ROOT, ide_db::base_db::SourceRoot::new_metadata(meta));
        db.set_file_source_root(task_fid, METADATA_SOURCE_ROOT);
        db.set_file_text(task_fid, task_mdo);
        db.set_source_root(
            BSL_SOURCE_ROOT,
            ide_db::base_db::SourceRoot::new_local(vfs::file_set::FileSet::new()),
        );
        db.set_metadata_listing(
            &root.to_string_lossy(),
            ide_db::metadata::MetadataListingData {
                entries: vec![ide_db::metadata::MdoEntry {
                    kind: bsl_metadata::MdoType::Task,
                    name: "Work".into(),
                    main: task_fid,
                    predefined: None,
                }],
                ..ide_db::metadata::MetadataListingData::default()
            },
        );
        let req = ReferencesRequest {
            anchor: crate::ReferenceAnchor::Position { file_id: task_fid, line: 0, column: 0 },
            anchor_files: None,
            area: crate::ReferenceArea { files: None },
            kinds: None,
            include_declaration: true,
            max_files: 100,
        };
        let by_name_res = by_name(&db, "Task.Work.Координатор", &req).unwrap();
        let at_res =
            at(&db, task_fid, TextSize::from(task_mdo.find("Координатор").unwrap() as u32), &req)
                .unwrap();
        assert!(by_name_res.hits.iter().any(|h| h.file_id == task_fid));
        assert!(at_res.hits.iter().any(|h| h.file_id == task_fid));
    }

    #[test]
    fn edt_nested_child_subsystem_respects_parent_branch() {
        let mut db = RootDatabaseImpl::new();
        let root = std::path::PathBuf::from("/edt-sub");
        db.set_all_config_paths(vec![(None, root.clone())], None);
        db.use_prepared_metadata_inputs();
        let a_fid = FileId::from_raw(1);
        let b_fid = FileId::from_raw(2);
        let x_fid = FileId::from_raw(3);
        let a_xml = "<m:Subsystem xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000001'><name>A</name><subsystems>X</subsystems></m:Subsystem>";
        let b_xml = "<m:Subsystem xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000002'><name>B</name><subsystems>X</subsystems></m:Subsystem>";
        let x_xml = "<m:Subsystem xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000003'><name>X</name></m:Subsystem>";
        let mut meta = vfs::file_set::FileSet::new();
        for (fid, rel, text) in [
            (a_fid, "Subsystems/A/A.mdo", a_xml),
            (b_fid, "Subsystems/B/B.mdo", b_xml),
            (x_fid, "Subsystems/B/Subsystems/X/X.mdo", x_xml),
        ] {
            meta.insert(fid, vfs::VfsPath::new(root.join(rel)));
            db.set_file_source_root(fid, METADATA_SOURCE_ROOT);
            db.set_file_text(fid, text);
        }
        db.set_source_root(METADATA_SOURCE_ROOT, ide_db::base_db::SourceRoot::new_metadata(meta));
        db.set_source_root(
            BSL_SOURCE_ROOT,
            ide_db::base_db::SourceRoot::new_local(vfs::file_set::FileSet::new()),
        );
        db.set_metadata_listing(
            &root.to_string_lossy(),
            ide_db::metadata::MetadataListingData {
                subsystems: vec![
                    ide_db::metadata::SubsystemEntry { name: "A".into(), main: a_fid },
                    ide_db::metadata::SubsystemEntry { name: "B".into(), main: b_fid },
                    ide_db::metadata::SubsystemEntry { name: "X".into(), main: x_fid },
                ],
                ..ide_db::metadata::MetadataListingData::default()
            },
        );
        // X is only under B, so cursor on X in A.mdo must not resolve to B/Subsystems/X.
        assert!(crate::metadata_rename::metadata_target_at(
            &db,
            a_fid,
            TextSize::from(a_xml.find('X').unwrap() as u32),
        )
        .is_err());
        let b_target = crate::metadata_rename::metadata_target_at(
            &db,
            b_fid,
            TextSize::from(b_xml.find('X').unwrap() as u32),
        )
        .unwrap();
        assert_eq!(b_target.identity.declaration_file, x_fid);

        // Depth-3 Top -> Middle -> Leaf short <subsystems>Leaf</subsystems> survives prefilter.
        let top_fid = FileId::from_raw(11);
        let mid_fid = FileId::from_raw(12);
        let leaf_fid = FileId::from_raw(13);
        let top_xml = "<m:Subsystem xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='20000000-0000-0000-0000-000000000001'><name>Top</name><subsystems>Middle</subsystems></m:Subsystem>";
        let mid_xml = "<m:Subsystem xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='20000000-0000-0000-0000-000000000002'><name>Middle</name><subsystems>Leaf</subsystems></m:Subsystem>";
        let leaf_xml = "<m:Subsystem xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='20000000-0000-0000-0000-000000000003'><name>Leaf</name></m:Subsystem>";
        let mut meta2 = vfs::file_set::FileSet::new();
        for (fid, rel, text) in [
            (top_fid, "Subsystems/Top/Top.mdo", top_xml),
            (mid_fid, "Subsystems/Top/Subsystems/Middle/Middle.mdo", mid_xml),
            (leaf_fid, "Subsystems/Top/Subsystems/Middle/Subsystems/Leaf/Leaf.mdo", leaf_xml),
        ] {
            meta2.insert(fid, vfs::VfsPath::new(root.join(rel)));
            db.set_file_source_root(fid, METADATA_SOURCE_ROOT);
            db.set_file_text(fid, text);
        }
        db.set_source_root(METADATA_SOURCE_ROOT, ide_db::base_db::SourceRoot::new_metadata(meta2));
        db.set_metadata_listing(
            &root.to_string_lossy(),
            ide_db::metadata::MetadataListingData {
                subsystems: vec![
                    ide_db::metadata::SubsystemEntry { name: "Top".into(), main: top_fid },
                    ide_db::metadata::SubsystemEntry { name: "Middle".into(), main: mid_fid },
                    ide_db::metadata::SubsystemEntry { name: "Leaf".into(), main: leaf_fid },
                ],
                ..ide_db::metadata::MetadataListingData::default()
            },
        );
        let req = ReferencesRequest {
            anchor: crate::ReferenceAnchor::Position { file_id: mid_fid, line: 0, column: 0 },
            anchor_files: None,
            area: crate::ReferenceArea { files: None },
            kinds: None,
            include_declaration: false,
            max_files: 100,
        };
        let deep_refs =
            by_name(&db, "Subsystem.Top.Subsystem.Middle.Subsystem.Leaf", &req).unwrap();
        assert!(deep_refs.hits.iter().any(|h| h.file_id == mid_fid));

        // Canonicalized root differs from configured root: nested subsystem hierarchy stays intact
        // and does not flatten Leaf to top-level.
        let symlink_root = std::path::PathBuf::from("/virtual/edt-symlink");
        let mut snap = ide_db::metadata::WorkspaceConfigsSnapshot::from_paths(vec![(
            None,
            symlink_root.clone(),
        )]);
        snap.canonical_paths[0] = root.clone();
        db.set_workspace_configs_snapshot(snap);
        db.set_metadata_listing(
            &symlink_root.to_string_lossy(),
            ide_db::metadata::MetadataListingData {
                subsystems: vec![
                    ide_db::metadata::SubsystemEntry { name: "Top".into(), main: top_fid },
                    ide_db::metadata::SubsystemEntry { name: "Middle".into(), main: mid_fid },
                    ide_db::metadata::SubsystemEntry { name: "Leaf".into(), main: leaf_fid },
                ],
                ..ide_db::metadata::MetadataListingData::default()
            },
        );
        let canon_target = crate::metadata_rename::metadata_target_at(
            &db,
            mid_fid,
            TextSize::from(mid_xml.find("Leaf").unwrap() as u32),
        )
        .unwrap();
        assert_eq!(canon_target.identity.declaration_file, leaf_fid);
        let top_leaf = hir::metadata_symbol::MetadataSymbolPath {
            owner_kind: bsl_metadata::MdoType::Subsystem,
            owner_name: hir::Name::new("Leaf"),
            members: Vec::new(),
        };
        assert!(hir::metadata_symbol::MetadataIdentityResolver::metadata_identity(
            &db, mid_fid, &top_leaf
        )
        .is_err());
        assert!(by_name(&db, "Subsystem.Leaf", &req).unwrap().hits.is_empty());
    }
}
