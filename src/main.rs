use crate::bazel::InvocationOptions;
use crate::bazel::bzlmod::resolution::CheckMode;
use crate::query::{OrderOutput, QueryOutput};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use fastrace::collector::ConsoleReporter;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tracing_indicatif::IndicatifLayer;
use tracing_subscriber::{Layer, filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt};

mod actions;
mod aquery;
mod bazel;
mod bep;
mod cquery;
mod http_cache;
mod make_variables;
mod mod_command;
mod query;
mod query_engine;
mod query_syntax;
mod rbe;
mod shared_error;
mod starlark;
mod startup;
mod stream_dispatch;
pub mod stream_tee;
mod workspace;

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(args_override_self = true)]
#[command(propagate_version = true)]
#[command(rename_all = "snake_case")]
#[command(after_help = startup::AFTER_HELP)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,

    /// Bazel's startup options, which come before the command.
    #[command(flatten)]
    pub startup: startup::StartupOptions,

    /// Whether to ignore dev dependencies
    #[arg(
        long,
        global = true,
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL"
    )]
    pub ignore_dev_dependency: bool,

    /// A registry to look for Bazel modules in, instead of the Bazel Central Registry. Earlier
    /// registries take precedence
    #[arg(long, global = true, value_name = "URL")]
    pub registry: Vec<String>,

    /// What to do if a version of a module that the root module depends on isn't the version
    /// that is selected
    #[arg(
        long = "check_direct_dependencies",
        global = true,
        value_enum,
        default_value_t = CheckMode::Warning,
        value_name = "MODE"
    )]
    pub check_direct_dependencies: CheckMode,

    /// What to do if a module isn't compatible with the version of Bazel that razel is like
    #[arg(
        long = "check_bazel_compatibility",
        global = true,
        value_enum,
        default_value_t = CheckMode::Error,
        value_name = "MODE"
    )]
    pub check_bazel_compatibility: CheckMode,

    /// Yanked versions of modules to accept, as NAME@VERSION separated by commas, or `all`
    #[arg(long = "allow_yanked_versions", global = true, value_name = "MODULES")]
    pub allow_yanked_versions: Vec<String>,

    /// Take a module from a local directory, as NAME=PATH
    #[arg(
        long = "override_module",
        global = true,
        value_name = "NAME=PATH",
        value_parser = parse_override_module
    )]
    pub override_module: Vec<(String, PathBuf)>,

    /// Write build events as length-delimited protobuf messages
    #[arg(long = "build_event_binary_file", global = true, value_name = "PATH")]
    pub build_event_binary_file: Option<PathBuf>,

    /// Write build events as newline-delimited protobuf JSON
    #[arg(long = "build_event_json_file", global = true, value_name = "PATH")]
    pub build_event_json_file: Option<PathBuf>,

    /// Write build events in protobuf text format
    #[arg(long = "build_event_text_file", global = true, value_name = "PATH")]
    pub build_event_text_file: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Prints version information
    Version,
    /// Builds the specified targets
    Build {
        #[command(flatten)]
        options: BuildOptions,
        targets: Vec<String>,
    },
    /// Tests the specified targets
    Test {
        #[command(flatten)]
        options: BuildOptions,
        targets: Vec<String>,
    },
    /// Runs the specified target
    Run {
        #[command(flatten)]
        options: BuildOptions,
        target: String,
    },
    /// Queries for information about the build graph
    Query(QueryArgs),
    /// Queries the configured target graph
    Cquery(CqueryArgs),
    /// Queries the action graph
    Aquery(AqueryArgs),
    /// Removes output files, of which razel writes none yet
    Clean(CleanArgs),
    /// Stops the server, which razel doesn't have
    Shutdown(ShutdownArgs),
    /// Queries the modules that the workspace depends on
    Mod(mod_command::ModArgs),
}

/// Options of `clean`, like Bazel's. Razel doesn't write output files or run a server yet, so
/// they have no effect.
#[derive(Args, Debug)]
pub struct CleanArgs {
    /// Remove the entire output tree, and stop the server
    #[arg(
        long,
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL",
        value_parser = bazel::config::parse_bool,
        overrides_with = "noexpunge"
    )]
    expunge: Option<bool>,
    // Like Bazel, a negated boolean takes no value.
    #[arg(long, hide = true)]
    noexpunge: bool,
    /// Remove output files in the background
    #[arg(
        id = "async",
        long = "async",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL",
        value_parser = bazel::config::parse_bool,
        overrides_with = "noasync"
    )]
    asynchronous: Option<bool>,
    #[arg(long, hide = true)]
    noasync: bool,
    /// Expands to --expunge --async
    #[arg(long = "expunge_async")]
    expunge_async: bool,
}

/// Options of `shutdown`, like Bazel's. Razel has no server, so they have no effect.
#[derive(Args, Debug)]
pub struct ShutdownArgs {
    /// If non-zero, only stop the server if it uses more than this many MB of memory
    #[arg(
        long = "iff_heap_size_greater_than",
        default_value_t = 0,
        value_name = "MB",
        // Like Bazel, take the next argument as the value even if it starts with `-`.
        allow_hyphen_values = true
    )]
    iff_heap_size_greater_than: i32,
}

/// Options of every query command, like Bazel's `CommonQueryOptions`.
#[derive(Args, Debug)]
pub struct CommonQueryArgs {
    #[arg(required_unless_present = "query_file", num_args = 1..)]
    query: Vec<String>,
    #[arg(long = "query_file", conflicts_with = "query")]
    query_file: Option<std::path::PathBuf>,
}

impl CommonQueryArgs {
    async fn expression(&self) -> anyhow::Result<String> {
        use anyhow::Context;

        match &self.query_file {
            Some(path) => {
                // Bazel reports the file relative to the client's working directory.
                let path =
                    std::env::current_dir().map_or_else(|_| path.clone(), |cwd| cwd.join(path));
                tokio::fs::read_to_string(&path)
                    .await
                    .with_context(|| format!("I/O error reading from {}", path.display()))
            }
            None => Ok(self.query.join(" ")),
        }
    }
}

#[derive(Args, Debug)]
pub struct QueryArgs {
    #[command(flatten)]
    query: CommonQueryArgs,
    #[arg(long, value_enum, default_value_t = QueryOutput::Label)]
    output: QueryOutput,
    /// How to order the results
    #[arg(long = "order_output", value_enum, default_value_t = OrderOutput::Auto)]
    order_output: OrderOutput,
}

#[derive(Args, Debug)]
pub struct CqueryArgs {
    #[command(flatten)]
    query: CommonQueryArgs,
    #[arg(long, value_enum, default_value_t = QueryOutput::Label)]
    output: QueryOutput,
    #[command(flatten)]
    build: BuildOptions,
}

#[derive(Args, Debug)]
pub struct AqueryArgs {
    #[command(flatten)]
    query: CommonQueryArgs,
    #[arg(long, value_enum, default_value_t = aquery::AqueryOutput::Text)]
    output: aquery::AqueryOutput,
    #[command(flatten)]
    aquery: aquery::AqueryOptions,
    #[command(flatten)]
    build: BuildOptions,
}

/// Options shared by commands that perform configured analysis.
#[derive(Args, Debug)]
pub struct BuildOptions {
    #[arg(long, default_value = default_cpu())]
    cpu: String,
    #[arg(long = "host_cpu", default_value = default_cpu())]
    host_cpu: String,
    #[arg(
        short = 'c',
        long = "compilation_mode",
        default_value = "fastbuild",
        value_parser = ["fastbuild", "dbg", "opt"]
    )]
    compilation_mode: String,
    #[arg(
        long = "host_compilation_mode",
        default_value = "opt",
        value_parser = ["fastbuild", "dbg", "opt"]
    )]
    host_compilation_mode: String,
    #[arg(
        long = "force_pic",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_parser = bazel::config::parse_bool,
        overrides_with = "no_force_pic"
    )]
    force_pic: Option<bool>,
    #[arg(
        long = "noforce_pic",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_parser = bazel::config::parse_bool
    )]
    no_force_pic: Option<bool>,
    #[arg(long = "define", value_parser = parse_define)]
    defines: Vec<(String, String)>,
    #[arg(long = "platforms")]
    platform: Option<String>,
}

fn parse_override_module(value: &str) -> Result<(String, PathBuf), String> {
    let (name, path) = value
        .split_once('=')
        .ok_or_else(|| "module overrides must have the form NAME=PATH".to_owned())?;
    bazel::bzlmod::module_file::validate_module_name(name)?;
    Ok((name.to_owned(), PathBuf::from(path)))
}

fn parse_define(value: &str) -> Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .ok_or_else(|| "defines must have the form NAME=VALUE".to_owned())?;
    if name.is_empty() {
        return Err("define name cannot be empty".to_owned());
    }
    Ok((name.to_owned(), value.to_owned()))
}

fn default_cpu() -> &'static str {
    cpu_for_host(std::env::consts::OS, std::env::consts::ARCH)
}

fn cpu_for_host(os: &str, architecture: &str) -> &'static str {
    match (os, architecture) {
        ("macos", "aarch64") => "darwin_arm64",
        ("macos", "x86_64") => "darwin_x86_64",
        ("windows", "x86_64") => "x64_windows",
        ("windows", "aarch64") => "arm64_windows",
        ("freebsd", _) => "freebsd",
        ("openbsd", _) => "openbsd",
        ("linux", "x86") => "piii",
        ("linux", "x86_64") => "k8",
        ("linux", "powerpc" | "powerpc64") => "ppc",
        ("linux", "arm") => "arm",
        ("linux", "aarch64") => "aarch64",
        ("linux", "s390x") => "s390x",
        ("linux", "mips64") => "mips64",
        ("linux", "riscv64") => "riscv64",
        ("linux", "loongarch64") => "loongarch64",
        _ => "unknown",
    }
}

#[test]
fn host_cpu_defaults_use_bazel_names() {
    for (os, architecture, expected) in [
        ("macos", "aarch64", "darwin_arm64"),
        ("macos", "x86_64", "darwin_x86_64"),
        ("windows", "x86_64", "x64_windows"),
        ("windows", "aarch64", "arm64_windows"),
        ("linux", "x86", "piii"),
        ("linux", "x86_64", "k8"),
        ("linux", "aarch64", "aarch64"),
        ("linux", "powerpc64", "ppc"),
        ("freebsd", "x86_64", "freebsd"),
        ("openbsd", "aarch64", "openbsd"),
        ("other", "x86_64", "unknown"),
    ] {
        assert_eq!(cpu_for_host(os, architecture), expected);
    }
}

#[test]
fn build_boolean_flags_accept_bazel_spellings() {
    for command in ["build", "test", "run", "cquery", "aquery"] {
        for (value, expected) in [
            ("true", true),
            ("T", true),
            ("1", true),
            ("YES", true),
            ("y", true),
            ("false", false),
            ("F", false),
            ("0", false),
            ("NO", false),
            ("n", false),
        ] {
            for flag in ["force_pic", "noforce_pic"] {
                let cli = Cli::try_parse_from([
                    "razel",
                    command,
                    &format!("--{flag}={value}"),
                    "//:target",
                ])
                .unwrap();
                let options = match cli.command {
                    Commands::Build { options, .. }
                    | Commands::Test { options, .. }
                    | Commands::Run { options, .. } => options,
                    Commands::Cquery(args) => args.build,
                    Commands::Aquery(args) => args.build,
                    _ => unreachable!(),
                };
                assert_eq!(
                    if flag == "force_pic" {
                        options.force_pic
                    } else {
                        options.no_force_pic
                    },
                    Some(expected)
                );
            }
        }
        assert!(Cli::try_parse_from(["razel", command, "--force_pic=maybe", "//:target"]).is_err());
    }
}

#[test]
fn verify_cli() {
    Cli::command().debug_assert();

    let cli = Cli::try_parse_from(["razel", "query", "//:all"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Query(QueryArgs {
            output: QueryOutput::Label,
            order_output: OrderOutput::Auto,
            ..
        })
    ));

    let cli = Cli::try_parse_from([
        "razel",
        "query",
        "--output=label_kind",
        "--order_output=no",
        "//:all",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Query(QueryArgs {
            output: QueryOutput::LabelKind,
            order_output: OrderOutput::No,
            ..
        })
    ));
    // Like Bazel, cquery and aquery have no --order_output.
    for command in ["cquery", "aquery"] {
        assert!(Cli::try_parse_from(["razel", command, "--order_output=no", "//:all"]).is_err());
    }
    // Each query command has its own outputs.
    assert!(Cli::try_parse_from(["razel", "aquery", "--output=label", "//:all"]).is_err());
    assert!(Cli::try_parse_from(["razel", "cquery", "--output=text", "//:all"]).is_err());
    let cli = Cli::try_parse_from(["razel", "aquery", "--output=summary", "//:all"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Aquery(AqueryArgs {
            output: aquery::AqueryOutput::Summary,
            ..
        })
    ));

    let cli = Cli::try_parse_from([
        "razel",
        "cquery",
        "--cpu=arm",
        "--define=feature=on",
        "deps(//:all)",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Cquery(CqueryArgs { build: BuildOptions { cpu, defines, .. }, .. })
            if cpu == "arm" && defines == [("feature".to_owned(), "on".to_owned())]
    ));

    for command in ["build", "test", "run", "cquery", "aquery"] {
        let cli = Cli::try_parse_from([
            "razel",
            command,
            "--cpu=arm",
            "--define=feature=on",
            "//:target",
        ])
        .unwrap();
        let build = match cli.command {
            Commands::Build { options, .. }
            | Commands::Test { options, .. }
            | Commands::Run { options, .. } => options,
            Commands::Cquery(args) => args.build,
            Commands::Aquery(args) => args.build,
            _ => unreachable!(),
        };
        assert_eq!(build.cpu, "arm");
        assert_eq!(build.defines, [("feature".to_owned(), "on".to_owned())]);
    }
}

#[test]
fn clean_accepts_bazel_options() {
    let clean = |args: &[&str]| {
        let cli = Cli::try_parse_from(["razel", "clean"].iter().chain(args))?;
        match cli.command {
            Commands::Clean(clean) => Ok::<_, clap::Error>(clean),
            _ => unreachable!(),
        }
    };

    let options = clean(&[]).unwrap();
    assert_eq!(options.expunge, None);
    assert!(!options.noexpunge);
    assert_eq!(options.asynchronous, None);
    assert!(!options.noasync);
    assert!(!options.expunge_async);

    assert_eq!(clean(&["--expunge"]).unwrap().expunge, Some(true));
    assert_eq!(clean(&["--expunge=no"]).unwrap().expunge, Some(false));
    assert_eq!(clean(&["--async=1"]).unwrap().asynchronous, Some(true));
    assert!(clean(&["--expunge_async"]).unwrap().expunge_async);

    // The last of a boolean and its negation wins.
    let options = clean(&["--expunge", "--noexpunge", "--noasync", "--async"]).unwrap();
    assert_eq!(options.expunge, None);
    assert!(options.noexpunge);
    assert_eq!(options.asynchronous, Some(true));
    assert!(!options.noasync);

    // Like Bazel, negations and expansions take no value, a boolean doesn't take the next
    // argument, and clean takes no targets.
    for args in [
        &["--noexpunge=1"][..],
        &["--expunge_async=true"],
        &["--expunge=maybe"],
        &["--expunge", "true"],
        &["//:target"],
    ] {
        assert!(clean(args).is_err(), "{args:?}");
    }
}

#[test]
fn shutdown_accepts_bazel_options() {
    let limit = |args: &[&str]| {
        let cli = Cli::try_parse_from(["razel", "shutdown"].iter().chain(args))?;
        match cli.command {
            Commands::Shutdown(shutdown) => {
                Ok::<_, clap::Error>(shutdown.iff_heap_size_greater_than)
            }
            _ => unreachable!(),
        }
    };

    assert_eq!(limit(&[]).unwrap(), 0);
    assert_eq!(limit(&["--iff_heap_size_greater_than=100"]).unwrap(), 100);
    // Like Bazel, the value may be the next argument, even if it starts with `-`.
    assert_eq!(limit(&["--iff_heap_size_greater_than", "-1"]).unwrap(), -1);

    for args in [
        &["--iff_heap_size_greater_than=lots"][..],
        &["--iff_heap_size_greater_than"],
        &["now"],
    ] {
        assert!(limit(args).is_err(), "{args:?}");
    }
}

#[derive(Debug)]
enum RazelError {
    Cli(clap::Error),
    BuildFailure(anyhow::Error),
    CommandLineError(anyhow::Error),
    QuerySyntax(query_syntax::QuerySyntaxError),
    QueryFailure(anyhow::Error),
    Interrupted(anyhow::Error),
    LocalEnvironmentalError(anyhow::Error),
    /// `mod` couldn't tell what to do, or couldn't resolve the modules.
    ModFailure(anyhow::Error),
    Context {
        error: Box<Self>,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BazelExitCode {
    Success,
    BuildFailure,
    CommandLineError,
    AnalysisFailure,
    Interrupted,
    LocalEnvironmentalError,
    /// What Bazel's `mod` exits with when it can't resolve the modules.
    BlazeInternalError,
}

impl BazelExitCode {
    // Keep this list aligned with https://bazel.build/run/scripts#exit-codes.
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::BuildFailure => 1,
            Self::CommandLineError => 2,
            Self::AnalysisFailure => 7,
            Self::Interrupted => 8,
            Self::LocalEnvironmentalError => 36,
            Self::BlazeInternalError => 37,
        }
    }

    pub(crate) fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Success,
            2 => Self::CommandLineError,
            7 => Self::AnalysisFailure,
            8 => Self::Interrupted,
            36 => Self::LocalEnvironmentalError,
            37 => Self::BlazeInternalError,
            _ => Self::BuildFailure,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Success => "SUCCESS",
            Self::BuildFailure => "BUILD_FAILURE",
            Self::CommandLineError => "COMMAND_LINE_ERROR",
            Self::AnalysisFailure => "ANALYSIS_FAILURE",
            Self::Interrupted => "INTERRUPTED",
            Self::LocalEnvironmentalError => "LOCAL_ENVIRONMENTAL_ERROR",
            Self::BlazeInternalError => "BLAZE_INTERNAL_ERROR",
        }
    }
}

impl RazelError {
    fn from_query(error: query::QueryError) -> Self {
        match error {
            query::QueryError::Syntax(error) => Self::QuerySyntax(error),
            error @ query::QueryError::UnsupportedOrderOutput(_) => {
                Self::CommandLineError(error.into())
            }
            query::QueryError::NotInWorkspace(error) => Self::CommandLineError(error.into()),
            query::QueryError::Configuration(error) => Self::CommandLineError(error),
            query::QueryError::Environment(error) | query::QueryError::Output(error) => {
                Self::LocalEnvironmentalError(error.into())
            }
            query::QueryError::Evaluation(error) => Self::QueryFailure(error),
            // Like Bazel's aquery, which fails the build when analysis or its expression fails.
            query::QueryError::Analysis(error) => Self::BuildFailure(error),
        }
    }

    fn from_mod(error: mod_command::ModError) -> Self {
        use mod_command::ModError;
        match error {
            error @ (ModError::Argument(_)
            | ModError::Unsupported(_)
            | ModError::NotInWorkspace(_)) => Self::CommandLineError(error.into()),
            error @ (ModError::Environment(_) | ModError::Output(_)) => {
                Self::LocalEnvironmentalError(error.into())
            }
            error @ (ModError::Subcommand(_) | ModError::Resolution(_)) => {
                Self::ModFailure(error.into())
            }
        }
    }

    fn exit_code(&self) -> BazelExitCode {
        match self {
            Self::Cli(error) if error.exit_code() == 0 => BazelExitCode::Success,
            Self::Cli(_) | Self::CommandLineError(_) | Self::QuerySyntax(_) => {
                BazelExitCode::CommandLineError
            }
            Self::QueryFailure(_) => BazelExitCode::AnalysisFailure,
            Self::BuildFailure(_) => BazelExitCode::BuildFailure,
            Self::Interrupted(_) => BazelExitCode::Interrupted,
            Self::LocalEnvironmentalError(_) => BazelExitCode::LocalEnvironmentalError,
            Self::ModFailure(_) => BazelExitCode::BlazeInternalError,
            Self::Context { error, .. } => error.exit_code(),
        }
    }

    fn context(self, message: impl fmt::Display) -> Self {
        Self::Context {
            error: Box::new(self),
            message: message.to_string(),
        }
    }

    fn report(&self) {
        if let Self::Cli(error) = self {
            if let Err(print_error) = error.print() {
                eprintln!("Error: {print_error}");
            }
        } else {
            eprintln!("Error: {self}");
        }
    }
}

impl fmt::Display for RazelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cli(error) => error.fmt(formatter),
            Self::BuildFailure(error)
            | Self::CommandLineError(error)
            | Self::QueryFailure(error)
            | Self::Interrupted(error)
            | Self::ModFailure(error)
            | Self::LocalEnvironmentalError(error) => write!(formatter, "{error:#}"),
            Self::QuerySyntax(error) => error.fmt(formatter),
            Self::Context { error, message } => write!(formatter, "{error}\n{message}"),
        }
    }
}

impl std::error::Error for RazelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cli(error) => Some(error),
            Self::BuildFailure(error)
            | Self::CommandLineError(error)
            | Self::QueryFailure(error)
            | Self::Interrupted(error)
            | Self::ModFailure(error)
            | Self::LocalEnvironmentalError(error) => Some(error.as_ref()),
            Self::QuerySyntax(error) => Some(error),
            Self::Context { error, .. } => Some(error),
        }
    }
}

/// Whether a span or an event is razel's own. Only these get progress bars: libraries have
/// spans of their own, such as tokio's for each lock and timer and h2's for each frame.
fn is_razel_span(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.target().split("::").next() == Some(module_path!())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let exit_code = error.exit_code();
            error.report();
            ExitCode::from(exit_code.code())
        }
    }
}

async fn run() -> Result<(), RazelError> {
    let mut stdout = tokio::io::stdout();

    let matches = match Cli::command().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => {
            if error.exit_code() != 0 {
                let args = std::env::args_os()
                    .skip(1)
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                if let Err(bep_error) = bep::report_command_line_error(&args).await {
                    return Err(RazelError::LocalEnvironmentalError(
                        bep_error.context(format!("command line parsing also failed: {error}")),
                    ));
                }
            }
            return Err(RazelError::Cli(error));
        }
    };
    let cli = Cli::from_arg_matches(&matches).map_err(RazelError::Cli)?;
    // Like Bazel's client, check the rc files before the command starts.
    let rc_files = cli
        .startup
        .rc_files()
        .await
        .map_err(RazelError::CommandLineError)?;
    // Like Bazel, reject a digest function that razel can't use, though only remote services
    // use one so far.
    cli.startup
        .digest_function()
        .map_err(RazelError::CommandLineError)?;
    if !cli.startup.quiet() {
        for rc_file in rc_files {
            eprintln!(
                "WARNING: Ignoring rc file '{}': razel does not read rc files yet.",
                rc_file.display()
            );
        }
    }
    let shutdown_signal = ShutdownSignal::new()
        .map_err(anyhow::Error::from)
        .map_err(RazelError::LocalEnvironmentalError)?;
    let options = Arc::new(InvocationOptions::from_flags(&cli));
    let (bep_layer, bep_handle) = bep::BepLayer::new(&cli, &matches)
        .await
        .map_err(RazelError::LocalEnvironmentalError)?;

    fastrace::set_reporter(ConsoleReporter, fastrace::collector::Config::default());

    // Concurrent razel commands can't share the tokio console's address, so the console is off
    // unless TOKIO_CONSOLE_BIND gives one. console-subscriber would panic on an empty one.
    let console_layer = std::env::var_os("TOKIO_CONSOLE_BIND")
        .is_some_and(|bind| !bind.is_empty())
        .then(console_subscriber::spawn);

    tracing_subscriber::registry()
        .with(console_layer)
        .with(IndicatifLayer::new().with_filter(filter_fn(is_razel_span)))
        .with(bep_layer)
        .init();

    bep::started();
    bep::command_line();
    bep::options_parsed();

    let command = async {
        match &cli.command {
            Commands::Version => {
                // The version is automatically handled by clap if --version is passed.
                // This explicit subcommand can be used if `razel version` is preferred.
                println!("Razel version: {}", env!("CARGO_PKG_VERSION"));
                Ok(())
            }
            Commands::Build { targets, .. } => {
                println!("Building targets: {targets:?}");
                bep::pattern_aborted();
                Err(RazelError::BuildFailure(anyhow::anyhow!(
                    "Build command is not yet implemented."
                )))
            }
            Commands::Test { targets, .. } => {
                println!("Testing targets: {targets:?}");
                bep::pattern_aborted();
                Err(RazelError::BuildFailure(anyhow::anyhow!(
                    "Test command is not yet implemented."
                )))
            }
            Commands::Run { target, .. } => {
                println!("Running target: {target}");
                bep::pattern_aborted();
                Err(RazelError::BuildFailure(anyhow::anyhow!(
                    "Run command is not yet implemented."
                )))
            }
            Commands::Query(args) => {
                // Bazel classifies this as QUERY_FILE_READ_FAILURE, a command-line error.
                let expression = args
                    .query
                    .expression()
                    .await
                    .map_err(RazelError::CommandLineError)?;
                query::query(
                    &mut stdout,
                    options,
                    args.output,
                    args.order_output,
                    &expression,
                )
                .await
                .map_err(RazelError::from_query)
            }
            Commands::Cquery(args) => {
                let expression = args
                    .query
                    .expression()
                    .await
                    .map_err(RazelError::CommandLineError)?;
                cquery::cquery(&mut stdout, options, &args.build, args.output, &expression)
                    .await
                    .map_err(RazelError::from_query)
            }
            Commands::Aquery(args) => {
                let expression = args
                    .query
                    .expression()
                    .await
                    .map_err(RazelError::CommandLineError)?;
                aquery::aquery(
                    &mut stdout,
                    options,
                    &args.build,
                    args.output,
                    &args.aquery,
                    &expression,
                )
                .await
                .map_err(RazelError::from_query)
            }
            Commands::Clean(_) => clean().await,
            // Like Bazel when no server is running, there is nothing to stop.
            Commands::Shutdown(_) => Ok(()),
            Commands::Mod(args) => mod_command::run(&mut stdout, options, args)
                .await
                .map_err(RazelError::from_mod),
        }
    };

    let result = tokio::select! {
        result = command => result,
        signal = shutdown_signal.recv() => {
            match signal {
                Ok(()) => {
                    bep::pattern_interrupted();
                    Err(RazelError::Interrupted(anyhow::anyhow!("Command interrupted")))
                }
                Err(error) => {
                    bep::pattern_aborted();
                    Err(RazelError::LocalEnvironmentalError(error.into()))
                }
            }
        }
    };

    let exit_code = result
        .as_ref()
        .map_or_else(RazelError::exit_code, |()| BazelExitCode::Success);
    bep::finished(exit_code);
    fastrace::flush();
    let bep_result = bep_handle
        .shutdown()
        .map_err(RazelError::LocalEnvironmentalError);

    match (result, bep_result) {
        (Err(error), Err(bep_error)) => {
            Err(error.context(format!("also failed to write BEP output: {bep_error:#}")))
        }
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Implements `clean`. Razel doesn't write output files yet, so there is nothing to remove, but
/// like Bazel, `clean` must run in a workspace.
async fn clean() -> Result<(), RazelError> {
    let working_directory = std::env::current_dir()
        .map_err(|error| RazelError::LocalEnvironmentalError(error.into()))?;
    match workspace::Workspace::find_root(&working_directory).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(RazelError::CommandLineError(anyhow::anyhow!(
            "razel 'clean' must be invoked from within a workspace (below a directory having a \
             MODULE.bazel or REPO.bazel file)"
        ))),
        Err(error) => Err(RazelError::LocalEnvironmentalError(error.into())),
    }
}

#[cfg(unix)]
struct ShutdownSignal {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ShutdownSignal {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(mut self) -> std::io::Result<()> {
        tokio::select! {
            _ = self.interrupt.recv() => Ok(()),
            _ = self.terminate.recv() => Ok(()),
        }
    }
}

#[cfg(not(unix))]
struct ShutdownSignal;

#[cfg(not(unix))]
impl ShutdownSignal {
    fn new() -> std::io::Result<Self> {
        Ok(Self)
    }

    async fn recv(self) -> std::io::Result<()> {
        tokio::signal::ctrl_c().await
    }
}
