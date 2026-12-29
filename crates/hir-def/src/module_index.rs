use bsl_metadata::MdoType;
use rustc_hash::FxHashMap;
use std::sync::Arc;
use stdx::case::CaseExt;
use vfs::FileId;

use crate::body::{ExternalRef, ManagerType};
use crate::Name;

type NormalizedFormKey = (Option<(MdoType, String)>, String);
type NormalizedCommandKey = (Option<(&'static str, String)>, String);

/// Which place in the configuration a module file occupies.
///
/// Two files share a group exactly when they are two BODIES of one module — the base
/// configuration's and an extension's. Weaving is a property of that pair and not of the
/// module's kind, so a consumer asking "what else declares this same module" asks once here
/// instead of knowing whether it is holding a common module, an object module, a manager or
/// a record set — a question it answers wrong the moment a new kind appears.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BodyGroup {
    Common(String),
    Manager(ManagerType, String),
    Object(MdoType, String),
    RecordSet(MdoType, String),
    Form(NormalizedFormKey),
    Command(NormalizedCommandKey),
}

/// Approximate live heap bytes for Salsa's `memory_usage` report: each map's
/// table plus its owned `String` keys (and, for `common_modules_display`, its
/// owned `String` values too). New heap-owning fields must be added here too.
pub(crate) fn module_index_heap(v: &Arc<ModuleIndex>) -> usize {
    use crate::heap_estimate::map_table_bytes;

    let idx = &**v;
    let mut bytes = std::mem::size_of::<ModuleIndex>();

    bytes += map_table_bytes::<String, FileId>(idx.common_modules.len());
    bytes += idx.common_modules.keys().map(String::capacity).sum::<usize>();

    bytes += map_table_bytes::<String, Vec<FileId>>(idx.common_module_candidates.len());
    for (name, files) in &idx.common_module_candidates {
        bytes += name.capacity() + files.capacity() * std::mem::size_of::<FileId>();
    }

    bytes += map_table_bytes::<String, String>(idx.common_modules_display.len());
    for (k, v) in &idx.common_modules_display {
        bytes += k.capacity() + v.capacity();
    }

    bytes += map_table_bytes::<(ManagerType, String), FileId>(idx.managers.len());
    bytes += idx.managers.keys().map(|(_, s)| s.capacity()).sum::<usize>();
    bytes += map_table_bytes::<(ManagerType, String), Vec<FileId>>(idx.manager_candidates.len());
    bytes += idx
        .manager_candidates
        .iter()
        .map(|((_, name), files)| {
            name.capacity() + files.capacity() * std::mem::size_of::<FileId>()
        })
        .sum::<usize>();

    bytes += map_table_bytes::<(MdoType, String), FileId>(idx.object_modules.len());
    bytes += idx.object_modules.keys().map(|(_, s)| s.capacity()).sum::<usize>();
    bytes += map_table_bytes::<(MdoType, String), Vec<FileId>>(idx.object_module_candidates.len());
    bytes += idx
        .object_module_candidates
        .iter()
        .map(|((_, name), files)| {
            name.capacity() + files.capacity() * std::mem::size_of::<FileId>()
        })
        .sum::<usize>();

    bytes += map_table_bytes::<(MdoType, String), FileId>(idx.record_set_modules.len());
    bytes += idx.record_set_modules.keys().map(|(_, s)| s.capacity()).sum::<usize>();

    bytes += map_table_bytes::<NormalizedFormKey, FileId>(idx.forms.len());
    for (owner_key, form_name) in idx.forms.keys() {
        bytes += owner_key.as_ref().map_or(0, |(_, s)| s.capacity()) + form_name.capacity();
    }
    bytes += map_table_bytes::<(MdoType, String), Vec<FileId>>(idx.record_set_candidates.len());
    for ((_, name), files) in &idx.record_set_candidates {
        bytes += name.capacity() + files.capacity() * std::mem::size_of::<FileId>();
    }

    bytes += map_table_bytes::<FileId, BodyGroup>(idx.group_of_file.len());
    // The values own their strings, and the contract right above says every heap-owning field
    // is counted here. Counting only the table would understate the index by one module name
    // per file — systematically, and worse the longer the names.
    for group in idx.group_of_file.values() {
        bytes += match group {
            BodyGroup::Common(name) => name.capacity(),
            BodyGroup::Manager(_, name)
            | BodyGroup::Object(_, name)
            | BodyGroup::RecordSet(_, name) => name.capacity(),
            BodyGroup::Form((owner, form_name)) => {
                owner.as_ref().map(|(_, object)| object.capacity()).unwrap_or(0)
                    + form_name.capacity()
            }
            BodyGroup::Command((owner, cmd_name)) => {
                owner.as_ref().map(|(_, object)| object.capacity()).unwrap_or(0)
                    + cmd_name.capacity()
            }
        };
    }

    bytes += map_table_bytes::<NormalizedFormKey, Vec<FileId>>(idx.form_candidates.len());
    for ((owner_key, form_name), files) in &idx.form_candidates {
        bytes += owner_key.as_ref().map_or(0, |(_, s)| s.capacity())
            + form_name.capacity()
            + files.capacity() * std::mem::size_of::<FileId>();
    }

    bytes += map_table_bytes::<NormalizedCommandKey, Vec<FileId>>(idx.command_candidates.len());
    for ((owner_key, cmd_name), files) in &idx.command_candidates {
        bytes += owner_key.as_ref().map_or(0, |(_, s)| s.capacity())
            + cmd_name.capacity()
            + files.capacity() * std::mem::size_of::<FileId>();
    }

    bytes
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleIndex {
    common_modules: FxHashMap<String, FileId>,
    common_module_candidates: FxHashMap<String, Vec<FileId>>,

    common_modules_display: FxHashMap<String, String>,

    managers: FxHashMap<(ManagerType, String), FileId>,
    manager_candidates: FxHashMap<(ManagerType, String), Vec<FileId>>,

    object_modules: FxHashMap<(MdoType, String), FileId>,
    object_module_candidates: FxHashMap<(MdoType, String), Vec<FileId>>,

    record_set_modules: FxHashMap<(MdoType, String), FileId>,
    record_set_candidates: FxHashMap<(MdoType, String), Vec<FileId>>,

    forms: FxHashMap<NormalizedFormKey, FileId>,
    form_candidates: FxHashMap<NormalizedFormKey, Vec<FileId>>,

    command_candidates: FxHashMap<NormalizedCommandKey, Vec<FileId>>,

    /// The place each file occupies, so a holder of a `FileId` alone can find the other
    /// bodies of the same module without first deciding what kind of module it is.
    group_of_file: FxHashMap<FileId, BodyGroup>,
}

impl ModuleIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build the path-derived index. The input is sorted by path here, and
    /// same-name collisions (a module adopted by a configuration extension
    /// shares its base module's name) are FIRST-wins, which makes the winner
    /// independent of the caller's iteration order.
    ///
    /// It does NOT make the base configuration win. Path order and root
    /// topology are different orders, and they disagree whenever an extension's
    /// directory sorts before the configuration's — then this index answers with
    /// the extension body and the base declaration is the one that disappears
    /// (see `candidates_follow_path_order_and_not_root_topology`). This index is
    /// the topology-blind fallback: a consumer that must not lose the base
    /// declaration ranks `common_module_candidates` by config-root rank itself,
    /// and one holding a caller file resolves through the config-scoped
    /// `ConfigsDatabase::resolve_common_module_file_candidates` instead.
    pub fn build_from_paths<'a>(paths: impl Iterator<Item = (FileId, &'a str)>) -> Self {
        let mut paths: Vec<(FileId, &str)> = paths.collect();
        paths.sort_unstable_by_key(|&(_, path)| path);

        let mut index = Self::new();

        for (file_id, path) in paths {
            let normalized = path.replace('\\', "/");

            if let Some(form_key) = parse_form_module_path(&normalized) {
                let owner = form_key.owner.map(|(mdo_type, object)| {
                    (mdo_type, stdx::unicode::normalize_nfc(object.as_str()).fold_lower())
                });
                let form_lower =
                    stdx::unicode::normalize_nfc(form_key.form_name.as_str()).fold_lower();
                index.forms.entry((owner.clone(), form_lower.clone())).or_insert(file_id);
                let key = (owner, form_lower);
                index.form_candidates.entry(key.clone()).or_default().push(file_id);
                index.group_of_file.insert(file_id, BodyGroup::Form(key));
                continue;
            }

            if let Some(cmd_key) = parse_command_module_key(&normalized) {
                index.command_candidates.entry(cmd_key.clone()).or_default().push(file_id);
                index.group_of_file.insert(file_id, BodyGroup::Command(cmd_key));
                continue;
            }

            let Some((module_type, name, file_kind)) = parse_module_path(&normalized) else {
                continue;
            };
            let nfc_name = stdx::unicode::normalize_nfc(&name);
            let lower = nfc_name.fold_lower();

            match file_kind {
                ModuleFileKind::Common => {
                    index
                        .common_modules_display
                        .entry(lower.clone())
                        .or_insert_with(|| nfc_name.into_owned());
                    index.common_modules.entry(lower.clone()).or_insert(file_id);
                    index.common_module_candidates.entry(lower.clone()).or_default().push(file_id);
                    index.group_of_file.insert(file_id, BodyGroup::Common(lower));
                }
                ModuleFileKind::Manager => {
                    if let Some(manager_type) = module_type.to_manager_type() {
                        index.managers.entry((manager_type, lower.clone())).or_insert(file_id);
                        index
                            .manager_candidates
                            .entry((manager_type, lower.clone()))
                            .or_default()
                            .push(file_id);
                        index
                            .group_of_file
                            .insert(file_id, BodyGroup::Manager(manager_type, lower));
                    }
                }
                ModuleFileKind::Object => {
                    if let Some(mdo_type) = module_type.to_mdo_type() {
                        index.object_modules.entry((mdo_type, lower.clone())).or_insert(file_id);
                        index
                            .object_module_candidates
                            .entry((mdo_type, lower.clone()))
                            .or_default()
                            .push(file_id);
                        index.group_of_file.insert(file_id, BodyGroup::Object(mdo_type, lower));
                    }
                }
                ModuleFileKind::RecordSet => {
                    if let Some(mdo_type) = module_type.to_mdo_type() {
                        index
                            .record_set_modules
                            .entry((mdo_type, lower.clone()))
                            .or_insert(file_id);
                        index
                            .record_set_candidates
                            .entry((mdo_type, lower.clone()))
                            .or_default()
                            .push(file_id);
                        index.group_of_file.insert(file_id, BodyGroup::RecordSet(mdo_type, lower));
                    }
                }
            }
        }

        index
    }

    pub fn resolve(&self, external_ref: &ExternalRef) -> Option<FileId> {
        match external_ref {
            ExternalRef::QualifiedCall { receiver, .. } => self.resolve_common_module(receiver),
            ExternalRef::ManagerAccess { manager_type, object_name, .. } => {
                self.resolve_manager(*manager_type, object_name)
            }
        }
    }

    pub fn resolve_common_module(&self, name: &Name) -> Option<FileId> {
        self.common_modules.get(&norm_key(name.as_str())).copied()
    }

    /// EVERY body declaring this common module name, in path order.
    ///
    /// A configuration extension adopts its base module's name, so one name can have
    /// several bodies. [`ModuleIndex::resolve_common_module`] answers with one of them and
    /// cannot say which root it came from; a consumer that must not lose the base
    /// declaration — or must see the interceptors beside it — walks these and orders them
    /// by config-root rank itself, which this path-derived index does not know.
    pub fn common_module_candidates(&self, name: &Name) -> &[FileId] {
        self.common_module_candidates
            .get(&norm_key(name.as_str()))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Canonical (original-case) name of a common module, or `None` if no such module
    /// is known. Used to give `ОбщийМодуль("имя")` a `TypeKind::CommonModule` whose name
    /// is case-stable, so the same module never interns to two distinct types.
    pub fn canonical_common_module_name(&self, name: &Name) -> Option<&str> {
        self.common_modules_display.get(&norm_key(name.as_str())).map(String::as_str)
    }

    pub fn resolve_manager(&self, manager_type: ManagerType, name: &Name) -> Option<FileId> {
        self.managers.get(&(manager_type, norm_key(name.as_str()))).copied()
    }

    pub fn manager_candidates(&self, manager_type: ManagerType, name: &Name) -> &[FileId] {
        self.manager_candidates
            .get(&(manager_type, norm_key(name.as_str())))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn resolve_object_module(&self, mdo_type: MdoType, name: &Name) -> Option<FileId> {
        self.object_modules.get(&(mdo_type, norm_key(name.as_str()))).copied()
    }

    pub fn object_module_candidates(&self, mdo_type: MdoType, name: &Name) -> &[FileId] {
        self.object_module_candidates
            .get(&(mdo_type, norm_key(name.as_str())))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Every OTHER body of the module `file` belongs to, in path order.
    ///
    /// The answer excludes `file` itself, so a caller holding one declaration gets exactly
    /// the bodies that may weave onto it. Empty when the file is not a module this index
    /// recognises, or when it is the only body there is.
    pub fn sibling_bodies(&self, file: FileId) -> Vec<FileId> {
        let Some(group) = self.group_of_file.get(&file) else {
            return Vec::new();
        };
        let bodies: &[FileId] = match group {
            BodyGroup::Common(name) => {
                self.common_module_candidates.get(name).map(Vec::as_slice).unwrap_or_default()
            }
            BodyGroup::Manager(kind, name) => self
                .manager_candidates
                .get(&(*kind, name.clone()))
                .map(Vec::as_slice)
                .unwrap_or_default(),
            BodyGroup::Object(kind, name) => self
                .object_module_candidates
                .get(&(*kind, name.clone()))
                .map(Vec::as_slice)
                .unwrap_or_default(),
            BodyGroup::RecordSet(kind, name) => self
                .record_set_candidates
                .get(&(*kind, name.clone()))
                .map(Vec::as_slice)
                .unwrap_or_default(),
            BodyGroup::Form(key) => {
                self.form_candidates.get(key).map(Vec::as_slice).unwrap_or_default()
            }
            BodyGroup::Command(key) => {
                self.command_candidates.get(key).map(Vec::as_slice).unwrap_or_default()
            }
        };
        bodies.iter().copied().filter(|&other| other != file).collect()
    }

    /// EVERY body of this record-set module, in path order. See
    /// [`ModuleIndex::common_module_candidates`] for why a consumer walks these instead of
    /// taking the single answer.
    pub fn record_set_candidates(&self, mdo_type: MdoType, name: &Name) -> &[FileId] {
        self.record_set_candidates
            .get(&(mdo_type, norm_key(name.as_str())))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn resolve_record_set_module(&self, mdo_type: MdoType, name: &Name) -> Option<FileId> {
        self.record_set_modules.get(&(mdo_type, norm_key(name.as_str()))).copied()
    }

    pub fn resolve_form_module(
        &self,
        owner: Option<(MdoType, &Name)>,
        form_name: &Name,
    ) -> Option<FileId> {
        let owner_key = owner.map(|(mdo_type, name)| (mdo_type, norm_key(name.as_str())));
        self.forms.get(&(owner_key, norm_key(form_name.as_str()))).copied()
    }

    pub fn form_module_candidates(
        &self,
        owner: Option<(MdoType, &Name)>,
        form_name: &Name,
    ) -> &[FileId] {
        let owner_key = owner.map(|(mdo_type, name)| (mdo_type, norm_key(name.as_str())));
        self.form_candidates
            .get(&(owner_key, norm_key(form_name.as_str())))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn common_module_count(&self) -> usize {
        self.common_modules.len()
    }

    pub fn manager_count(&self) -> usize {
        self.managers.len()
    }

    pub fn object_module_count(&self) -> usize {
        self.object_modules.len()
    }

    pub fn record_set_module_count(&self) -> usize {
        self.record_set_modules.len()
    }

    /// The canonical spelling of the common module whose body is `file`, or `None` when
    /// the path index does not place it in a common module.
    pub fn common_module_display_name_for_file(&self, file: FileId) -> Option<&str> {
        let BodyGroup::Common(lower) = self.group_of_file.get(&file)? else { return None };
        Some(self.common_modules_display.get(lower).map(String::as_str).unwrap_or(lower))
    }

    pub fn common_module_display_names(&self) -> impl Iterator<Item = &str> {
        self.common_modules.keys().map(|lower| {
            self.common_modules_display.get(lower).map(|s| s.as_str()).unwrap_or(lower)
        })
    }

    pub fn common_module_names(&self) -> impl Iterator<Item = &str> {
        self.common_modules.keys().map(|s| s.as_str())
    }

    /// Resolve a path-derived [`ModuleKey`] back to its `FileId`, mirroring the
    /// per-kind `resolve_*` routes used during dependency resolution.
    pub fn resolve_module_key(&self, key: &ModuleKey) -> Option<FileId> {
        let name = Name::new(key.name());
        match key {
            ModuleKey::Common { .. } => self.resolve_common_module(&name),
            ModuleKey::Manager { mdo_type, .. } => {
                self.resolve_manager(ManagerType::from_mdo_type(*mdo_type)?, &name)
            }
            ModuleKey::Object { mdo_type, .. } => self.resolve_object_module(*mdo_type, &name),
            ModuleKey::RecordSet { mdo_type, .. } => {
                self.resolve_record_set_module(*mdo_type, &name)
            }
        }
    }

    /// Every candidate body matching `key` across the base configuration and extensions.
    pub fn resolve_module_key_candidates(&self, key: &ModuleKey) -> &[FileId] {
        let name = Name::new(key.name());
        match key {
            ModuleKey::Common { .. } => self.common_module_candidates(&name),
            ModuleKey::Manager { mdo_type, .. } => match ManagerType::from_mdo_type(*mdo_type) {
                Some(manager_type) => self.manager_candidates(manager_type, &name),
                None => &[],
            },
            ModuleKey::Object { mdo_type, .. } => self.object_module_candidates(*mdo_type, &name),
            ModuleKey::RecordSet { mdo_type, .. } => self.record_set_candidates(*mdo_type, &name),
        }
    }
}

/// A durable, path-derived identity for an indexed BSL module. The role plus the
/// metadata-object type and object name fully determine which module file the
/// name belongs to, so it round-trips: [`module_key_for_path`] derives it from a
/// path and [`ModuleIndex::resolve_module_key`] resolves it back to a `FileId`
/// in the current revision. Common modules carry no metadata-object type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleKey {
    Common { name: String },
    Manager { mdo_type: MdoType, name: String },
    Object { mdo_type: MdoType, name: String },
    RecordSet { mdo_type: MdoType, name: String },
}

impl ModuleKey {
    pub fn name(&self) -> &str {
        match self {
            ModuleKey::Common { name }
            | ModuleKey::Manager { name, .. }
            | ModuleKey::Object { name, .. }
            | ModuleKey::RecordSet { name, .. } => name,
        }
    }

    /// The metadata-object type, or `None` for common modules.
    pub fn mdo_type(&self) -> Option<MdoType> {
        match self {
            ModuleKey::Common { .. } => None,
            ModuleKey::Manager { mdo_type, .. }
            | ModuleKey::Object { mdo_type, .. }
            | ModuleKey::RecordSet { mdo_type, .. } => Some(*mdo_type),
        }
    }
}

/// Derive a [`ModuleKey`] from a module file path. Returns `None` for files that
/// are not indexable user modules (forms, commands, non-module files).
pub fn module_key_for_path(path: &str) -> Option<ModuleKey> {
    let normalized = path.replace('\\', "/");
    let (module_type, name, file_kind) = parse_module_path(&normalized)?;
    let name = stdx::unicode::normalize_nfc(&name).into_owned();
    Some(match file_kind {
        ModuleFileKind::Common => ModuleKey::Common { name },
        ModuleFileKind::Manager => {
            ModuleKey::Manager { mdo_type: module_type.to_mdo_type()?, name }
        }
        ModuleFileKind::Object => ModuleKey::Object { mdo_type: module_type.to_mdo_type()?, name },
        ModuleFileKind::RecordSet => {
            ModuleKey::RecordSet { mdo_type: module_type.to_mdo_type()?, name }
        }
    })
}

fn norm_key(s: &str) -> String {
    stdx::unicode::normalize_nfc(s).fold_lower()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModulePathType {
    CommonModule,
    Document,
    Catalog,
    DataProcessor,
    Report,
    InformationRegister,
    AccumulationRegister,
    AccountingRegister,
    CalculationRegister,
    ChartOfCharacteristicTypes,
    ChartOfAccounts,
    ChartOfCalculationTypes,
    BusinessProcess,
    Task,
    Enum,
    ExchangePlan,
    ExternalDataSource,
    Constant,
    Queue,
}

impl ModulePathType {
    fn to_manager_type(self) -> Option<ManagerType> {
        Some(match self {
            ModulePathType::CommonModule => return None,
            ModulePathType::Document => ManagerType::Documents,
            ModulePathType::Catalog => ManagerType::Catalogs,
            ModulePathType::DataProcessor => ManagerType::DataProcessors,
            ModulePathType::Report => ManagerType::Reports,
            ModulePathType::InformationRegister => ManagerType::InformationRegisters,
            ModulePathType::AccumulationRegister => ManagerType::AccumulationRegisters,
            ModulePathType::AccountingRegister => ManagerType::AccountingRegisters,
            ModulePathType::CalculationRegister => ManagerType::CalculationRegisters,
            ModulePathType::ChartOfCharacteristicTypes => ManagerType::ChartsOfCharacteristicTypes,
            ModulePathType::ChartOfAccounts => ManagerType::ChartsOfAccounts,
            ModulePathType::ChartOfCalculationTypes => ManagerType::ChartsOfCalculationTypes,
            ModulePathType::BusinessProcess => ManagerType::BusinessProcesses,
            ModulePathType::Task => ManagerType::Tasks,
            ModulePathType::Enum => ManagerType::Enums,
            ModulePathType::ExchangePlan => ManagerType::ExchangePlans,
            ModulePathType::ExternalDataSource => ManagerType::ExternalDataSources,
            ModulePathType::Constant => ManagerType::Constants,
            ModulePathType::Queue => ManagerType::Queues,
        })
    }

    fn from_mdo(mdo: MdoType) -> Option<Self> {
        Some(match mdo {
            MdoType::CommonModule => ModulePathType::CommonModule,
            MdoType::Document => ModulePathType::Document,
            MdoType::Catalog => ModulePathType::Catalog,
            MdoType::DataProcessor => ModulePathType::DataProcessor,
            MdoType::Report => ModulePathType::Report,
            MdoType::InformationRegister => ModulePathType::InformationRegister,
            MdoType::AccumulationRegister => ModulePathType::AccumulationRegister,
            MdoType::AccountingRegister => ModulePathType::AccountingRegister,
            MdoType::CalculationRegister => ModulePathType::CalculationRegister,
            MdoType::ChartOfCharacteristicTypes => ModulePathType::ChartOfCharacteristicTypes,
            MdoType::ChartOfAccounts => ModulePathType::ChartOfAccounts,
            MdoType::ChartOfCalculationTypes => ModulePathType::ChartOfCalculationTypes,
            MdoType::BusinessProcess => ModulePathType::BusinessProcess,
            MdoType::Task => ModulePathType::Task,
            MdoType::Enum => ModulePathType::Enum,
            MdoType::ExchangePlan => ModulePathType::ExchangePlan,
            MdoType::ExternalDataSource => ModulePathType::ExternalDataSource,
            MdoType::Constant => ModulePathType::Constant,
            MdoType::Queue => ModulePathType::Queue,
            _ => return None,
        })
    }

    fn to_mdo_type(self) -> Option<MdoType> {
        Some(match self {
            ModulePathType::CommonModule => return None,
            ModulePathType::Document => MdoType::Document,
            ModulePathType::Catalog => MdoType::Catalog,
            ModulePathType::DataProcessor => MdoType::DataProcessor,
            ModulePathType::Report => MdoType::Report,
            ModulePathType::InformationRegister => MdoType::InformationRegister,
            ModulePathType::AccumulationRegister => MdoType::AccumulationRegister,
            ModulePathType::AccountingRegister => MdoType::AccountingRegister,
            ModulePathType::CalculationRegister => MdoType::CalculationRegister,
            ModulePathType::ChartOfCharacteristicTypes => MdoType::ChartOfCharacteristicTypes,
            ModulePathType::ChartOfAccounts => MdoType::ChartOfAccounts,
            ModulePathType::ChartOfCalculationTypes => MdoType::ChartOfCalculationTypes,
            ModulePathType::BusinessProcess => MdoType::BusinessProcess,
            ModulePathType::Task => MdoType::Task,
            ModulePathType::Enum => MdoType::Enum,
            ModulePathType::ExchangePlan => MdoType::ExchangePlan,
            ModulePathType::ExternalDataSource => MdoType::ExternalDataSource,
            ModulePathType::Constant => MdoType::Constant,
            ModulePathType::Queue => MdoType::Queue,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModuleFileKind {
    Common,
    Manager,
    Object,
    RecordSet,
}

/// Which directory spellings name a collection is decided once, in
/// `bsl_metadata::module_path::collection_directory`: a dump written with `Ё`
/// names the same collection as one written with `Е`, and the metadata builder in
/// `ide-db` must agree with this index about that, or a module gets metadata here
/// and no index entry there.
fn module_path_type_from_segment(segment: &str) -> Option<ModulePathType> {
    ModulePathType::from_mdo(bsl_metadata::module_path::collection_directory(segment)?)
}

/// A durable, path-derived identity for a form module. A managed form module lives
/// at `…/Ext/Form/Module.bsl`; the owner is the metadata object whose `Forms/`
/// directory contains it, or `None` for a common form (`CommonForms/…`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormKey {
    pub owner: Option<(MdoType, String)>,
    pub form_name: String,
}

/// Parse a form module path into its owner + form name, or `None` if the path is
/// not a managed form module. Mirrors the authoritative detection in
/// `ide-db/src/metadata.rs` (managed-form suffix `…/Ext/Form/Module.bsl`),
/// including its service-folder matching policy (`bsl_conventions`, ASCII-ci):
/// a path this parser accepts but `metadata.rs` would not loads no
/// `module_metadata.form`, so sharing one policy keeps the form pass from
/// claiming a form whose metadata never loads.
pub fn parse_form_module_path(path: &str) -> Option<FormKey> {
    let normalized = path.replace('\\', "/");
    match bsl_metadata::module_path::parse_form_module_path(&normalized)? {
        bsl_metadata::module_path::FormModulePath::Common { form_name, .. } => {
            Some(FormKey { owner: None, form_name: form_name.to_string() })
        }
        bsl_metadata::module_path::FormModulePath::Object {
            collection,
            object_name,
            form_name,
            ..
        } => {
            let mdo_type = module_path_type_from_segment(collection)?.to_mdo_type()?;
            Some(FormKey {
                owner: Some((mdo_type, object_name.to_string())),
                form_name: form_name.to_string(),
            })
        }
    }
}

// shortcut: path-only parsing follows module_path invariant 4 (Designer `Ext` wins over an EDT
// command named `Ext` under an object named `CommonCommands`), upgrade only if ModuleIndex carries source format
fn parse_command_module_key(normalized: &str) -> Option<NormalizedCommandKey> {
    let parsed = bsl_metadata::module_path::parse_command_module_path(normalized)?;
    let (owner, cmd_name) = match parsed {
        bsl_metadata::module_path::CommandModulePath::Common { command_name, .. } => {
            (None, command_name)
        }
        bsl_metadata::module_path::CommandModulePath::Object {
            collection,
            object_name,
            command_name,
            ..
        } => {
            let canonical_collection =
                bsl_metadata::module_path::canonical_collection_dir(collection)?;
            (Some((canonical_collection, norm_key(object_name))), command_name)
        }
    };
    Some((owner, norm_key(cmd_name)))
}

fn parse_module_path(path: &str) -> Option<(ModulePathType, String, ModuleFileKind)> {
    use bsl_conventions::ConventionalName as Conv;
    let parts: Vec<&str> = path.split('/').collect();
    let file_kind = parts.last().copied().and_then(bsl_conventions::conventional_of);

    // Structure comes from the shared specification; the spelling table stays
    // here, because this index accepts `Ё` variants the metadata builder does not.
    let split = bsl_metadata::module_path::split_module_path_with_edt_ext(path, |segment| {
        module_path_type_from_segment(segment).is_some()
    })?;
    let mod_type = module_path_type_from_segment(split.collection)?;
    let name = split.object_name.to_string();

    if mod_type == ModulePathType::CommonModule {
        if file_kind == Some(Conv::Module) {
            return Some((mod_type, name, ModuleFileKind::Common));
        }
    } else {
        match file_kind {
            Some(Conv::ManagerModule) => return Some((mod_type, name, ModuleFileKind::Manager)),
            Some(Conv::ObjectModule) => return Some((mod_type, name, ModuleFileKind::Object)),
            // Only a constant owns a value-manager module, and it is object-like: its
            // receiver is `КонстантаМенеджерЗначения.<Имя>`, reached through
            // `СоздатьМенеджерЗначения()`, never through `Константы.<Имя>`. A constant
            // has no `ObjectModule.bsl`, so the object slot is free.
            Some(Conv::ValueManagerModule) if mod_type == ModulePathType::Constant => {
                return Some((mod_type, name, ModuleFileKind::Object))
            }
            Some(Conv::RecordSetModule) => {
                return Some((mod_type, name, ModuleFileKind::RecordSet))
            }
            _ => {}
        }
    }

    None
}

/// Per-component match modes for a module path RELATIVE to a configuration
/// root, by the dump grammar: conventional positions fold, NAME positions
/// (object, form, command) stay exact — even an object named `Ext` keeps its
/// case. `None` means the layout is not a module path this grammar knows; the
/// caller then resolves exactly, the historical behaviour.
pub fn module_path_segment_modes(rel: &str) -> Option<Vec<bsl_conventions::SegmentMatch>> {
    use bsl_conventions::{conventional_of, ConventionalName as Conv, SegmentMatch as M};
    let normalized = rel.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let at = |i: usize, name: Conv| conventional_of(parts[i]) == Some(name);
    let is_forms = |i: usize| at(i, Conv::Forms) || parts[i].fold_lower() == "формы";
    let is_commands = |i: usize| at(i, Conv::Commands) || parts[i].fold_lower() == "команды";
    let is_eds = |i: usize| {
        parts[i].eq_ignore_ascii_case("ExternalDataSources")
            || parts[i].fold_lower() == "внешниеисточникиданных"
    };
    let is_eds_nested = |i: usize| {
        parts[i].eq_ignore_ascii_case("Tables")
            || parts[i].eq_ignore_ascii_case("Cubes")
            || parts[i].fold_lower() == "таблицы"
            || parts[i].fold_lower() == "кубы"
    };
    match parts.len() {
        2 if at(0, Conv::Ext) || at(0, Conv::Configuration) => Some(vec![M::Ci, M::Ci]),
        3 if bsl_metadata::module_path::is_known_collection_dir(parts[0])
            || parts[0].eq_ignore_ascii_case("CommonForms")
            || parts[0].eq_ignore_ascii_case("CommonCommands")
            || parts[0].eq_ignore_ascii_case("HTTPServices")
            || parts[0].eq_ignore_ascii_case("WebServices")
            || parts[0].eq_ignore_ascii_case("IntegrationServices")
            || parts[0].fold_lower() == "общиеформы"
            || parts[0].fold_lower() == "общиекоманды"
            || parts[0].fold_lower() == "httpсервисы"
            || parts[0].fold_lower() == "webсервисы"
            || parts[0].fold_lower() == "сервисыинтеграции" =>
        {
            Some(vec![M::Ci, M::Exact, M::Ci])
        }
        4 if at(2, Conv::Ext) => Some(vec![M::Ci, M::Exact, M::Ci, M::Ci]),
        5 if at(2, Conv::Ext) && at(3, Conv::Form) => {
            Some(vec![M::Ci, M::Exact, M::Ci, M::Ci, M::Ci])
        }
        5 if is_forms(2) || is_commands(2) || (is_eds(0) && is_eds_nested(2)) => {
            Some(vec![M::Ci, M::Exact, M::Ci, M::Exact, M::Ci])
        }
        6 if (is_commands(2) || (is_eds(0) && is_eds_nested(2))) && at(4, Conv::Ext) => {
            Some(vec![M::Ci, M::Exact, M::Ci, M::Exact, M::Ci, M::Ci])
        }
        7 if is_forms(2) && at(4, Conv::Ext) && at(5, Conv::Form) => {
            Some(vec![M::Ci, M::Exact, M::Ci, M::Exact, M::Ci, M::Ci, M::Ci])
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_case_variant_form_module_path_is_still_a_form() {
        let key = super::parse_form_module_path("Catalogs/C/Forms/F/EXT/FORM/MODULE.BSL")
            .expect("регистровый близнец форменного пути распознаётся");
        assert_eq!(key.form_name, "F");
    }

    /// Позиция имени формы и объекта — имена, их регистр значим и сохраняется.
    #[test]
    fn form_and_object_names_keep_their_case() {
        let key = super::parse_form_module_path("Catalogs/ТОВАРЫ/Forms/ФОРМА/Ext/Form/Module.bsl")
            .expect("нижнерегистровые сервисные сегменты с именами в любом регистре");
        assert_eq!(key.form_name, "ФОРМА");
        assert_eq!(key.owner.as_ref().map(|(_, o)| o.as_str()), Some("ТОВАРЫ"));
    }

    #[test]
    fn external_data_source_nested_tables_and_cubes_have_segment_modes() {
        use bsl_conventions::SegmentMatch as M;
        assert_eq!(
            super::module_path_segment_modes("ExternalDataSources/Db/Tables/T/RecordSetModule.bsl"),
            Some(vec![M::Ci, M::Exact, M::Ci, M::Exact, M::Ci])
        );
        assert_eq!(
            super::module_path_segment_modes(
                "ExternalDataSources/Db/Cubes/C/Ext/ManagerModule.bsl"
            ),
            Some(vec![M::Ci, M::Exact, M::Ci, M::Exact, M::Ci, M::Ci])
        );
    }

    /// Имя объекта может совпадать с именем коллекции. Тип берётся по позиции в
    /// жёсткой форме `<Коллекция>/<Имя>/Ext/<Модуль>.bsl`, иначе обход с конца
    /// принимает имя объекта за тип и индексирует модуль под именем `Ext`.
    #[test]
    fn object_named_like_a_collection_is_indexed_under_its_own_name() {
        for (path, expected_type, expected_name) in [
            ("/Documents/Constants/Ext/ManagerModule.bsl", ModulePathType::Document, "Constants"),
            ("/Documents/Documents/Ext/ManagerModule.bsl", ModulePathType::Document, "Documents"),
            (
                "/Catalogs/Перечисления/Ext/ObjectModule.bsl",
                ModulePathType::Catalog,
                "Перечисления",
            ),
            // Каталог-предок может называться как коллекция.
            ("/Documents/Catalogs/Товары/ManagerModule.bsl", ModulePathType::Catalog, "Товары"),
            (
                "/home/Documents/Catalogs/Товары/ManagerModule.bsl",
                ModulePathType::Catalog,
                "Товары",
            ),
            // Сегмент `Ext` не обязателен.
            (
                "/CommonModules/ПервыйОбщийМодуль/Module.bsl",
                ModulePathType::CommonModule,
                "ПервыйОбщийМодуль",
            ),
            ("/Catalogs/Constants/ManagerModule.bsl", ModulePathType::Catalog, "Constants"),
            // Написание каталога через `ё` называет ту же коллекцию, и решает это
            // одна таблица на оба слоя — иначе модуль попадает в индекс здесь и
            // остаётся без метаданных там (или наоборот).
            ("Отчёты/Продажи/Ext/ManagerModule.bsl", ModulePathType::Report, "Продажи"),
            ("Отчеты/Продажи/Ext/ManagerModule.bsl", ModulePathType::Report, "Продажи"),
            (
                "РегистрыРасчёта/Начисления/Ext/RecordSetModule.bsl",
                ModulePathType::CalculationRegister,
                "Начисления",
            ),
            // Кратчайшая форма: относительный путь без служебного уровня.
            ("Documents/ПКО/ManagerModule.bsl", ModulePathType::Document, "ПКО"),
            ("CommonModules/Общий/Module.bsl", ModulePathType::CommonModule, "Общий"),
            // Контроль: обычное имя работало и раньше.
            ("/Documents/ПКО/Ext/ManagerModule.bsl", ModulePathType::Document, "ПКО"),
        ] {
            let (mod_type, name, _kind) =
                super::parse_module_path(path).unwrap_or_else(|| panic!("{path} must parse"));
            assert_eq!(mod_type, expected_type, "{path}");
            assert_eq!(name, expected_name, "{path}");
        }
    }

    use super::*;

    #[test]
    fn test_parse_common_module_path() {
        let path = "src/CommonModules/ОбщегоНазначения/Ext/Module.bsl";
        let result = parse_module_path(path);
        assert_eq!(
            result,
            Some((
                ModulePathType::CommonModule,
                "ОбщегоНазначения".to_string(),
                ModuleFileKind::Common,
            )),
        );
    }

    #[test]
    fn test_parse_document_path() {
        let path = "Documents/ПриходнаяНакладная/Ext/ManagerModule.bsl";
        let result = parse_module_path(path);
        assert_eq!(
            result,
            Some((
                ModulePathType::Document,
                "ПриходнаяНакладная".to_string(),
                ModuleFileKind::Manager,
            )),
        );

        let object_path = "Documents/ПриходнаяНакладная/Ext/ObjectModule.bsl";
        assert_eq!(
            parse_module_path(object_path),
            Some((
                ModulePathType::Document,
                "ПриходнаяНакладная".to_string(),
                ModuleFileKind::Object,
            )),
        );
    }

    #[test]
    fn value_manager_module_does_not_replace_constant_manager_module() {
        let manager = FileId::from_raw(1);
        let value_manager = FileId::from_raw(2);
        let index = ModuleIndex::build_from_paths(
            [
                (manager, "Constants/ИспользоватьОсобыеУсловияТруда/Ext/ManagerModule.bsl"),
                (
                    value_manager,
                    "Constants/ИспользоватьОсобыеУсловияТруда/Ext/ValueManagerModule.bsl",
                ),
            ]
            .into_iter(),
        );

        assert_eq!(
            index.resolve_manager(
                ManagerType::Constants,
                &Name::new("ИспользоватьОсобыеУсловияТруда")
            ),
            Some(manager),
        );
    }

    /// A constant's value-manager module is indexed as its OBJECT module: a call through
    /// `Константы.X` (the manager) must not reach it, and it is not a sibling body of the
    /// constant's manager module.
    #[test]
    fn value_manager_module_is_a_constant_object_module_not_a_manager() {
        let manager = FileId::from_raw(1);
        let value_manager = FileId::from_raw(2);
        let index = ModuleIndex::build_from_paths(
            [
                (manager, "Constants/К/Ext/ManagerModule.bsl"),
                (value_manager, "Constants/К/Ext/ValueManagerModule.bsl"),
            ]
            .into_iter(),
        );
        let name = Name::new("К");

        assert_eq!(index.manager_candidates(ManagerType::Constants, &name), &[manager]);
        assert!(index.sibling_bodies(manager).is_empty());
        assert!(index.sibling_bodies(value_manager).is_empty());
        assert_eq!(index.resolve_object_module(MdoType::Constant, &name), Some(value_manager));
        assert_eq!(index.object_module_candidates(MdoType::Constant, &name), &[value_manager]);
        assert_eq!(
            module_key_for_path("Constants/К/Ext/ValueManagerModule.bsl"),
            Some(ModuleKey::Object { mdo_type: MdoType::Constant, name: "К".to_string() }),
        );
    }

    /// Only constants own a value-manager module; the same file name under any other
    /// collection is not a module this index knows.
    #[test]
    fn value_manager_module_of_a_non_constant_is_not_indexed() {
        for (path, mdo_type, name) in [
            ("Catalogs/Товары/Ext/ValueManagerModule.bsl", MdoType::Catalog, "Товары"),
            (
                "InformationRegisters/Регистр/Ext/ValueManagerModule.bsl",
                MdoType::InformationRegister,
                "Регистр",
            ),
        ] {
            let index = ModuleIndex::build_from_paths([(FileId::from_raw(1), path)].into_iter());
            assert_eq!(module_key_for_path(path), None, "{path}");
            assert!(index.object_module_candidates(mdo_type, &Name::new(name)).is_empty());
            assert_eq!(index.manager_count(), 0, "{path}");
            assert_eq!(index.object_module_count(), 0, "{path}");
            assert_eq!(index.record_set_module_count(), 0, "{path}");
        }
    }

    #[test]
    fn test_parse_catalog_path() {
        let path = "Catalogs/Номенклатура/Ext/ManagerModule.bsl";
        let result = parse_module_path(path);
        assert_eq!(
            result,
            Some((ModulePathType::Catalog, "Номенклатура".to_string(), ModuleFileKind::Manager,)),
        );
    }

    #[test]
    fn test_parse_module_path_with_absolute_documents_prefix() {
        let path = "/Users/test/Documents/git/project/Catalogs/Справочник1/Ext/ObjectModule.bsl";
        let result = parse_module_path(path);
        assert_eq!(
            result,
            Some((ModulePathType::Catalog, "Справочник1".to_string(), ModuleFileKind::Object,)),
        );
    }

    #[test]
    fn test_parse_information_register_path() {
        let manager_path = "InformationRegisters/Test/Ext/ManagerModule.bsl";
        assert_eq!(
            parse_module_path(manager_path),
            Some((
                ModulePathType::InformationRegister,
                "Test".to_string(),
                ModuleFileKind::Manager,
            )),
        );

        let recordset_path = "InformationRegisters/Test/Ext/RecordSetModule.bsl";
        assert_eq!(
            parse_module_path(recordset_path),
            Some((
                ModulePathType::InformationRegister,
                "Test".to_string(),
                ModuleFileKind::RecordSet,
            )),
        );
    }

    #[test]
    fn test_parse_russian_path() {
        let path = "ОбщиеМодули/СтандартныеПодсистемыСервер/Ext/Module.bsl";
        let result = parse_module_path(path);
        assert_eq!(
            result,
            Some((
                ModulePathType::CommonModule,
                "СтандартныеПодсистемыСервер".to_string(),
                ModuleFileKind::Common,
            )),
        );
    }

    #[test]
    fn test_parse_object_module_path() {
        let cat = "Catalogs/Справочник1/Ext/ObjectModule.bsl";
        assert_eq!(
            parse_module_path(cat),
            Some((ModulePathType::Catalog, "Справочник1".to_string(), ModuleFileKind::Object,)),
        );
        let doc = "Documents/Документ1/Ext/ObjectModule.bsl";
        assert_eq!(
            parse_module_path(doc),
            Some((ModulePathType::Document, "Документ1".to_string(), ModuleFileKind::Object,)),
        );
    }

    #[test]
    fn test_resolve_object_module_returns_file_id() {
        let file_id = FileId::from_raw(99);
        let path = "Catalogs/Справочник1/Ext/ObjectModule.bsl";
        let index = ModuleIndex::build_from_paths([(file_id, path)].into_iter());
        assert_eq!(index.object_module_count(), 1);
        assert_eq!(
            index.resolve_object_module(MdoType::Catalog, &Name::new("Справочник1")),
            Some(file_id),
        );
        assert_eq!(index.resolve_object_module(MdoType::Document, &Name::new("Справочник1")), None,);
    }

    #[test]
    fn test_parse_record_set_module_path() {
        let info = "InformationRegisters/РегистрСведений1/Ext/RecordSetModule.bsl";
        assert_eq!(
            parse_module_path(info),
            Some((
                ModulePathType::InformationRegister,
                "РегистрСведений1".to_string(),
                ModuleFileKind::RecordSet,
            )),
        );
        let acc = "AccumulationRegisters/РегистрНакопления1/Ext/RecordSetModule.bsl";
        assert_eq!(
            parse_module_path(acc),
            Some((
                ModulePathType::AccumulationRegister,
                "РегистрНакопления1".to_string(),
                ModuleFileKind::RecordSet,
            )),
        );
    }

    #[test]
    fn test_resolve_record_set_module_returns_file_id() {
        let file_id = FileId::from_raw(101);
        let path = "InformationRegisters/РегистрСведений1/Ext/RecordSetModule.bsl";
        let index = ModuleIndex::build_from_paths([(file_id, path)].into_iter());
        assert_eq!(index.record_set_module_count(), 1);
        assert_eq!(index.manager_count(), 0);
        assert_eq!(index.object_module_count(), 0);
        assert_eq!(
            index.resolve_record_set_module(
                MdoType::InformationRegister,
                &Name::new("РегистрСведений1")
            ),
            Some(file_id),
        );
        assert_eq!(
            index.resolve_record_set_module(
                MdoType::AccumulationRegister,
                &Name::new("РегистрСведений1")
            ),
            None,
        );
    }

    #[test]
    fn test_form_module_remains_unindexed() {
        let form = FileId::from_raw(77);
        let cmd = FileId::from_raw(78);
        let index = ModuleIndex::build_from_paths(
            [
                (form, "Documents/Документ1/Forms/ФормаДокумента/Ext/FormModule.bsl"),
                (cmd, "Catalogs/Справочник1/Commands/КомандаКаталога/Ext/CommandModule.bsl"),
            ]
            .into_iter(),
        );
        assert_eq!(index.object_module_count(), 0);
        assert_eq!(index.manager_count(), 0);
        assert_eq!(index.common_module_count(), 0);
        assert_eq!(index.record_set_module_count(), 0);
    }

    #[test]
    fn command_module_sibling_bodies_pair_designer_and_edt() {
        let base_common = FileId::from_raw(1);
        let ext_common = FileId::from_raw(2);
        let base_obj = FileId::from_raw(3);
        let ext_obj = FileId::from_raw(4);
        let base_journal = FileId::from_raw(5);
        let ext_journal = FileId::from_raw(6);
        let base_designer_named_commands = FileId::from_raw(7);
        let ext_designer_named_commands = FileId::from_raw(8);
        let index = ModuleIndex::build_from_paths(
            [
                (base_common, "/base/CommonCommands/Печать/Ext/CommandModule.bsl"),
                (ext_common, "/ext/CommonCommands/Печать/CommandModule.bsl"),
                (base_obj, "/base/Catalogs/Товары/Commands/Печать/Ext/CommandModule.bsl"),
                (ext_obj, "/ext/Справочники/Товары/Команды/Печать/CommandModule.bsl"),
                (
                    base_journal,
                    "/base/DocumentJournals/Продажи/Commands/Печать/Ext/CommandModule.bsl",
                ),
                (ext_journal, "/ext/ЖурналыДокументов/Продажи/Команды/Печать/CommandModule.bsl"),
                (
                    base_designer_named_commands,
                    "/base/Catalogs/Документы/Commands/Команды/Ext/CommandModule.bsl",
                ),
                (
                    ext_designer_named_commands,
                    "/ext/Catalogs/Документы/Commands/Команды/CommandModule.bsl",
                ),
            ]
            .into_iter(),
        );
        assert_eq!(index.sibling_bodies(base_common), vec![ext_common]);
        assert_eq!(index.sibling_bodies(ext_common), vec![base_common]);
        assert_eq!(index.sibling_bodies(base_obj), vec![ext_obj]);
        assert_eq!(index.sibling_bodies(ext_obj), vec![base_obj]);
        assert_eq!(index.sibling_bodies(base_journal), vec![ext_journal]);
        assert_eq!(index.sibling_bodies(ext_journal), vec![base_journal]);
        assert_eq!(
            index.sibling_bodies(base_designer_named_commands),
            vec![ext_designer_named_commands]
        );
        assert_eq!(
            index.sibling_bodies(ext_designer_named_commands),
            vec![base_designer_named_commands]
        );
    }

    #[test]
    fn parse_form_module_path_object_form() {
        let path = "Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        assert_eq!(
            parse_form_module_path(path),
            Some(FormKey {
                owner: Some((MdoType::Catalog, "Контрагенты".to_string())),
                form_name: "ФормаЭлемента".to_string(),
            }),
        );
    }

    #[test]
    fn parse_form_module_path_common_form() {
        let path = "CommonForms/НастройкиПрограммы/Ext/Form/Module.bsl";
        assert_eq!(
            parse_form_module_path(path),
            Some(FormKey {
                owner: None, form_name: "НастройкиПрограммы".to_string()
            }),
        );
        let localized = "ОбщиеФормы/НастройкиПрограммы/Ext/Form/Module.bsl";
        assert_eq!(
            parse_form_module_path(localized),
            Some(FormKey {
                owner: None, form_name: "НастройкиПрограммы".to_string()
            }),
        );
    }

    #[test]
    fn parse_form_module_path_with_absolute_prefix() {
        let path = "/Users/x/project/Documents/Заказ/Forms/ФормаДокумента/Ext/Form/Module.bsl";
        assert_eq!(
            parse_form_module_path(path),
            Some(FormKey {
                owner: Some((MdoType::Document, "Заказ".to_string())),
                form_name: "ФормаДокумента".to_string(),
            }),
        );
    }

    #[test]
    fn parse_form_module_path_rejects_non_form_modules() {
        // Manager/object/common modules are not forms.
        assert_eq!(parse_form_module_path("Catalogs/Х/Ext/ManagerModule.bsl"), None);
        assert_eq!(parse_form_module_path("CommonModules/Х/Ext/Module.bsl"), None);
        // The legacy ordinary-form `FormModule.bsl` shape (no `Ext/Form/Module.bsl`)
        // does not load form metadata, so it is not a graph form module either.
        assert_eq!(parse_form_module_path("Documents/Х/Forms/Ф/Ext/FormModule.bsl"), None,);
    }

    #[test]
    fn resolve_form_module_returns_object_form_file_id_when_path_is_managed_form_module() {
        // Given: a real designer-style managed form module path under an owning document.
        let file_id = FileId::from_raw(77);
        let index = ModuleIndex::build_from_paths(
            [(file_id, "Documents/Документ1/Forms/ФормаДокумента/Ext/Form/Module.bsl")].into_iter(),
        );

        // When: resolving the same owner/form through the path-derived index.
        let resolved = index.resolve_form_module(
            Some((MdoType::Document, &Name::new("документ1"))),
            &Name::new("формаДокумента"),
        );

        // Then: object and form names match case-insensitively and return the form module FileId.
        assert_eq!(resolved, Some(file_id));
        assert_eq!(
            index.resolve_form_module(
                Some((MdoType::Catalog, &Name::new("Документ1"))),
                &Name::new("ФормаДокумента"),
            ),
            None,
        );
    }

    #[test]
    fn resolve_form_module_returns_common_form_file_id_when_owner_is_absent() {
        // Given: a common managed form module path.
        let file_id = FileId::from_raw(78);
        let index = ModuleIndex::build_from_paths(
            [(file_id, "CommonForms/ТестоваяФорма/Ext/Form/Module.bsl")].into_iter(),
        );

        // When: resolving by common-form name.
        let resolved = index.resolve_form_module(None, &Name::new("тестоваяформа"));

        // Then: the common form resolves and object-owned lookup does not alias it.
        assert_eq!(resolved, Some(file_id));
        assert_eq!(
            index.resolve_form_module(
                Some((MdoType::Document, &Name::new("ТестоваяФорма"))),
                &Name::new("ТестоваяФорма"),
            ),
            None,
        );
    }

    #[test]
    fn adopted_extension_module_never_shadows_base_regardless_of_input_order() {
        let base = FileId::from_raw(1);
        let ext = FileId::from_raw(2);
        let base_path = "src/cf/CommonModules/Модуль/Ext/Module.bsl";
        let ext_path = "src/cfe/X/CommonModules/Модуль/Ext/Module.bsl";

        for pair in [[(base, base_path), (ext, ext_path)], [(ext, ext_path), (base, base_path)]] {
            let index = ModuleIndex::build_from_paths(pair.into_iter());
            assert_eq!(
                index.resolve_common_module(&Name::new("Модуль")),
                Some(base),
                "the base-config file must win the name collision in any input order",
            );
        }
    }

    #[test]
    fn test_resolve_common_module() {
        let mut index = ModuleIndex::new();
        let file_id = FileId::from_raw(42);
        index.common_modules.insert("общегоназначения".to_string(), file_id);

        let name = Name::new("ОбщегоНазначения");
        assert_eq!(index.resolve_common_module(&name), Some(file_id));
    }

    #[test]
    fn test_resolve_external_ref() {
        let mut index = ModuleIndex::new();
        let file_id = FileId::from_raw(42);
        index.common_modules.insert("общегоназначения".to_string(), file_id);

        let external_ref = ExternalRef::QualifiedCall {
            receiver: Name::new("ОбщегоНазначения"),
            method: Name::new("СообщитьПользователю"),
            range: syntax::MODULE_RANGE,
        };

        assert_eq!(index.resolve(&external_ref), Some(file_id));
    }
}

#[cfg(test)]
mod common_module_candidate_order_tests {
    use super::*;

    /// The index orders bodies by PATH, which is not the same thing as by root topology: an
    /// extension whose directory sorts before the configuration's comes first here. A
    /// consumer that needs the base declaration to win must therefore rank the bodies
    /// itself; this test is what says that ranking is load-bearing rather than decorative.
    #[test]
    fn candidates_follow_path_order_and_not_root_topology() {
        let configuration = FileId(1);
        let extension = FileId(2);
        let index = ModuleIndex::build_from_paths(
            [
                (configuration, "/ws/configuration/CommonModules/Общий/Ext/Module.bsl"),
                (extension, "/ws/00-extension/CommonModules/Общий/Ext/Module.bsl"),
            ]
            .into_iter(),
        );

        assert_eq!(
            index.common_module_candidates(&Name::new("Общий")),
            [extension, configuration],
            "the extension's path sorts first, so the index lists it first — the base \
             declaration does NOT win here on its own",
        );
        assert_eq!(
            index.resolve_common_module(&Name::new("Общий")),
            Some(extension),
            "and the single-answer lookup hands back that same extension body",
        );
    }

    #[test]
    fn nfd_module_path_round_trips_through_module_key_and_nfc_or_nfd_lookups() {
        let nfd_path = "CommonModules/Мои\u{0306}/Ext/Module.bsl";
        let index = ModuleIndex::build_from_paths([(FileId(7), nfd_path)].into_iter());
        let key = module_key_for_path(nfd_path).unwrap();
        assert_eq!(key.name(), "Мой");
        assert_eq!(index.resolve_module_key(&key), Some(FileId(7)));
        assert_eq!(index.resolve_common_module(&Name::new("Мой")), Some(FileId(7)));
        assert_eq!(index.resolve_common_module(&Name::new("Мои\u{0306}")), Some(FileId(7)));
    }
}
