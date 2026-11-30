//! Bazel's startup options, the options before the command, as in
//! `bazel --nohome_rc --bazelrc=ci.bazelrc build //...`.
//!
//! Razel accepts each of Bazel's startup options, so that Bazel command lines work unchanged.
//! Most of them configure Bazel's server, its JVM or its output tree. Razel has no server or JVM,
//! and does not write an output tree yet, so they have no effect. Razel does not read rc files
//! yet either, but like Bazel it fails if a `--bazelrc` file can't be read, and it warns that the
//! file is ignored.
//!
//! See <https://bazel.build/reference/command-line-reference#startup-options>.

use anyhow::Context;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Args, Command, FromArgMatches};
use std::fmt;
use std::path::{Path, PathBuf};

const HELP_HEADING: &str = "Startup options";

/// The rc file that makes Bazel ignore the `--bazelrc` options after it.
const NULL_RC_FILE: &str = "/dev/null";

/// The help after the list of options, for the startup options that `--help` doesn't show.
pub(crate) const AFTER_HELP: &str = "Startup options come before the command. \
Razel also accepts Bazel's other startup options, such as --output_base and --batch, \
but they have no effect: razel has no server or JVM, and does not read rc files or write an \
output tree yet.";

/// One of Bazel's startup options.
#[derive(Debug)]
struct StartupOption {
    name: &'static str,
    kind: Kind,
    /// The name of the value in `--help`, for options with values.
    value_name: &'static str,
    /// The help of the options that `--help` shows, which are the ones that change what razel
    /// does.
    help: Option<&'static str>,
}

#[derive(Debug)]
enum Kind {
    /// A boolean, given as `--name` or `--noname`. Bazel always negates a name with `no`, but
    /// clap needs static names, so `boolean!` spells out the negation.
    Boolean { negation: &'static str },
    /// An option with a value, given as `--name=value` or `--name value`. The last one wins.
    Value,
    /// Like `Value`, but each occurrence adds a value.
    Values,
}

macro_rules! boolean {
    ($name:literal) => {
        boolean!($name, None)
    };
    ($name:literal, $help:expr) => {
        StartupOption {
            name: $name,
            kind: Kind::Boolean {
                negation: concat!("no", $name),
            },
            value_name: "",
            help: $help,
        }
    };
}

const fn value(name: &'static str) -> StartupOption {
    StartupOption {
        name,
        kind: Kind::Value,
        value_name: "VALUE",
        help: None,
    }
}

/// Bazel's startup options, listed by `bazel help startup_options`.
///
/// `--invocation_policy` is missing: ignoring it would allow options that the policy forbids.
const STARTUP_OPTIONS: &[StartupOption] = &[
    boolean!("autodetect_server_javabase"),
    boolean!("batch"),
    boolean!("batch_cpu_scheduling"),
    StartupOption {
        name: "bazelrc",
        kind: Kind::Values,
        value_name: "PATH",
        help: Some("An rc file, which razel checks is readable but doesn't read yet"),
    },
    boolean!("block_for_lock"),
    boolean!("client_debug"),
    value("command_port"),
    value("connect_timeout_secs"),
    value("digest_function"),
    value("experimental_cgroup_parent"),
    boolean!("experimental_remote_repo_contents_cache"),
    boolean!("experimental_run_in_user_cgroup"),
    value("extra_classpath"),
    value("failure_detail_out"),
    boolean!("fatal_event_bus_exceptions"),
    boolean!("home_rc"),
    StartupOption {
        name: "host_jvm_args",
        kind: Kind::Values,
        value_name: "VALUE",
        help: None,
    },
    boolean!("host_jvm_debug"),
    value("host_jvm_profile"),
    boolean!("idle_server_tasks"),
    boolean!("ignore_all_rc_files"),
    value("install_base"),
    value("io_nice_level"),
    value("local_startup_timeout_secs"),
    value("macos_qos_class"),
    value("max_idle_secs"),
    value("output_base"),
    value("output_user_root"),
    boolean!("preemptible"),
    boolean!("quiet", Some("Print only errors, without warnings")),
    value("server_javabase"),
    value("server_jvm_out"),
    boolean!("shutdown_on_low_sys_mem"),
    boolean!("system_rc"),
    value("unix_digest_hash_attribute_name"),
    boolean!("unlimit_coredumps"),
    boolean!("windows_enable_symlinks"),
    boolean!("workspace_rc"),
    boolean!("write_command_log"),
];

/// The startup options on the command line.
#[derive(Debug, Default)]
pub struct StartupOptions {
    /// In command-line order, without the ones that later ones override.
    options: Vec<StartupArg>,
}

/// A startup option on the command line.
#[derive(Debug)]
struct StartupArg {
    option: &'static StartupOption,
    value: StartupValue,
}

#[derive(Debug)]
enum StartupValue {
    Boolean(bool),
    String(String),
}

impl StartupOptions {
    /// The options in Bazel's canonical form, as in the Build Event Protocol.
    pub(crate) fn canonical(&self) -> Vec<String> {
        self.options.iter().map(ToString::to_string).collect()
    }

    /// Whether `--quiet` asks for errors only.
    pub(crate) fn quiet(&self) -> bool {
        self.boolean("quiet").unwrap_or(false)
    }

    /// The `--bazelrc` files that Bazel would read, which razel ignores.
    ///
    /// Like Bazel, `--bazelrc=/dev/null` ignores the later `--bazelrc` options,
    /// `--ignore_all_rc_files` ignores all of them, each file must be readable, and a file given
    /// twice is read once.
    pub(crate) async fn rc_files(&self) -> anyhow::Result<Vec<PathBuf>> {
        if self.boolean("ignore_all_rc_files").unwrap_or(false) {
            return Ok(Vec::new());
        }

        let mut files = Vec::new();
        for value in self.strings("bazelrc") {
            if value == NULL_RC_FILE {
                break;
            }
            let path = path_from_flag(value);
            check_readable(&path)
                .await
                .with_context(|| format!("Unable to read .bazelrc file '{}'", path.display()))?;
            // Bazel reads each rc file once.
            if !files.contains(&path) {
                files.push(path);
            }
        }
        Ok(files)
    }

    fn boolean(&self, name: &str) -> Option<bool> {
        self.options.iter().rev().find_map(|arg| match arg.value {
            StartupValue::Boolean(enabled) if arg.option.name == name => Some(enabled),
            _ => None,
        })
    }

    fn strings<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.options.iter().filter_map(move |arg| match &arg.value {
            StartupValue::String(value) if arg.option.name == name => Some(value.as_str()),
            _ => None,
        })
    }
}

/// Finds the startup options before the command when full parsing failed, for reporting the
/// failure. Returns the startup options in canonical form, and the other arguments.
pub(crate) fn partition_unparsed(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut startup = Vec::new();
    let mut others = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        // The command ends the startup options.
        if !arg.starts_with('-') || arg == "--" {
            others.push(arg.clone());
            break;
        }
        match Unparsed::new(arg) {
            Some(Unparsed::Complete(arg)) => startup.push(arg.to_string()),
            Some(Unparsed::NeedsValue(option)) => {
                if let Some(value) = args.next() {
                    startup.push(StartupArg::string(option, value.clone()).to_string());
                }
            }
            None => others.push(arg.clone()),
        }
    }
    others.extend(args.cloned());
    (startup, others)
}

/// A startup option in an argument that full parsing didn't accept.
enum Unparsed {
    Complete(StartupArg),
    /// An option whose value is the next argument.
    NeedsValue(&'static StartupOption),
}

impl Unparsed {
    fn new(arg: &str) -> Option<Self> {
        let flag = arg.strip_prefix("--")?;
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (flag, None),
        };
        STARTUP_OPTIONS
            .iter()
            .find_map(|option| match (&option.kind, value) {
                (Kind::Boolean { .. }, None) if name == option.name => {
                    Some(Self::Complete(StartupArg::boolean(option, true)))
                }
                (Kind::Boolean { negation }, None) if name == *negation => {
                    Some(Self::Complete(StartupArg::boolean(option, false)))
                }
                (Kind::Value | Kind::Values, Some(value)) if name == option.name => {
                    Some(Self::Complete(StartupArg::string(option, value.to_owned())))
                }
                (Kind::Value | Kind::Values, None) if name == option.name => {
                    Some(Self::NeedsValue(option))
                }
                _ => None,
            })
    }
}

impl StartupArg {
    fn boolean(option: &'static StartupOption, enabled: bool) -> Self {
        Self {
            option,
            value: StartupValue::Boolean(enabled),
        }
    }

    fn string(option: &'static StartupOption, value: String) -> Self {
        Self {
            option,
            value: StartupValue::String(value),
        }
    }
}

impl fmt::Display for StartupArg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.value {
            StartupValue::Boolean(enabled) => {
                write!(formatter, "--{}", self.option.boolean_flag(*enabled))
            }
            StartupValue::String(value) => write!(formatter, "--{}={value}", self.option.name),
        }
    }
}

impl StartupOption {
    /// The flag that sets a boolean option to `enabled`: its name or its negation.
    fn boolean_flag(&self, enabled: bool) -> &'static str {
        match self.kind {
            Kind::Boolean { negation } if !enabled => negation,
            _ => self.name,
        }
    }

    fn args(&self) -> Vec<Arg> {
        let arg = Arg::new(self.name)
            .long(self.name)
            .help_heading(HELP_HEADING)
            .hide(self.help.is_none());
        let arg = match self.help {
            Some(help) => arg.help(help),
            None => arg,
        };
        match self.kind {
            Kind::Boolean { negation } => vec![
                arg.action(ArgAction::SetTrue).overrides_with(negation),
                Arg::new(negation)
                    .long(negation)
                    .action(ArgAction::SetTrue)
                    .overrides_with(self.name)
                    .hide(true),
            ],
            // Like Bazel, take the next argument as the value even if it starts with `-`, as in
            // `--host_jvm_args -Xmx4g`.
            Kind::Value => vec![
                arg.action(ArgAction::Set)
                    .value_name(self.value_name)
                    .allow_hyphen_values(true),
            ],
            Kind::Values => vec![
                arg.action(ArgAction::Append)
                    .value_name(self.value_name)
                    .allow_hyphen_values(true),
            ],
        }
    }

    /// The occurrences of this option on the command line, with their indices.
    fn given(&'static self, matches: &ArgMatches) -> Vec<(usize, StartupArg)> {
        let given_flag = |id: &str| {
            matches
                .index_of(id)
                .filter(|_| matches.value_source(id) == Some(ValueSource::CommandLine))
        };
        match self.kind {
            Kind::Boolean { negation } => [(self.name, true), (negation, false)]
                .into_iter()
                .filter_map(|(id, enabled)| {
                    given_flag(id).map(|index| (index, StartupArg::boolean(self, enabled)))
                })
                .collect(),
            Kind::Value | Kind::Values => matches
                .get_many::<String>(self.name)
                .into_iter()
                .flatten()
                .zip(matches.indices_of(self.name).into_iter().flatten())
                .map(|(value, index)| (index, StartupArg::string(self, value.clone())))
                .collect(),
        }
    }
}

impl Args for StartupOptions {
    fn augment_args(command: Command) -> Command {
        command.args(STARTUP_OPTIONS.iter().flat_map(StartupOption::args))
    }

    fn augment_args_for_update(command: Command) -> Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for StartupOptions {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let mut given = STARTUP_OPTIONS
            .iter()
            .flat_map(|option| option.given(matches))
            .collect::<Vec<_>>();
        given.sort_by_key(|(index, _)| *index);
        Ok(Self {
            options: given.into_iter().map(|(_, option)| option).collect(),
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// The path of a path-valued startup option. Like Bazel, a relative path is relative to the
/// working directory, and a leading `~` is the home directory.
fn path_from_flag(value: &str) -> PathBuf {
    if let Some(path) = value.strip_prefix('~')
        && let Some(home) = std::env::home_dir()
    {
        return home.join(path.trim_start_matches(std::path::is_separator));
    }
    std::env::current_dir().map_or_else(|_| value.into(), |cwd| cwd.join(value))
}

async fn check_readable(path: &Path) -> std::io::Result<()> {
    let file = tokio::fs::File::open(path).await?;
    if file.metadata().await?.is_dir() {
        return Err(std::io::ErrorKind::IsADirectory.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::{CommandFactory, Parser};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("razel").chain(args.iter().copied()))
    }

    fn canonical(args: &[&str]) -> Vec<String> {
        parse(args).unwrap().startup.canonical()
    }

    #[test]
    fn startup_options_precede_the_command() {
        assert_eq!(
            canonical(&[
                "--nohome_rc",
                "--nosystem_rc",
                "--bazelrc=/tmp/bazelrc",
                "version",
            ]),
            ["--nohome_rc", "--nosystem_rc", "--bazelrc=/tmp/bazelrc"]
        );
        assert!(canonical(&["version"]).is_empty());

        // As in Bazel, they are not command options.
        for args in [
            &["version", "--nohome_rc"][..],
            &["query", "--output_base=/tmp/out", "//:all"],
            &["build", "--batch", "//:all"],
        ] {
            let error = parse(args).err().unwrap();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn startup_options_use_bazel_syntax() {
        // Values may be separate arguments, even if they start with `-`.
        assert_eq!(
            canonical(&[
                "--host_jvm_args",
                "-Xmx4g",
                "--output_base",
                "/tmp/out",
                "--host_jvm_args=-Dname=value",
                "query",
                "//:all",
            ]),
            [
                "--host_jvm_args=-Xmx4g",
                "--output_base=/tmp/out",
                "--host_jvm_args=-Dname=value",
            ]
        );

        // The last value of a boolean or single-valued option wins.
        assert_eq!(
            canonical(&[
                "--batch",
                "--max_idle_secs=5",
                "--nobatch",
                "--max_idle_secs=10",
                "--quiet",
                "--quiet",
                "version",
            ]),
            ["--nobatch", "--max_idle_secs=10", "--quiet"]
        );
        let cli = parse(&["--noquiet", "--quiet", "version"]).unwrap();
        assert!(cli.startup.quiet());
        let cli = parse(&["--quiet", "--noquiet", "version"]).unwrap();
        assert!(!cli.startup.quiet());

        // Only booleans have negations, and they don't take values.
        assert!(parse(&["--batch=true", "version"]).is_err());
        assert!(parse(&["--nooutput_base=/tmp/out", "version"]).is_err());
        // `version` is the output base here, which leaves no command.
        assert!(parse(&["--output_base", "version"]).is_err());
        // See STARTUP_OPTIONS.
        assert!(parse(&["--invocation_policy=", "version"]).is_err());
    }

    #[test]
    fn startup_options_are_valid_arguments() {
        let command = Cli::command();
        command.clone().debug_assert();

        for option in STARTUP_OPTIONS {
            let args = match option.kind {
                Kind::Boolean { negation } => {
                    vec![format!("--{}", option.name), format!("--{negation}")]
                }
                Kind::Value | Kind::Values => vec![format!("--{}=value", option.name)],
            };
            for arg in args {
                let matches = command
                    .clone()
                    .try_get_matches_from(["razel", &arg, "version"])
                    .unwrap();
                let cli = Cli::from_arg_matches(&matches).unwrap();
                assert_eq!(cli.startup.canonical(), [arg]);
            }
        }
    }

    async fn rc_files(startup_args: &[String]) -> anyhow::Result<Vec<PathBuf>> {
        let args = startup_args
            .iter()
            .map(String::as_str)
            .chain(["version"])
            .collect::<Vec<_>>();
        parse(&args).unwrap().startup.rc_files().await
    }

    fn bazelrc(path: &Path) -> String {
        format!("--bazelrc={}", path.display())
    }

    #[tokio::test]
    async fn rc_files_must_be_readable() {
        let temp = assert_fs::TempDir::new().unwrap();
        let rc = temp.path().join("bazelrc");
        std::fs::write(&rc, "common --verbose_failures\n").unwrap();
        let missing = temp.path().join("missing");

        // Like Bazel, each rc file is read once.
        assert_eq!(
            rc_files(&[bazelrc(&rc), bazelrc(&rc)]).await.unwrap(),
            std::slice::from_ref(&rc)
        );

        let error = rc_files(&[bazelrc(&missing)]).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Unable to read .bazelrc file '{}'", missing.display())
        );
        let error = rc_files(&[bazelrc(temp.path())]).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Unable to read .bazelrc file '{}'", temp.path().display())
        );

        // Bazel ignores the rc files after /dev/null, or all of them with --ignore_all_rc_files.
        assert_eq!(
            rc_files(&[
                bazelrc(&rc),
                "--bazelrc=/dev/null".to_owned(),
                bazelrc(&missing)
            ])
            .await
            .unwrap(),
            std::slice::from_ref(&rc)
        );
        assert!(
            rc_files(&["--ignore_all_rc_files".to_owned(), bazelrc(&missing)])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            rc_files(&[
                "--ignore_all_rc_files".to_owned(),
                "--noignore_all_rc_files".to_owned(),
                bazelrc(&missing)
            ])
            .await
            .is_err()
        );
    }

    #[test]
    fn rc_file_paths_are_absolute() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(path_from_flag("tools/bazelrc"), cwd.join("tools/bazelrc"));
        assert_eq!(path_from_flag("/etc/bazelrc"), Path::new("/etc/bazelrc"));
        if let Some(home) = std::env::home_dir() {
            assert_eq!(path_from_flag("~/.bazelrc"), home.join(".bazelrc"));
        }
    }

    #[test]
    fn unparsed_startup_options_are_found_before_the_command() {
        let args = [
            "--nohome_rc",
            "--bazelrc",
            "/tmp/bazelrc",
            "--build_event_json_file=events.json",
            "--host_jvm_args=-Xmx4g",
            "--batch=1",
            "query",
            "--batch",
            "--unknown",
        ]
        .map(str::to_owned);
        assert_eq!(
            partition_unparsed(&args),
            (
                vec![
                    "--nohome_rc".to_owned(),
                    "--bazelrc=/tmp/bazelrc".to_owned(),
                    "--host_jvm_args=-Xmx4g".to_owned(),
                ],
                [
                    "--build_event_json_file=events.json",
                    "--batch=1",
                    "query",
                    "--batch",
                    "--unknown",
                ]
                .map(str::to_owned)
                .to_vec()
            )
        );
    }
}
