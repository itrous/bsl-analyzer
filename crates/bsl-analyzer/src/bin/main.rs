#[cfg(not(target_os = "windows"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// jemalloc tuning. Without a background purge thread jemalloc retains freed
// pages as dirty extents and idle RSS stays pinned at the analysis-burst
// high-water mark (measured ~5.7GB resident vs ~0.7GB live on ERP). A background
// thread plus a bounded dirty decay returns those pages to the OS so idle RSS
// tracks live memory. `dirty_decay_ms` is non-zero to keep page reuse cheap on
// hot allocation paths; `muzzy_decay_ms:0` returns muzzy pages promptly.
// `background_thread` is only enabled on linux-gnu, where jemalloc supports it.
// `narenas:4`: jemalloc defaults to 4 × ncpu arenas (128 on a 32-core host), and
// a resident of ~3.6 GB live on ERP then holds 2–3 GB more in partially used
// pages spread over them. Four arenas give back about 0.4 GB of that on the
// MCP daemon (peak 4.8 → 4.4 GB, settled 3.3 → 3.0 GB) at the same speed:
// graph readiness, the first `graph resolve` and a 5000-file sweep stay
// within 5 % of the 128-arena binary over six cold runs each.
#[cfg(not(target_os = "windows"))]
const MALLOC_CONF_BYTES: &[u8] = {
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    {
        b"background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4\0"
    }
    #[cfg(not(all(target_os = "linux", not(target_env = "musl"))))]
    {
        b"dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4\0"
    }
};

// jemalloc reads the `malloc_conf` symbol as a C `const char *`. It must be a
// thin pointer (`Option<&c_char>`), not a `&[u8]` fat slice; the union converts
// `&u8 -> &c_char` in const context. `tikv-jemallocator` links it prefixed.
#[cfg(not(target_os = "windows"))]
union MallocConfPtr {
    bytes: &'static u8,
    cchar: &'static core::ffi::c_char,
}

#[cfg(not(target_os = "windows"))]
#[allow(non_upper_case_globals)]
#[export_name = "_rjem_malloc_conf"]
pub static malloc_conf: Option<&'static core::ffi::c_char> =
    Some(unsafe { MallocConfPtr { bytes: &MALLOC_CONF_BYTES[0] }.cchar });

// Before `cli`: a `macro_rules!` macro is visible only below its definition.
#[cfg(not(test))]
#[macro_use]
#[path = "../stdout.rs"]
mod stdout;

mod cli;

use std::{
    env,
    error::Error,
    io::IsTerminal,
    path::{Path, PathBuf},
};

use clap::{CommandFactory, Parser, Subcommand};
use cli::{
    analyze::{analyze, OutputFormat},
    bench::{run_bench, BenchCommands},
    cache::{self, CacheCommand},
    check_config::check_config,
    contract::cli_surface,
    dap::run_dap_server,
    deps::{run_deps, DepsOutputFormat},
    diagnostics_baseline::{self, DiagnosticsCommand},
    extension::{self, ExtensionCommands},
    format::run_format,
    graph_baseline::{self, GraphCommand},
    logging::{expand_log_file_path, non_empty_env, start_logging, PID_PLACEHOLDER},
    lsp::run_lsp_server,
    mcp::{self, McpCommand},
    platform_help::{self as platform_help_cli, PlatformHelpCommand},
    rules::{self, RulesCommands},
    search_baseline::{self, SearchCommand},
    smoke::run_smoke,
};

#[derive(Parser)]
#[command(name = "bsl-analyzer")]
#[command(version)]
#[command(about = "BSL Language Server and Analyzer")]
struct Cli {
    #[arg(long)]
    stdio: bool,

    #[arg(long = "trace-profile", global = true)]
    profile: Option<String>,

    #[arg(long = "trace-profile-json", global = true)]
    profile_json: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant, reason = "CLI command enum should stay unboxed")]
enum Commands {
    /// Run diagnostics over a source tree and report the findings.
    Analyze {
        #[arg(
            short = 's',
            long = "source-dir",
            alias = "srcDir",
            alias = "src",
            alias = "project",
            default_value = "."
        )]
        source_dir: PathBuf,

        #[arg(short = 'w', long = "workspace-dir", alias = "workspaceDir")]
        workspace_dir: Option<PathBuf>,

        #[arg(short = 'o', long = "output-dir", alias = "outputDir")]
        output_dir: Option<PathBuf>,

        #[arg(short = 'c', long = "config", alias = "configuration")]
        config: Option<PathBuf>,

        #[arg(short = 'r', long = "reporters", alias = "reporter", value_delimiter = ',')]
        reporters: Vec<String>,

        #[arg(short = 'q', long = "quiet", alias = "silent")]
        quiet: bool,

        #[arg(long)]
        incremental: bool,

        #[arg(long, value_delimiter = ',', requires = "incremental")]
        changed_files: Option<Vec<PathBuf>>,

        #[arg(long, requires = "incremental", conflicts_with = "changed_files")]
        git_diff: Option<String>,

        #[arg(long)]
        workers: Option<usize>,

        #[arg(long, value_enum, default_value_t = OutputFormat::Console)]
        format: OutputFormat,

        #[arg(long)]
        only_diagnostic: Option<String>,

        #[arg(long)]
        diff_filter: Option<PathBuf>,

        #[arg(long = "ignored-author", alias = "ignored-authors", value_delimiter = ',')]
        ignored_authors: Vec<String>,

        /// Restrict diagnostics to files or directories under the given path(s)
        /// while keeping the full project configuration and metadata for resolution.
        /// Repeatable; relative paths resolve against `--source-dir`.
        #[arg(long = "target", value_name = "PATH")]
        targets: Vec<PathBuf>,

        /// Restrict diagnostics to all active external data processors/reports
        /// (`--external` or `[source].externals`) while keeping the full project
        /// configuration and metadata for resolution.
        #[arg(
            long = "only-externals",
            conflicts_with = "targets",
            conflicts_with = "no_externals"
        )]
        only_externals: bool,

        /// Keep the findings hidden by in-code directives (`// bsl-analyzer:off` and others) in
        /// the SARIF report, marked with `suppressions`. Other reports stay without them.
        #[arg(long)]
        sarif_suppressed: bool,

        #[command(flatten)]
        source_set: cli::source_set::SourceSetArgs,
    },

    /// Check a config file and print the project settings it resolves to.
    CheckConfig {
        #[arg(short, long)]
        config: std::path::PathBuf,

        #[command(flatten)]
        source_set: cli::source_set::SourceSetArgs,
    },

    /// Manage diagnostics baselines. For partitioned baselines, `include` enables
    /// suppression only for selected owners; all other diagnostics remain unsuppressed.
    Diagnostics {
        #[command(subcommand)]
        command: DiagnosticsCommand,
    },

    /// Print the machine-readable contract of this build: CLI commands and flags, MCP
    /// tools with their actions and parameters, and a contract version separate from the
    /// build version. Check compatibility against this instead of grepping `--help`.
    Contract,

    /// Format one BSL file and print the result, or rewrite the file in place.
    Format {
        file: PathBuf,

        #[arg(short = 'w', long, conflicts_with = "check")]
        write: bool,

        #[arg(long)]
        spaces: bool,

        #[arg(long, default_value = "4")]
        indent_size: u32,

        #[arg(long)]
        check: bool,
    },

    /// Run the language server for an editor.
    Lsp(cli::lsp::LspArgs),

    /// Run the MCP server or register it with an MCP client.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },

    /// Export the 1C extension that gives the MCP server access to an infobase.
    Extension {
        #[command(subcommand)]
        command: ExtensionCommands,
    },

    /// Run the debug adapter for an editor.
    Dap,

    /// Manage search baselines published to PostgreSQL.
    Search {
        #[command(subcommand)]
        command: SearchCommand,
    },

    /// Manage call graph baselines published to PostgreSQL.
    Graph {
        #[command(subcommand)]
        command: GraphCommand,
    },

    /// List the diagnostic rules or export their descriptions.
    Rules {
        #[command(subcommand)]
        command: RulesCommands,
    },

    /// Platform help corpus packages.
    PlatformHelp {
        #[command(subcommand)]
        command: PlatformHelpCommand,
    },

    /// Report how many files sampled modules depend on, level by level.
    Deps {
        #[arg(short = 's', long = "source-dir", default_value = ".")]
        source_dir: PathBuf,

        #[arg(short = 'd', long = "depth", default_value = "3")]
        depth: u32,

        #[arg(long = "sample", default_value = "200")]
        sample: usize,

        #[arg(long = "format", value_enum, default_value_t = DepsOutputFormat::Csv)]
        format: DepsOutputFormat,

        #[arg(short = 'q', long = "quiet")]
        quiet: bool,

        #[arg(long = "bytes")]
        bytes: bool,

        #[arg(long = "report-mem")]
        report_mem: bool,

        #[arg(long = "bench", conflicts_with_all = ["multi_open", "bench_index"])]
        bench: Option<PathBuf>,

        #[arg(long = "multi-open", value_delimiter = ',')]
        multi_open: Vec<PathBuf>,

        #[arg(long = "bench-index", conflicts_with_all = ["bench", "multi_open"])]
        bench_index: bool,

        #[arg(long = "index-workers")]
        index_workers: Option<usize>,
    },

    /// Run server scenarios on a source tree and check them against budgets.
    Smoke {
        #[arg(short = 's', long = "source-dir", default_value = ".")]
        source_dir: PathBuf,

        #[arg(long = "scenarios", value_delimiter = ',', default_value = "boot")]
        scenarios: Vec<String>,

        #[arg(long = "budgets")]
        budgets: Option<PathBuf>,

        #[arg(long = "json")]
        json: bool,
    },

    /// Measure editor features on a source tree and compare the runs.
    Bench {
        #[command(subcommand)]
        command: BenchCommands,
    },

    /// Inspect and prune the per-workspace derived caches. The automatic sweep removes only
    /// what it can prove dead, so a superseded scope digest of a tree that still exists
    /// accumulates with nothing to evict it; `prune` is the explicit way to reclaim it.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
}

/// Analysis is recursive: lowering and inference walk an expression tree whose depth
/// follows the shape of the source, so a single statement with a long chain of calls or
/// a long chain of `+` costs stack in proportion to its length. The main thread gets
/// 1 MiB on Windows, and 600 chained calls overflow it — the process aborts, the whole
/// run is lost, and no file is named. Measured on this tree: 1 MiB aborts at 600 links,
/// 8 MiB carries them, 64 MiB carries 2000. The reservation is virtual and is committed
/// only as it is used, so the cost of the headroom is address space, not memory.
/// `analyze` gives the same stack to the rayon workers it analyses files on.
///
/// This is headroom, not a bound: a deep enough expression still overflows. A depth
/// limit in the recursive walks is the real answer and is tracked separately.
const ANALYSIS_STACK_BYTES: usize = 64 * 1024 * 1024;

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let worker = std::thread::Builder::new()
        .name("bsl-analyzer-main".to_string())
        .stack_size(ANALYSIS_STACK_BYTES)
        .spawn(run)?;
    match worker.join() {
        Ok(result) => result,
        // The thread already printed the panic through the hook `run` installs; resuming
        // the unwind here keeps the process's exit behaviour exactly as it was.
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if error.use_stderr()
                && !std::io::stderr().is_terminal()
                && argv_looks_like_mcp_serve(env::args_os().skip(1)) =>
        {
            cli::logging::write_stderr_bounded(&error.render().to_string());
            std::process::exit(error.exit_code());
        }
        Err(error) => error.exit(),
    };
    let daemon = matches!(&cli.command, Some(Commands::Mcp { command }) if command.is_daemon());

    // The LSP root arrives in initialize, after logging starts. An unvalidated
    // session must not create even a log in a replacement before admission.
    let worktree_proxy = match &cli.command {
        Some(Commands::Mcp { command }) => command.has_worktree(),
        Some(Commands::Lsp(args)) => args.has_worktree(),
        None => cli::lsp::LspArgs::default().has_worktree(),
        _ => false,
    };
    let (log_file, default_log, pid_log_pattern) = match non_empty_env("BSL_LOG_FILE") {
        _ if worktree_proxy => (None, false, None),
        Some(value) => {
            let pattern = value.contains(PID_PLACEHOLDER).then(|| PathBuf::from(&value));
            let expanded = expand_log_file_path(PathBuf::from(value), std::process::id());
            (Some(expanded), false, pattern)
        }
        None => match &cli.command {
            Some(Commands::Mcp { command }) => (command.default_daemon_log_file(), true, None),
            _ => (None, false, None),
        },
    };

    let profile_filter = cli.profile.clone().or_else(|| non_empty_env("BSL_PROFILE"));
    let json_profile_filter =
        cli.profile_json.clone().or_else(|| non_empty_env("BSL_PROFILE_JSON"));

    let client_stderr = matches!(&cli.command, Some(Commands::Mcp { command }) if command.is_serve())
        && !std::io::stderr().is_terminal();
    let logging = match start_logging(
        log_file.clone(),
        default_log,
        daemon,
        client_stderr,
        pid_log_pattern,
        profile_filter.clone(),
        json_profile_filter.clone(),
    ) {
        Ok(logging) => logging,
        Err(error) if client_stderr => {
            cli::logging::write_stderr_bounded(&format!(
                "Failed to setup logging: {error}\nError: {error:?}\n"
            ));
            std::process::exit(1);
        }
        Err(error) => return Err(error.into()),
    };

    // A panic inside a Salsa query leaves no useful trace of *which* query blew
    // up once `catch_unwind` has unwound past the query stack: Salsa attaches the
    // database (and hence the query stack) to the thread only for the duration of
    // a tracked-fn body. Capturing here, in the panic hook, runs at the panic
    // point while that attachment is still live, so the query stacktrace resolves.
    // `capture()` returns `None` — and this hook stays silent — for panics on a
    // thread not currently executing a query; hangs are out of reach entirely
    // (the query stack lives on the stuck thread's thread-local, not ours). The
    // per-request panic log in `handlers::dispatch` is complementary, not replaced.
    let panic_queue = logging.stderr_queue().cloned();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if daemon {
            tracing::error!(panic = %info, "broker daemon panicked");
        }
        if let Some(backtrace) = salsa::Backtrace::capture() {
            tracing::error!(query_backtrace = %backtrace, "panic inside salsa query");
        }
        // The standard hook writes to stderr itself and would wait for a client that does not
        // read, so its text goes through the queue.
        match &panic_queue {
            Some(queue) => queue.push(panic_text(info).as_bytes()),
            None => prev_hook(info),
        }
    }));

    if log_file.is_some() {
        // Appended file logs concatenate runs; the separator must survive the
        // default filter (`warn` + the `bsl_graph` diagnosis trail), so it rides
        // the `bsl_graph` target rather than plain info.
        tracing::info!(target: "bsl_graph", pid = std::process::id(), "log session started");
    }
    tracing::info!("BSL Analyzer starting (pid: {})", std::process::id());
    tracing::info!("Working directory: {:?}", env::current_dir().ok());
    if !worktree_proxy {
        tracing::info!("Command line args: {:?}", env::args().collect::<Vec<_>>());
    }

    if cli.stdio && cli.command.is_some() {
        tracing::error!("Cannot use --stdio with other commands");
        let message = "Error: --stdio flag cannot be used with other subcommands\n";
        match logging.stderr_queue() {
            Some(queue) => {
                queue.push(message.as_bytes());
                drop(logging);
            }
            None => eprint!("{message}"),
        }
        std::process::exit(1);
    }

    // Both the `contract` command and the MCP `bsl-analyzer://contract` resource declare
    // this process's CLI surface, and only the binary can introspect its own clap
    // definition. Hand it over once here rather than per command, so a future command that
    // serves the contract cannot forget to.
    mcp_server::contract::register_cli_surface(cli_surface(&Cli::command()));

    let result = match cli.command {
        Some(Commands::Analyze {
            source_dir,
            workspace_dir,
            output_dir,
            config,
            reporters,
            quiet,
            incremental,
            changed_files,
            git_diff,
            workers,
            format,
            only_diagnostic,
            diff_filter,
            ignored_authors,
            targets,
            only_externals,
            sarif_suppressed,
            source_set,
        }) => analyze(
            source_dir,
            workspace_dir,
            output_dir,
            config,
            reporters,
            quiet,
            incremental,
            changed_files,
            git_diff,
            workers,
            format,
            only_diagnostic,
            diff_filter,
            ignored_authors,
            targets,
            only_externals,
            source_set,
            sarif_suppressed,
        ),
        Some(Commands::CheckConfig { config, source_set }) => {
            let root = config.parent().map(Path::to_path_buf).unwrap_or_default();
            bsl_analyzer::help_bootstrap::bootstrap_for_root(&root, Some(&config));
            check_config(config, source_set)
        }
        Some(Commands::Diagnostics { command }) => diagnostics_baseline::run(command),
        Some(Commands::Contract) => {
            println!("{}", serde_json::to_string_pretty(&mcp_server::contract::document())?);
            Ok(())
        }
        Some(Commands::Format { file, write, spaces, indent_size, check }) => {
            run_format(file, write, spaces, indent_size, check)
        }
        Some(Commands::Mcp { command }) => mcp::run(command),
        Some(Commands::Extension { command }) => extension::run(command),
        Some(Commands::Dap) => run_dap_server(),
        Some(Commands::Search { command }) => search_baseline::run(command),
        Some(Commands::Graph { command }) => graph_baseline::run(command),
        Some(Commands::PlatformHelp { command }) => platform_help_cli::run(command),
        Some(Commands::Rules { command }) => rules::run(command),
        Some(Commands::Deps {
            source_dir,
            depth,
            sample,
            format,
            quiet,
            bytes,
            report_mem,
            bench,
            multi_open,
            bench_index,
            index_workers,
        }) => {
            bsl_analyzer::help_bootstrap::bootstrap_for_root(&source_dir, None);
            run_deps(
                source_dir,
                depth,
                sample,
                format,
                quiet,
                bytes,
                report_mem,
                bench,
                multi_open,
                bench_index,
                index_workers,
            )
        }
        Some(Commands::Smoke { source_dir, scenarios, budgets, json }) => {
            bsl_analyzer::help_bootstrap::bootstrap_for_root(&source_dir, None);
            run_smoke(source_dir, scenarios, budgets, json)
        }
        Some(Commands::Bench { command }) => run_bench(command),
        Some(Commands::Cache { command }) => cache::run(command),
        Some(Commands::Lsp(args)) => run_lsp_server(args),
        None => run_lsp_server(cli::lsp::LspArgs::default()),
    };
    if let (true, Err(error)) = (daemon, &result) {
        tracing::error!(error = %error, "broker daemon stopped with an error");
    }
    if let (Some(queue), Err(error)) = (logging.stderr_queue(), &result) {
        // Returned from `main`, the error would be printed by a direct write to stderr.
        queue.push(format!("Error: {error:?}\n").as_bytes());
        drop(logging);
        std::process::exit(1);
    }
    result
}

/// Best-effort check of raw argv when `Cli::try_parse` failed, so `mcp serve` parse errors
/// still go through the bounded stderr queue instead of hanging on an unread client pipe.
fn argv_looks_like_mcp_serve(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    let mut iter = args.into_iter();
    let mut saw_mcp = false;
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            return false;
        };
        if text == "--" {
            return false;
        }
        if matches!(text, "--trace-profile" | "--trace-profile-json") {
            let _ = iter.next();
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        if !saw_mcp {
            if text != "mcp" {
                return false;
            }
            saw_mcp = true;
        } else {
            return text == "serve";
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanicBacktraceStyle {
    Off,
    Short,
    Full,
}

/// Matches Rust's standard panic hook, which checks `RUST_BACKTRACE` (not `RUST_LIB_BACKTRACE`).
fn panic_backtrace_style_from(value: Option<&std::ffi::OsStr>) -> PanicBacktraceStyle {
    match value {
        None => PanicBacktraceStyle::Off,
        Some(v) if v == "0" => PanicBacktraceStyle::Off,
        Some(v) if v == "full" => PanicBacktraceStyle::Full,
        Some(_) => PanicBacktraceStyle::Short,
    }
}

/// Formats panic details for the bounded stderr queue without invoking the blocking default hook.
fn panic_text(info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let style = panic_backtrace_style_from(env::var_os("RUST_BACKTRACE").as_deref());
    format_panic_text(name, &info.to_string(), style)
}

fn format_panic_text(name: &str, info: &str, style: PanicBacktraceStyle) -> String {
    let trailer = match style {
        PanicBacktraceStyle::Off => {
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n"
                .to_owned()
        }
        PanicBacktraceStyle::Short => {
            format!("stack backtrace:\n{}", std::backtrace::Backtrace::force_capture())
        }
        PanicBacktraceStyle::Full => {
            format!("stack backtrace:\n{:#}", std::backtrace::Backtrace::force_capture())
        }
    };
    format!("\nthread '{name}' {info}\n{trailer}")
}

#[cfg(test)]
mod contract_surface {
    use super::*;

    #[test]
    fn argv_detector_recognizes_mcp_serve_even_with_global_flags() {
        let os = |args: &[&str]| args.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert!(argv_looks_like_mcp_serve(os(&["mcp", "serve", "--mode", "bad"])));
        assert!(argv_looks_like_mcp_serve(os(&[
            "--trace-profile",
            "*",
            "mcp",
            "serve",
            "--unknown"
        ])));
        assert!(argv_looks_like_mcp_serve(os(&["--stdio", "mcp", "serve", "--bad"])));
        assert!(!argv_looks_like_mcp_serve(os(&["mcp", "install", "--bad"])));
        assert!(!argv_looks_like_mcp_serve(os(&["analyze", "mcp", "serve"])));
    }

    #[test]
    fn panic_backtrace_follows_rust_backtrace_setting() {
        use std::ffi::OsStr;

        assert_eq!(panic_backtrace_style_from(None), PanicBacktraceStyle::Off);
        assert_eq!(panic_backtrace_style_from(Some(OsStr::new("0"))), PanicBacktraceStyle::Off);
        assert_eq!(panic_backtrace_style_from(Some(OsStr::new(""))), PanicBacktraceStyle::Short);
        assert_eq!(panic_backtrace_style_from(Some(OsStr::new("1"))), PanicBacktraceStyle::Short);
        assert_eq!(panic_backtrace_style_from(Some(OsStr::new("full"))), PanicBacktraceStyle::Full);

        let off = format_panic_text("main", "panicked at boom", PanicBacktraceStyle::Off);
        assert!(off.contains("thread 'main' panicked at boom\n"), "{off}");
        assert!(off.contains("RUST_BACKTRACE=1"), "{off}");
    }
    use expect_test::expect;
    use serde_json::Value;
    use std::fmt::Write;

    fn surface() -> Value {
        cli_surface(&Cli::command())
    }

    fn command<'a>(parent: &'a Value, name: &str) -> &'a Value {
        parent["commands"]
            .as_array()
            .unwrap_or_else(|| panic!("'{}' has no subcommands", parent["name"]))
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("no command '{name}' under '{}'", parent["name"]))
    }

    fn arg_names(cmd: &Value) -> Vec<&str> {
        cmd["args"].as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap()).collect()
    }

    /// A bare path would name one file while the run still covered the whole source set, so
    /// `analyze` refuses it, and an unknown flag with it, instead of ignoring either.
    #[test]
    fn analyze_refuses_a_bare_path_and_an_unknown_flag() {
        for extra in ["CommonModules/Модуль/Ext/Module.bsl", "--path"] {
            let error = Cli::try_parse_from(["bsl-analyzer", "analyze", extra])
                .err()
                .unwrap_or_else(|| panic!("`{extra}` was accepted"));
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument, "{extra}");
        }
        assert!(Cli::try_parse_from(["bsl-analyzer", "analyze", "--format", "json"]).is_ok());
    }

    /// The flags downstream CI checks for, asserted against the declaration rather than
    /// against the wording of `--help`. Renaming one of these is a contract change and
    /// must be a deliberate one — see `mcp_server::contract::CONTRACT_VERSION`.
    #[test]
    fn declares_the_flags_consumers_depend_on() {
        let surface = surface();

        let analyze = command(&surface, "analyze");
        let names = arg_names(analyze);
        assert!(names.contains(&"source-dir"), "{names:?}");
        assert!(names.contains(&"format"), "{names:?}");
        let format =
            analyze["args"].as_array().unwrap().iter().find(|a| a["name"] == "format").unwrap();
        assert_eq!(format["values"], serde_json::json!(["console", "jsonl", "json"]));

        let serve = command(command(&surface, "mcp"), "serve");
        let names = arg_names(serve);
        assert!(names.contains(&"profile"), "{names:?}");
        assert!(names.contains(&"source-dir"), "{names:?}");
        let mode = serve["args"].as_array().unwrap().iter().find(|a| a["name"] == "mode").unwrap();
        assert!(
            mode["values"].as_array().unwrap().contains(&serde_json::json!("stdio")),
            "{mode:#}"
        );
    }

    #[test]
    fn allowed_hosts_help_states_what_it_matches_and_what_it_replaces() {
        let mut serve = Cli::command();
        let serve = serve
            .find_subcommand_mut("mcp")
            .expect("mcp command")
            .find_subcommand_mut("serve")
            .expect("mcp serve command");
        let allowed_hosts = serve
            .get_arguments()
            .find(|arg| arg.get_long() == Some("allowed_hosts"))
            .expect("mcp serve declares --allowed_hosts");
        let help =
            allowed_hosts.get_long_help().expect("--allowed_hosts carries long help").to_string();

        assert!(help.contains("Host header"), "{help}");
        assert!(help.contains("replaces"), "{help}");
        for default in ["localhost", "127.0.0.1", "::1"] {
            assert!(help.contains(default), "the replaced default {default} is unnamed: {help}");
        }
        assert!(
            serve.get_arguments().any(|arg| arg.get_long() == Some("config")),
            "mcp serve declares --config as an alternative"
        );
    }

    /// `mcp` is included in the presence check because its commands flatten the same
    /// source-set flags as `analyze`; uniqueness is checked across the whole command tree
    /// so a doc comment on any flattened args struct cannot silently leak onto siblings.
    #[test]
    fn help_describes_every_command_in_its_own_words() {
        let cli = Cli::command();
        let mcp = cli.find_subcommand("mcp").expect("mcp command");
        for command in cli.get_subcommands().chain(mcp.get_subcommands()) {
            let name = command.get_name();
            command.get_about().unwrap_or_else(|| panic!("'{name}' has no description"));
        }

        let mut described = std::collections::BTreeMap::new();
        let mut stack: Vec<(String, &clap::Command)> =
            cli.get_subcommands().map(|sub| (sub.get_name().to_owned(), sub)).collect();
        while let Some((path, command)) = stack.pop() {
            if let Some(about) = command.get_about() {
                if let Some(other) = described.insert(about.to_string(), path.clone()) {
                    panic!("'{other}' and '{path}' share the description: {about}");
                }
            }
            for sub in command.get_subcommands() {
                stack.push((format!("{path} {}", sub.get_name()), sub));
            }
        }
    }

    #[test]
    fn cli_contract_partitioned_baseline() {
        let surface = surface();
        let baseline = command(command(&surface, "diagnostics"), "baseline");
        for name in ["create", "check", "update"] {
            let operation = command(baseline, name);
            let names = arg_names(operation);
            assert!(names.contains(&"source-dir"), "{name}: {names:?}");
            assert!(names.contains(&"config"), "{name}: {names:?}");
            assert!(names.contains(&"format"), "{name}: {names:?}");
            assert!(names.contains(&"partition"), "{name}: {names:?}");
            assert_eq!(names.contains(&"from-v1"), name == "create", "{name}: {names:?}");
        }
    }

    fn render(cmd: &Value, depth: usize) -> String {
        let indent = "  ".repeat(depth);
        let mut out = String::new();
        let _ = writeln!(out, "{indent}{}", cmd["name"].as_str().unwrap());
        for arg in cmd["args"].as_array().unwrap() {
            let mut line = format!("{indent}  {}", arg["name"].as_str().unwrap());
            if let Some(short) = arg["short"].as_str() {
                let _ = write!(line, " (-{short})");
            }
            if let Some(aliases) = arg["aliases"].as_array() {
                let aliases: Vec<&str> = aliases.iter().map(|a| a.as_str().unwrap()).collect();
                let _ = write!(line, " [{}]", aliases.join(", "));
            }
            if let Some(conflicts) = arg["conflicts_with"].as_array() {
                let conflicts: Vec<&str> = conflicts.iter().map(|c| c.as_str().unwrap()).collect();
                let _ = write!(line, " !{}", conflicts.join(" !"));
            }
            if let Some(values) = arg["values"].as_array() {
                let values: Vec<&str> = values.iter().map(|v| v.as_str().unwrap()).collect();
                let _ = write!(line, " = {}", values.join(" | "));
            }
            let _ = writeln!(out, "{line}");
        }
        for sub in cmd["commands"].as_array().into_iter().flatten() {
            out.push_str(&render(sub, depth + 1));
        }
        out
    }

    /// Every command, flag and accepted enum value in one place, so a rename or removal
    /// shows up in the diff of the change that causes it instead of in a consumer's CI.
    /// Rebase with `UPDATE_EXPECT=1 cargo test -p bsl-analyzer contract_surface`.
    #[test]
    fn cli_surface_snapshot() {
        expect![[r#"
            bsl-analyzer
              stdio
              trace-profile
              trace-profile-json
              analyze
                changed-files !git-diff
                config (-c) [configuration]
                configuration-root
                diff-filter
                extension !no-extensions
                extension-depends-on
                external !no-externals
                external-depends-on
                format = console | jsonl | json
                git-diff !changed-files
                ignored-author [ignored-authors]
                incremental
                no-extensions !extension
                no-externals !external !only-externals
                only-diagnostic
                only-externals !no-externals !target
                output-dir (-o) [outputDir]
                quiet (-q) [silent]
                reporters (-r) [reporter]
                sarif-suppressed
                source-dir (-s) [srcDir, src, project]
                target !only-externals
                workers
                workspace-dir (-w) [workspaceDir]
              check-config
                config (-c)
                configuration-root
                extension !no-extensions
                extension-depends-on
                external !no-externals
                external-depends-on
                no-extensions !extension
                no-externals !external
              diagnostics
                baseline
                  create
                    config (-c)
                    format = text | json
                    from-v1 !partition
                    partition !from-v1
                    source-dir (-s)
                  check
                    config (-c)
                    format = text | json
                    partition
                    source-dir (-s)
                  update
                    config (-c)
                    format = text | json
                    partition
                    source-dir (-s)
              contract
              format
                check !write
                file
                indent-size
                spaces
                write (-w) !check
              lsp
                mode = auto | stdio
                worktree-extension
              mcp
                serve
                  allowed_hosts !config
                  backend-pid
                  baseline-config
                  cache-dir
                  config !allowed_hosts !host !port
                  configuration-root
                  enable-tool
                  extension !no-extensions
                  extension-depends-on
                  external !no-externals
                  external-depends-on
                  host !config
                  mode = stdio | broker | broker-required | daemon | http
                  no-extensions !extension
                  no-externals !external
                  onec-password
                  onec-url
                  onec-user
                  port !config
                  profile = workspace | reference | lite
                  source-dir (-s)
                  worktree-extension
                  worktree-vector-budget
                install
                  cache-dir
                  configuration-root
                  dry-run
                  enable-tool
                  env
                  extension !no-extensions
                  extension-depends-on
                  external !no-externals
                  external-depends-on
                  force
                  name
                  no-extensions !extension
                  no-externals !external
                  onec-password
                  onec-url
                  onec-user
                  preset = workspace | reference | recommended
                  scope = user | project | local
                  source-dir (-s)
                  target = codex | gemini | claude | cursor | all
              extension
                export
                  output (-o)
              dap
              search
                baseline
                  baseline-config
                  publish
                    allow-non-policy-branch
                    baseline-config
                    branch
                    commit
                    configuration-root
                    corpus = workspace-code | reference
                    extension !no-extensions
                    extension-depends-on
                    external !no-externals
                    external-depends-on
                    keep-superseded-serving
                    no-extensions !extension
                    no-externals !external
                    parent-snapshot-id
                    snapshot-id
                    source-dir (-s)
                  inspect
                    baseline-config
                    list-snapshots
                      baseline-config
                      branch
                      commit
                      corpus = workspace-code | reference
                      limit
                      source-dir (-s)
                    show-snapshot
                      baseline-config
                      snapshot-id
                      source-dir (-s)
                    list-file-objects
                      baseline-config
                      collection
                      limit
                      source-dir (-s)
                    show-file-object
                      baseline-config
                      file-object-id
                      source-dir (-s)
                    list-embeddings
                      baseline-config
                      dimension
                      model
                      source-dir (-s)
                    show-embedding-coverage
                      baseline-config
                      dimension
                      model
                      source-dir (-s)
                    retention
                      baseline-config
                      branch
                      develop-retention-days !keep-heads-only
                      keep-heads-only !develop-retention-days !min-snapshots-per-branch !vendor-keep-heads
                      limit
                      min-snapshots-per-branch !keep-heads-only
                      source-dir (-s)
                      vendor-keep-heads !keep-heads-only
                  admin
                    baseline-config
                    migrate
                      baseline-config
                      semantic-hnsw = on | off
                      source-dir (-s)
                    gc
                      baseline-config
                      execute
                      source-dir (-s)
                    prune
                      baseline-config
                      develop-retention-days !keep-heads-only
                      execute
                      keep-heads-only !develop-retention-days !min-snapshots-per-branch !vendor-keep-heads
                      min-snapshots-per-branch !keep-heads-only
                      source-dir (-s)
                      vendor-keep-heads !keep-heads-only
              graph
                baseline
                  baseline-config
                  publish
                    baseline-config
                    branch
                    commit
                    keep-superseded
                    parent-snapshot-id
                    snapshot-id
                    source-dir (-s)
                    sqlite
                  inspect
                    baseline-config
                    limit
                    source-dir (-s)
                  admin
                    baseline-config
                    migrate
                      baseline-config
                      source-dir (-s)
                    prune
                      baseline-config
                      execute
                      keep-last
                      source-dir (-s)
              rules
                export
                  format = sonarqube | json
                  lang
                  output (-o)
                list
              platform-help
                package
                  corpus
                  corpus-id
                  hbk-dir
                  output (-o)
                  platform-version
              deps
                bench !bench-index !multi-open
                bench-index !bench !multi-open
                bytes
                depth (-d)
                format = csv | json
                index-workers
                multi-open !bench !bench-index
                quiet (-q)
                report-mem
                sample
                source-dir (-s)
              smoke
                budgets
                json
                scenarios
                source-dir (-s)
              bench
                discover
                  boot-budget-ms
                  output (-o)
                  skip-features
                  source-dir (-s)
                run
                  boot-budget-ms
                  json
                  manifest (-m)
                  mode = latency | recompute | memory
                  point (-p)
                  source-dir (-s)
                  trim-settle-ms
                  warm-iterations
                compare
                  baseline
                  candidate
                  policy
              cache
                list
                  cache-dir
                  format = text | json
                prune
                  cache-dir
                  dir
                  execute
                  format = text | json
        "#]]
        .assert_eq(&render(&surface(), 0));
    }
}
