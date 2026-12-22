use std::path::PathBuf;
use std::sync::Arc;

use base_db::SourceDatabase;
use bsl_metadata::inspection_sources::{BinaryFingerprint, InspectionIdentity};
use bsl_metadata::source_layout::{
    form_inspection_layouts_for_format, inspection_container_aliases, is_common_forms_container,
    owner_kind_and_name_for_container,
};
use bsl_metadata::xml_parser::form_inspection::{
    parse_managed_form_inspection, parse_prepared_ordinary_form_inspection, FormInspection,
};
use bsl_metadata::{Form, MdoType, ObjectBelonging};
use hir::metadata_symbol::{
    MetadataIdentityError, MetadataIdentityResolver, MetadataSymbolIdentity, MetadataSymbolPath,
};

use crate::metadata::{inspection::OrdinaryFormFingerprintsInput, RootKind};
use crate::{RootDatabase, RootDatabaseImpl};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum FormDescriptorKind {
    CommonForm,
    Form,
}

impl FormDescriptorKind {
    fn xml_name(self) -> &'static str {
        match self {
            Self::CommonForm => "CommonForm",
            Self::Form => "Form",
        }
    }
}

/// Proven parent declaration for a form of a configuration object.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FormParent {
    pub kind: MdoType,
    pub name: hir::Name,
    pub identity: MetadataSymbolIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum FormPurpose {
    Rename(Option<FormParent>),
    Inspection,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FormRequest {
    pub roots: Vec<(String, PathBuf)>,
    pub selected: PathBuf,
    pub directory: String,
    /// When set (form-binding resolution for one specific `Form.xml` or `Form.form`),
    /// restricts layout matching to the file whose managed path matches this relative path.
    pub managed: Option<String>,
    /// Exact `FileId` of the requested managed form file in `selected`, ensuring a case-variant
    /// sibling directory cannot supply another file's attributes.
    pub managed_file: Option<vfs::FileId>,
    pub kind: FormDescriptorKind,
    pub purpose: FormPurpose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FormView {
    Managed(Form),
    Inspection(FormInspection),
}

impl FormView {
    fn has_base_form(&self) -> bool {
        match self {
            Self::Managed(form) => form.has_base_form,
            Self::Inspection(form) => form.has_base_snapshot,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FormProblem {
    Rename(MetadataIdentityError),
    DescriptorUnavailable,
    InvalidDescriptor(String),
    ContentUnavailable(String),
    UnprovedAdoption,
    Inspection(String),
}

impl FormProblem {
    fn rename_error(&self) -> MetadataIdentityError {
        match self {
            Self::Rename(error) => error.clone(),
            Self::DescriptorUnavailable | Self::InvalidDescriptor(_) => {
                MetadataIdentityError::MissingDeclaration
            }
            Self::ContentUnavailable(_) | Self::Inspection(_) => {
                MetadataIdentityError::UnreadSource
            }
            Self::UnprovedAdoption => MetadataIdentityError::UnprovedAdoption,
        }
    }

    fn inspection_code(&self) -> Option<&str> {
        match self {
            Self::DescriptorUnavailable => Some("form_descriptor_unavailable"),
            Self::ContentUnavailable(_) => Some("form_content_unavailable"),
            Self::UnprovedAdoption => Some("adopted_base_identity_unavailable"),
            Self::Inspection(code) => Some(code),
            Self::Rename(_) | Self::InvalidDescriptor(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProblemAt {
    origin: String,
    problem: FormProblem,
}

impl ProblemAt {
    fn new(origin: &str, problem: FormProblem) -> Self {
        Self { origin: origin.into(), problem }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FormSource {
    identity: InspectionIdentity,
    view: FormView,
    inspection_problems: Vec<ProblemAt>,
}

impl FormSource {
    fn apply_overlay(&mut self, overlay: Self) {
        match (&mut self.view, &overlay.view) {
            (FormView::Managed(base), FormView::Managed(overlay)) => {
                base.apply_extension_overlay(overlay);
            }
            (FormView::Inspection(base), FormView::Inspection(overlay_view)) => {
                let inherited_origin = base.origins.first().cloned().unwrap_or_default();
                let previous_reasons = base.incomplete_reasons.len();
                base.apply_overlay(overlay_view);
                let inherited_end =
                    base.incomplete_reasons.len() - overlay_view.incomplete_reasons.len();
                self.inspection_problems.extend(
                    base.incomplete_reasons[previous_reasons..inherited_end].iter().map(|code| {
                        ProblemAt::new(&inherited_origin, FormProblem::Inspection(code.clone()))
                    }),
                );
                self.inspection_problems.extend(overlay.inspection_problems);
            }
            _ => unreachable!("an overlay uses the same representation as its base"),
        }
        let inherited_form_type = self.identity.form_type.take();
        self.identity = overlay.identity;
        if self.identity.form_type.is_none() {
            self.identity.form_type = inherited_form_type;
        }
    }

    fn inspection_problem(&mut self, origin: &str, problem: FormProblem) {
        if let FormView::Inspection(view) = &mut self.view {
            if let Some(code) = problem.inspection_code() {
                view.incomplete_reasons.push(code.into());
            }
            self.inspection_problems.push(ProblemAt::new(origin, problem));
        }
    }
}

/// Composition of the visible form sources, with provenance for incomplete results.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveFormComposition {
    effective: Option<FormSource>,
    problems: Vec<ProblemAt>,
}

impl EffectiveFormComposition {
    /// The inspected descriptor and available content, if a representation could be read.
    pub fn inspection(&self) -> Option<(&InspectionIdentity, &FormInspection)> {
        let source = self.effective.as_ref()?;
        match &source.view {
            FormView::Inspection(view) => Some((&source.identity, view)),
            FormView::Managed(_) => None,
        }
    }

    /// Each incomplete inspection reason as a code, source origin and optional error detail.
    pub fn inspection_reasons(&self) -> impl Iterator<Item = (&str, &str, Option<&str>)> {
        self.problems
            .iter()
            .chain(self.effective.iter().flat_map(|source| &source.inspection_problems))
            .filter_map(|reason| {
                let code = reason.problem.inspection_code()?;
                let detail = match &reason.problem {
                    FormProblem::ContentUnavailable(detail) => Some(detail.as_str()),
                    _ => None,
                };
                Some((code, reason.origin.as_str(), detail))
            })
    }

    pub(super) fn rename_form(&self) -> Result<&Form, MetadataIdentityError> {
        if let Some(problem) = self.problems.first() {
            return Err(problem.problem.rename_error());
        }
        match self.effective.as_ref().map(|source| &source.view) {
            Some(FormView::Managed(form)) => Ok(form),
            _ => Err(MetadataIdentityError::MissingDeclaration),
        }
    }
}

impl RootDatabaseImpl {
    /// Compose a form for inspection within the roots selected by the caller.
    pub fn metadata_inspect_form(
        &self,
        roots: Vec<(String, PathBuf)>,
        container: &str,
        name: &str,
    ) -> Result<Arc<EffectiveFormComposition>, String> {
        let Some((_, selected)) = roots.last() else {
            return Ok(Arc::default());
        };
        let directory = format!("{container}/{name}");
        let result = compose_form(
            self,
            FormRequest {
                selected: selected.clone(),
                roots,
                directory,
                managed: None,
                managed_file: None,
                kind: if is_common_forms_container(container) {
                    FormDescriptorKind::CommonForm
                } else {
                    FormDescriptorKind::Form
                },
                purpose: FormPurpose::Inspection,
            },
        );
        if let Some(error) = result.problems.iter().find_map(|reason| match &reason.problem {
            FormProblem::InvalidDescriptor(error) => Some(error.clone()),
            _ => None,
        }) {
            return Err(error);
        }
        Ok(result)
    }
}

pub(super) fn compose_form(
    db: &RootDatabaseImpl,
    request: FormRequest,
) -> Arc<EffectiveFormComposition> {
    if db.try_source_root_input(base_db::METADATA_SOURCE_ROOT).is_none() {
        return Arc::default();
    }
    // The initial creation of the optional fingerprint input changes the query key.
    effective_form_query(db, OrdinaryFormFingerprintsInput::try_get(db), request)
}

#[salsa::tracked(lru = 128, returns(clone))]
fn effective_form_query(
    db: &dyn RootDatabase,
    fingerprints: Option<OrdinaryFormFingerprintsInput>,
    request: FormRequest,
) -> Arc<EffectiveFormComposition> {
    let db = db.as_any().downcast_ref::<RootDatabaseImpl>().expect("prepared form source database");
    let snapshot = db.workspace_configs_snapshot();
    let rename = matches!(&request.purpose, FormPurpose::Rename(_));
    let (container, name) =
        request.directory.rsplit_once('/').unwrap_or(("", request.directory.as_str()));
    let container_aliases = inspection_container_aliases(container);
    let mut result = EffectiveFormComposition::default();
    let mut proved: Option<FormSource> = None;
    // An orphan can supply card content, but cannot attest the next overlay.
    let mut fragment = None;
    for (label, root) in &request.roots {
        let origin = format!("{label}:{}", request.directory);
        let mut report = |problem| result.problems.push(ProblemAt::new(&origin, problem));
        let is_extension = snapshot
            .paths
            .iter()
            .position(|(_, path)| path == root)
            .is_some_and(|index| snapshot.kinds.get(index) == Some(&RootKind::Extension));
        let active_format = db.inspection_root_format(root);
        let mut layouts: Vec<(String, bsl_metadata::source_layout::FormInspectionPaths)> =
            container_aliases
                .iter()
                .flat_map(|alias| {
                    form_inspection_layouts_for_format(alias, name, active_format)
                        .into_iter()
                        .map(move |layout| (alias.clone(), layout))
                })
                .collect();
        if root == &request.selected {
            if let Some(expected_managed) = &request.managed {
                layouts.retain(|(_, layout)| {
                    stdx::case::eq_ignore_case(&layout.managed, expected_managed)
                });
            }
        }
        let mut matched_layout = None;
        let mut descriptor_file = None;
        let mut identity: Option<InspectionIdentity> = None;
        let mut invalid_descriptor = None;
        let mut inline_proved_absent = false;
        for (alias, layout) in &layouts {
            let Some(file) = db.inspection_file_id(root, &layout.descriptor.relative) else {
                continue;
            };
            if db.file_is_unread(file) {
                matched_layout = Some(layout);
                descriptor_file = Some(file);
                break;
            }
            let text = db.file_text_ref(file);
            let kind = request.kind.xml_name();
            if let Some(inline_name) = &layout.descriptor.inline_item {
                let expected_owner = owner_kind_and_name_for_container(alias);
                match db.edt_owner_inline_index(file).lookup(
                    kind,
                    inline_name,
                    is_extension,
                    expected_owner,
                ) {
                    Ok(Some(id)) => {
                        matched_layout = Some(layout);
                        descriptor_file = Some(file);
                        identity = Some(id);
                        break;
                    }
                    Ok(None) => {
                        inline_proved_absent = true;
                        continue;
                    }
                    Err(error) => {
                        matched_layout = Some(layout);
                        descriptor_file = Some(file);
                        invalid_descriptor = Some(error.to_string());
                        break;
                    }
                }
            } else {
                matched_layout = Some(layout);
                descriptor_file = Some(file);
                let parsed = if is_extension {
                    InspectionIdentity::from_extension_form_xml(text, kind)
                } else {
                    InspectionIdentity::from_xml(text, kind)
                };
                match parsed {
                    Ok(id)
                        if !id.name.is_empty() && !stdx::case::eq_ignore_case(&id.name, name) =>
                    {
                        invalid_descriptor = Some(format!(
                            "Descriptor name mismatch: expected {name}, got {}",
                            id.name
                        ));
                    }
                    Ok(id) => identity = Some(id),
                    Err(error) => invalid_descriptor = Some(error.to_string()),
                }
                break;
            }
        }
        if descriptor_file.is_none() && inline_proved_absent {
            if rename && root == &request.selected {
                report(FormProblem::DescriptorUnavailable);
                break;
            }
            continue;
        }
        if rename && descriptor_file.is_none() {
            if root == &request.selected {
                report(FormProblem::DescriptorUnavailable);
                break;
            }
            continue;
        }
        if let (FormPurpose::Rename(Some(parent)), Some(file)) = (&request.purpose, descriptor_file)
        {
            let path = MetadataSymbolPath {
                owner_kind: parent.kind,
                owner_name: parent.name.clone(),
                members: Vec::new(),
            };
            match db.metadata_identity(file, &path) {
                Ok(identity) if identity == parent.identity => {}
                Ok(_) => continue,
                Err(error) => {
                    report(FormProblem::Rename(error));
                    break;
                }
            }
        }
        if let Some(error) = invalid_descriptor {
            report(FormProblem::InvalidDescriptor(error));
            break;
        }
        if rename && identity.is_none() {
            report(FormProblem::Rename(MetadataIdentityError::UnreadSource));
            break;
        }
        let form_type = identity.as_ref().and_then(|identity| identity.form_type.as_deref());
        if rename
            && (identity.as_ref().is_some_and(|identity| identity.uuid.is_nil())
                || !matches!(form_type, None | Some("Managed")))
        {
            report(FormProblem::Rename(MetadataIdentityError::UnreadSource));
            break;
        }
        let belonging = identity.as_ref().map_or(ObjectBelonging::Unknown, |i| i.object_belonging);
        let unknown_extension = is_extension && belonging == ObjectBelonging::Unknown;
        if rename && unknown_extension {
            report(FormProblem::UnprovedAdoption);
            break;
        }
        // Keep descriptor, managed content, ordinary sidecar, and binary fingerprint strictly
        // inside the descriptor's physical directory so leftover files from another format or
        // case-variant sibling owner directories cannot cross-pollinate.
        let declared_name = identity.as_ref().map(|id| id.name.as_str());
        let exact_base_dir = descriptor_file
            .and_then(|file| db.inspection_file_path(file))
            .and_then(|path| bsl_metadata::source_layout::descriptor_base_dir(&path));
        let layout_file_id = |layout: &bsl_metadata::source_layout::FormInspectionPaths,
                              rel: &str|
         -> Option<vfs::FileId> {
            if let Some(dir) = &exact_base_dir {
                let tail = layout.relative_to_descriptor_dir_for(rel, declared_name)?;
                return db.inspection_file_id_in_exact_dir(dir, &tail);
            }
            db.inspection_file_id(root, rel)
        };
        let read_layout_file = |layout: &bsl_metadata::source_layout::FormInspectionPaths,
                                rel: &str|
         -> Option<(vfs::FileId, Arc<str>)> {
            let id = layout_file_id(layout, rel)?;
            (!db.file_is_unread(id)).then(|| (id, db.file_text_ref(id).clone()))
        };
        let layout_fingerprint = |layout: &bsl_metadata::source_layout::FormInspectionPaths,
                                  sidecar_file: Option<vfs::FileId>|
         -> Option<
            bsl_metadata::inspection_sources::BinaryFingerprint,
        > {
            if let Some((bin_dir, bin_name)) = sidecar_file
                .and_then(|id| db.inspection_file_path(id))
                .and_then(|path| layout.binary_dir_and_name_from_sidecar(&path))
            {
                return db.ordinary_form_fingerprint_in_exact_dir(&bin_dir, bin_name);
            }
            if let Some(dir) = &exact_base_dir {
                let tail = layout.relative_to_descriptor_dir_for(&layout.binary, declared_name)?;
                return db.ordinary_form_fingerprint_in_exact_dir(dir, &tail);
            }
            db.ordinary_form_fingerprint(root, &layout.binary)
        };
        // When an adopted form omits <formType>, inherit the proven base form's type so an
        // ordinary sidecar can never be selected or overlaid onto a managed base form.
        let inherited_form_type = if belonging == ObjectBelonging::Adopted {
            proved
                .as_ref()
                .filter(|base| identity.as_ref().is_some_and(|id| id.adopts(&base.identity)))
                .and_then(|base| {
                    base.identity.form_type.as_deref().or(match &base.view {
                        FormView::Inspection(view) => Some(view.form_type.as_str()),
                        FormView::Managed(_) => Some("Managed"),
                    })
                })
        } else {
            None
        };
        let effective_form_type = form_type.or(inherited_form_type);
        // For an inline EDT owner `.mdo`, the descriptor is shared across English/Russian
        // content leaf dirs (`Forms` / `Формы`), so choose the sibling matching `effective_form_type`.
        let active_layout = matched_layout
            .map(|matched| {
                if matched.descriptor.inline_item.is_none() {
                    return matched;
                }
                let siblings = || {
                    std::iter::once(matched).chain(layouts.iter().filter_map(|(_, sibling)| {
                        (sibling.descriptor.relative == matched.descriptor.relative)
                            .then_some(sibling)
                    }))
                };
                match effective_form_type {
                    Some("Ordinary") => siblings()
                        .find(|cand| layout_file_id(cand, &cand.sidecar).is_some())
                        .or_else(|| {
                            fingerprints.and_then(|_| {
                                siblings().find(|cand| layout_fingerprint(cand, None).is_some())
                            })
                        })
                        .unwrap_or(matched),
                    Some("Managed") => siblings()
                        .find(|cand| layout_file_id(cand, &cand.managed).is_some())
                        .unwrap_or(matched),
                    _ => siblings()
                        .find(|cand| layout_file_id(cand, &cand.managed).is_some())
                        .or_else(|| {
                            siblings().find(|cand| layout_file_id(cand, &cand.sidecar).is_some())
                        })
                        .unwrap_or(matched),
                }
            })
            .or_else(|| {
                layouts
                    .iter()
                    .find_map(|(_, layout)| {
                        layout_file_id(layout, &layout.managed).is_some().then_some(layout)
                    })
                    .or_else(|| {
                        layouts.iter().find_map(|(_, layout)| {
                            layout_file_id(layout, &layout.sidecar).is_some().then_some(layout)
                        })
                    })
            });
        let managed = active_layout
            .and_then(|layout| read_layout_file(layout, &layout.managed))
            .filter(|(id, _)| {
                !(root == &request.selected
                    && request.managed_file.is_some_and(|expected| expected != *id))
            })
            .map(|(_, text)| text);
        let view = if rename {
            managed
                .ok_or_else(|| "managed_representation_unavailable".into())
                .and_then(|text| {
                    bsl_metadata::xml_parser::parse_form_xml(&text)
                        .map_err(|error| error.to_string())
                })
                .and_then(|form| {
                    if form.is_managed() {
                        Ok(FormView::Managed(form))
                    } else {
                        Err("managed_representation_unavailable".into())
                    }
                })
        } else {
            let sidecar_entry =
                active_layout.and_then(|layout| read_layout_file(layout, &layout.sidecar));
            let sidecar_file = sidecar_entry.as_ref().map(|(id, _)| *id);
            let sidecar = sidecar_entry.map(|(_, text)| text);
            if descriptor_file.is_none() && managed.is_none() && sidecar.is_none() {
                continue;
            }
            inspect_form(
                effective_form_type,
                managed.as_deref(),
                sidecar.as_deref(),
                name,
                &origin,
                || {
                    fingerprints.and_then(|_| {
                        active_layout.and_then(|layout| layout_fingerprint(layout, sidecar_file))
                    })
                },
            )
            .map(FormView::Inspection)
        };
        if unknown_extension {
            fragment = None;
            report(FormProblem::UnprovedAdoption);
            if identity.is_none() {
                report(FormProblem::DescriptorUnavailable);
            }
            if let Err(error) = view {
                report(FormProblem::ContentUnavailable(error));
            }
            continue;
        }
        let view = match view {
            Ok(view) => view,
            Err(error) => {
                report(FormProblem::ContentUnavailable(error));
                if rename {
                    break;
                }
                if form_type == Some("Ordinary") || belonging == ObjectBelonging::Own {
                    proved = None;
                    fragment = None;
                }
                continue;
            }
        };
        let inspection_problems = match &view {
            FormView::Managed(_) => Vec::new(),
            FormView::Inspection(view) => view
                .incomplete_reasons
                .iter()
                .map(|code| ProblemAt::new(&origin, FormProblem::Inspection(code.clone())))
                .collect(),
        };
        let Some(identity) = identity else {
            let FormView::Inspection(inspection) = &view else {
                unreachable!("a rename requires a descriptor");
            };
            let mut source = FormSource {
                identity: InspectionIdentity {
                    uuid: bsl_metadata::Uuid::nil(),
                    name: name.into(),
                    object_belonging: ObjectBelonging::Unknown,
                    extends: None,
                    form_type: Some(inspection.form_type.clone()),
                    template_type: None,
                },
                view,
                inspection_problems,
            };
            source.inspection_problem(&origin, FormProblem::DescriptorUnavailable);
            proved = None;
            fragment = Some(source);
            continue;
        };
        let mut source = FormSource { identity, view, inspection_problems };
        if belonging == ObjectBelonging::Adopted {
            if let Some(base) =
                proved.as_mut().filter(|base| source.identity.adopts(&base.identity))
            {
                base.apply_overlay(source);
                fragment = None;
            } else {
                if rename {
                    report(FormProblem::UnprovedAdoption);
                    break;
                }
                source.inspection_problem(&origin, FormProblem::UnprovedAdoption);
                fragment = Some(source);
            }
        } else if source.view.has_base_form() {
            report(FormProblem::UnprovedAdoption);
            fragment = None;
            if rename {
                break;
            }
        } else {
            proved = Some(source);
            fragment = None;
        }
    }
    result.effective = fragment.or(proved);
    Arc::new(result)
}

fn inspect_form(
    form_type: Option<&str>,
    managed: Option<&str>,
    sidecar: Option<&str>,
    name: &str,
    origin: &str,
    fingerprint: impl FnOnce() -> Option<BinaryFingerprint>,
) -> Result<FormInspection, String> {
    match (form_type, managed) {
        (Some("Managed"), None) => Err("managed_representation_unavailable".into()),
        (Some("Ordinary"), _) | (_, None) => {
            let sidecar =
                sidecar.ok_or_else(|| "ordinary_representation_unavailable".to_string())?;
            parse_prepared_ordinary_form_inspection(sidecar, name, fingerprint().as_ref(), origin)
        }
        (_, Some(text)) => {
            parse_managed_form_inspection(text, origin).map_err(|error| error.to_string())
        }
    }
}
