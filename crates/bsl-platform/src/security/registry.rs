use super::types::{Category, EntryKind, ParamRole, Role, SecurityEntry, Severity};

const PATH_ARG0: &[ParamRole] = &[ParamRole { index: 0, role: Role::Path }];
/// The asynchronous `Начать…` methods take the callback first.
const PATH_ARG1: &[ParamRole] = &[ParamRole { index: 1, role: Role::Path }];
const URL_ARG0: &[ParamRole] = &[ParamRole { index: 0, role: Role::Url }];
const CMD_ARG0: &[ParamRole] = &[ParamRole { index: 0, role: Role::Cmd }];

const MODE_OPENS_TRUE: &[ParamRole] =
    &[ParamRole { index: 0, role: Role::ModeBool { opens_unsafe_when: true } }];
const MODE_OPENS_FALSE: &[ParamRole] =
    &[ParamRole { index: 0, role: Role::ModeBool { opens_unsafe_when: false } }];

const NO_PARAMS: &[ParamRole] = &[];

pub const ENTRIES: &[SecurityEntry] = &[
    fs_ctor("Файл", "File"),
    fs_ctor("xBase", "xBase"),
    fs_ctor("ЗаписьHTML", "HTMLWriter"),
    fs_ctor("ЧтениеHTML", "HTMLReader"),
    fs_ctor("ЧтениеFastInfoset", "FastInfosetReader"),
    fs_ctor("ЗаписьFastInfoset", "FastInfosetWriter"),
    fs_ctor("ПреобразованиеXSL", "XSLTransform"),
    fs_ctor("ЗаписьZipФайла", "ZipFileWriter"),
    fs_ctor("ЧтениеZipФайла", "ZipFileReader"),
    fs_ctor("ЧтениеТекста", "TextReader"),
    fs_ctor("ЗаписьТекста", "TextWriter"),
    fs_ctor("ИзвлечениеТекста", "TextExtraction"),
    fs_ctor("ДвоичныеДанные", "BinaryData"),
    fs_ctor("ФайловыйПоток", "FileStream"),
    fs_ctor("ЗаписьДанных", "DataWriter"),
    fs_ctor("ЧтениеДанных", "DataReader"),
    fs_method_path("ЗначениеВФайл", "ValueToFile"),
    fs_method_path("КопироватьФайл", "CopyFile"),
    fs_method_path("ОбъединитьФайлы", "MergeFiles"),
    fs_method_path("ПереместитьФайл", "MoveFile"),
    fs_method_path("РазделитьФайл", "SplitFile"),
    fs_method_path("СоздатьКаталог", "CreateDirectory"),
    fs_method_path("УдалитьФайлы", "DeleteFiles"),
    fs_method_no_arg("КаталогПрограммы", "BinDir"),
    fs_method_no_arg("КаталогВременныхФайлов", "TempFilesDir"),
    fs_method_no_arg("КаталогДокументов", "DocumentsDir"),
    fs_method_no_arg("РабочийКаталогДанныхПользователя", "UserDataWorkDir"),
    fs_method_no_arg(
        "НачатьПодключениеРасширенияРаботыСФайлами",
        "BeginAttachingFileSystemExtension",
    ),
    fs_method_no_arg("НачатьУстановкуРасширенияРаботыСФайлами", "BeginInstallFileSystemExtension"),
    fs_method_no_arg("УстановитьРасширениеРаботыСФайлами", "InstallFileSystemExtension"),
    fs_method_no_arg("УстановитьРасширениеРаботыСФайламиАсинх", "InstallFileSystemExtensionAsync"),
    fs_method_no_arg("ПодключитьРасширениеРаботыСФайламиАсинх", "AttachFileSystemExtensionAsync"),
    fs_method_no_arg("КаталогВременныхФайловАсинх", "TempFilesDirAsync"),
    fs_method_no_arg("КаталогДокументовАсинх", "DocumentsDirAsync"),
    fs_method_no_arg("РабочийКаталогДанныхПользователяАсинх", "UserDataWorkDirAsync"),
    fs_method_no_arg("НачатьПолучениеКаталогаВременныхФайлов", "BeginGettingTempFilesDir"),
    fs_method_no_arg("НачатьПолучениеКаталогаДокументов", "BeginGettingDocumentsDir"),
    fs_method_no_arg(
        "НачатьПолучениеРабочегоКаталогаДанныхПользователя",
        "BeginGettingUserDataWorkDir",
    ),
    fs_method_path("КопироватьФайлАсинх", "CopyFileAsync"),
    fs_method_path("НайтиФайлыАсинх", "FindFilesAsync"),
    fs_method_path("НачатьКопированиеФайла", "BeginCopyingFile"),
    fs_method_path("НачатьПеремещениеФайла", "BeginMovingFile"),
    fs_method_path("НачатьПоискФайлов", "BeginFindingFiles"),
    fs_method_path("НачатьСозданиеДвоичныхДанныхИзФайла", "BeginCreateBinaryDataFromFile"),
    fs_method_path("НачатьСозданиеКаталога", "BeginCreatingDirectory"),
    fs_method_path("НачатьУдалениеФайлов", "BeginDeletingFiles"),
    fs_method_path("ПереместитьФайлАсинх", "MoveFileAsync"),
    fs_method_path("СоздатьДвоичныеДанныеИзФайлаАсинх", "CreateBinaryDataFromFileAsync"),
    fs_method_path("СоздатьКаталогАсинх", "CreateDirectoryAsync"),
    fs_method_path("УдалитьФайлыАсинх", "DeleteFilesAsync"),
    fs_streams_method("НачатьСоздание", "BeginCreate", PATH_ARG1),
    fs_streams_method("НачатьСозданиеВременногоФайла", "BeginCreateTempFile", NO_PARAMS),
    fs_streams_method("НачатьОткрытие", "BeginOpen", PATH_ARG1),
    fs_streams_method("НачатьОткрытиеДляДописывания", "BeginOpenForAppend", PATH_ARG1),
    fs_streams_method("НачатьОткрытиеДляЧтения", "BeginOpenForRead", PATH_ARG1),
    fs_streams_method("НачатьОткрытиеДляЗаписи", "BeginOpenForWrite", PATH_ARG1),
    fs_streams_method("Создать", "Create", PATH_ARG0),
    fs_streams_method("СоздатьАсинх", "CreateAsync", PATH_ARG0),
    fs_streams_method("СоздатьВременныйФайл", "CreateTempFile", NO_PARAMS),
    fs_streams_method("СоздатьВременныйФайлАсинх", "CreateTempFileAsync", NO_PARAMS),
    fs_streams_method("Открыть", "Open", PATH_ARG0),
    fs_streams_method("ОткрытьАсинх", "OpenAsync", PATH_ARG0),
    fs_streams_method("ОткрытьДляДописывания", "OpenForAppend", PATH_ARG0),
    fs_streams_method("ОткрытьДляДописыванияАсинх", "OpenForAppendAsync", PATH_ARG0),
    fs_streams_method("ОткрытьДляЧтения", "OpenForRead", PATH_ARG0),
    fs_streams_method("ОткрытьДляЧтенияАсинх", "OpenForReadAsync", PATH_ARG0),
    fs_streams_method("ОткрытьДляЗаписи", "OpenForWrite", PATH_ARG0),
    fs_streams_method("ОткрытьДляЗаписиАсинх", "OpenForWriteAsync", PATH_ARG0),
    net_ctor("FTPСоединение", "FTPConnection"),
    net_ctor("HTTPСоединение", "HTTPConnection"),
    net_ctor("WSОпределения", "WSDefinitions"),
    net_ctor("WSПрокси", "WSProxy"),
    net_ctor("ИнтернетПочтовыйПрофиль", "InternetMailProfile"),
    net_ctor("ИнтернетПочта", "InternetMail"),
    net_ctor("Почта", "Mail"),
    net_ctor("HTTPЗапрос", "HTTPRequest"),
    net_ctor("ИнтернетПрокси", "InternetProxy"),
    ext_app_method("КомандаСистемы", "System"),
    ext_app_method("ЗапуститьСистему", "RunSystem"),
    ext_app_method("ЗапуститьПриложение", "RunApp"),
    ext_app_method("НачатьЗапускПриложения", "BeginRunningApplication"),
    ext_app_method("ЗапуститьПриложениеАсинх", "RunAppAsync"),
    ext_app_module_method("ЗапуститьПрограмму", RUN_PROGRAM_MODULES),
    ext_app_module_method("ОткрытьПроводник", OPEN_EXPLORER_MODULES),
    ext_app_module_method("ОткрытьФайл", OPEN_FILE_MODULES),
    SecurityEntry {
        ru: "ПользователиОС",
        en: "OSUsers",
        kind: EntryKind::GlobalMethod,
        category: Category::OsUsers,
        severity: Severity::Critical,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "Вычислить",
        en: "Eval",
        kind: EntryKind::GlobalMethod,
        category: Category::ExecuteExternalCode,
        severity: Severity::Critical,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "УстановитьПривилегированныйРежим",
        en: "SetPrivilegedMode",
        kind: EntryKind::GlobalMethod,
        category: Category::PrivilegedMode,
        severity: Severity::Major,
        params: MODE_OPENS_TRUE,
        lifetime: None,
    },
    SecurityEntry {
        ru: "УстановитьБезопасныйРежим",
        en: "SetSafeMode",
        kind: EntryKind::GlobalMethod,
        category: Category::SafeMode,
        severity: Severity::Major,
        params: MODE_OPENS_FALSE,
        lifetime: None,
    },
    SecurityEntry {
        ru: "УстановитьОтключениеБезопасногоРежима",
        en: "SetSafeModeDisabled",
        kind: EntryKind::GlobalMethod,
        category: Category::SafeMode,
        severity: Severity::Major,
        params: MODE_OPENS_TRUE,
        lifetime: None,
    },
    SecurityEntry {
        ru: "БезопасныйРежим",
        en: "SafeMode",
        kind: EntryKind::GlobalMethod,
        category: Category::SafeModeQuery,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "ПривилегированныйРежим",
        en: "PrivilegedMode",
        kind: EntryKind::GlobalMethod,
        category: Category::PrivilegedModeQuery,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "ОтменитьТранзакцию",
        en: "RollbackTransaction",
        kind: EntryKind::GlobalMethod,
        category: Category::Transaction,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "ЗаписьЖурналаРегистрации",
        en: "WriteLogEvent",
        kind: EntryKind::GlobalMethod,
        category: Category::Logging,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "Сообщить",
        en: "Message",
        kind: EntryKind::GlobalMethod,
        category: Category::Logging,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "СообщитьПользователю",
        en: "MessageToUser",
        kind: EntryKind::ModuleMethod {
            ru_owners: MESSAGE_TO_USER_RU_MODULES,
            en_owners: MESSAGE_TO_USER_EN_MODULES,
        },
        category: Category::Logging,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
    SecurityEntry {
        ru: "ДобавитьСообщениеДляЖурналаРегистрации",
        en: "AddMessageForEventLog",
        kind: EntryKind::ModuleMethod {
            ru_owners: EVENT_LOG_RU_MODULES,
            en_owners: EVENT_LOG_EN_MODULES,
        },
        category: Category::Logging,
        severity: Severity::Minor,
        params: NO_PARAMS,
        lifetime: None,
    },
];

const fn fs_ctor(ru: &'static str, en: &'static str) -> SecurityEntry {
    SecurityEntry {
        ru,
        en,
        kind: EntryKind::Constructor,
        category: Category::FileSystem,
        severity: Severity::Major,
        params: NO_PARAMS,
        lifetime: None,
    }
}

const fn fs_method_path(ru: &'static str, en: &'static str) -> SecurityEntry {
    SecurityEntry {
        ru,
        en,
        kind: EntryKind::GlobalMethod,
        category: Category::FileSystem,
        severity: Severity::Major,
        params: PATH_ARG0,
        lifetime: None,
    }
}

const fn fs_method_no_arg(ru: &'static str, en: &'static str) -> SecurityEntry {
    SecurityEntry {
        ru,
        en,
        kind: EntryKind::GlobalMethod,
        category: Category::FileSystem,
        severity: Severity::Major,
        params: NO_PARAMS,
        lifetime: None,
    }
}

/// `МенеджерФайловыхПотоков` has no constructor: the only way to it is the global property
/// `ФайловыеПотоки`, so its methods are the whole surface.
const fn fs_streams_method(
    ru: &'static str,
    en: &'static str,
    params: &'static [ParamRole],
) -> SecurityEntry {
    SecurityEntry {
        ru,
        en,
        kind: EntryKind::TypeMethod {
            owner_ru: "МенеджерФайловыхПотоков",
            owner_en: "FileStreamsManager",
        },
        category: Category::FileSystem,
        severity: Severity::Major,
        params,
        lifetime: None,
    }
}

const fn net_ctor(ru: &'static str, en: &'static str) -> SecurityEntry {
    SecurityEntry {
        ru,
        en,
        kind: EntryKind::Constructor,
        category: Category::Internet,
        severity: Severity::Major,
        params: URL_ARG0,
        lifetime: None,
    }
}

const fn ext_app_method(ru: &'static str, en: &'static str) -> SecurityEntry {
    SecurityEntry {
        ru,
        en,
        kind: EntryKind::GlobalMethod,
        category: Category::ExternalApp,
        severity: Severity::Major,
        params: CMD_ARG0,
        lifetime: None,
    }
}

/// Owners are listed per method, not per library: a module that does not export
/// the method cannot be calling it, and accepting it back would reopen the very
/// class this lookup exists to close. Launching a program has a server-side
/// counterpart, while handing a file or a path to the shell is client-only;
/// `РаботаСФайламиКлиент` predates the split and still exports `ОткрытьФайл`.
const RUN_PROGRAM_MODULES: &[&str] = &["ФайловаяСистема", "ФайловаяСистемаКлиент"];
const OPEN_EXPLORER_MODULES: &[&str] = &["ФайловаяСистемаКлиент"];
const OPEN_FILE_MODULES: &[&str] = &["ФайловаяСистемаКлиент", "РаботаСФайламиКлиент"];

/// The library exports the method from three modules, the client-server one being kept for
/// compatibility, and has English editions: `Common*` in the current one, `CommonUse*` before.
/// Russian and English editions pair their own module names with their own method spelling,
/// since configuration code does not synthesize cross-language synonyms.
const MESSAGE_TO_USER_RU_MODULES: &[&str] =
    &["ОбщегоНазначения", "ОбщегоНазначенияКлиент", "ОбщегоНазначенияКлиентСервер"];
const MESSAGE_TO_USER_EN_MODULES: &[&str] = &[
    "Common",
    "CommonClient",
    "CommonClientServer",
    "CommonUse",
    "CommonUseClient",
    "CommonUseClientServer",
];
const EVENT_LOG_RU_MODULES: &[&str] = &["ЖурналРегистрации", "ЖурналРегистрацииКлиент"];
const EVENT_LOG_EN_MODULES: &[&str] = &["EventLog", "EventLogClient"];

const fn ext_app_module_method(ru: &'static str, owners: &'static [&'static str]) -> SecurityEntry {
    SecurityEntry {
        ru,
        en: "",
        kind: EntryKind::ModuleMethod { ru_owners: owners, en_owners: &[] },
        category: Category::ExternalApp,
        severity: Severity::Major,
        params: CMD_ARG0,
        lifetime: None,
    }
}
