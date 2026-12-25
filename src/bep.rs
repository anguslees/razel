use crate::workspace::Workspace;
use crate::{BazelExitCode, Cli, Commands};
use anyhow::{Context, Result};
use bytes::BytesMut;
use clap::parser::ValueSource;
use clap::{Arg, ArgMatches, CommandFactory, ValueEnum};
use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, SerializeOptions};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::Subscriber;
use tracing::field::{Field, Visit};
use tracing_subscriber::Layer;
use uuid::Uuid;

#[cfg(not(bazel))]
#[allow(dead_code, clippy::enum_variant_names, clippy::large_enum_variant)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/bep_proto.rs"));
    pub use build_event_stream::*;
}

#[cfg(bazel)]
use build_event_stream_proto::build_event_stream as proto;
use prost_types::Timestamp;

const DESCRIPTOR_BYTES: &[u8] = include_bytes!(env!("RAZEL_BEP_DESCRIPTOR_PATH"));

const TRACE_TARGET: &str = "razel::bep";
const OUTPUT_BUFFER_CAPACITY: usize = 64 * 1_024;

pub(crate) struct BepLayer {
    state: Arc<Mutex<State>>,
}

pub(crate) struct BepHandle {
    state: Option<Arc<Mutex<State>>>,
}

struct Invocation {
    args: Vec<String>,
    command: String,
    explicit_options: Vec<String>,
    host: String,
    patterns: Vec<String>,
    start_time: Timestamp,
    startup_options: Vec<String>,
    user: String,
    uuid: String,
    working_directory: String,
    workspace_directory: String,
}

#[derive(Default)]
struct OutputPaths {
    binary: Option<PathBuf>,
    json: Option<PathBuf>,
    text: Option<PathBuf>,
}

struct State {
    invocation: Invocation,
    writer: Writer,
    writer_error: Option<std::io::Error>,
    started: bool,
    command_line_emitted: bool,
    options_parsed_emitted: bool,
    pattern_emitted: bool,
    finished: bool,
}

enum Sink {
    Binary(BufWriter<File>),
    Json(BufWriter<File>),
    Text(BufWriter<File>),
}

struct Writer {
    binary_buffer: BytesMut,
    descriptor: prost_reflect::MessageDescriptor,
    message_buffer: BytesMut,
    sinks: Vec<Sink>,
}

#[derive(Default)]
struct TraceEventVisitor {
    event: Option<String>,
    exit_code: Option<u8>,
}

impl BepLayer {
    pub(crate) async fn new(cli: &Cli, matches: &ArgMatches) -> Result<(Option<Self>, BepHandle)> {
        let paths = OutputPaths::from_cli(cli);
        if paths.is_empty() {
            return Ok((None, BepHandle { state: None }));
        }

        let invocation = Invocation::new(cli, matches).await?;
        let writer = Writer::new(paths)?;
        let state = Arc::new(Mutex::new(State::new(invocation, writer)));
        Ok((
            Some(Self {
                state: state.clone(),
            }),
            BepHandle { state: Some(state) },
        ))
    }
}

impl BepHandle {
    pub(crate) fn shutdown(mut self) -> Result<()> {
        let Some(state) = self.state.take() else {
            return Ok(());
        };
        state
            .lock()
            .map_err(|_| anyhow::anyhow!("Build Event Protocol state lock was poisoned"))?
            .shutdown()
    }
}

pub(crate) async fn report_command_line_error(args: &[String]) -> Result<()> {
    let (command_line, paths) = UnparsedCommandLine::new(args);
    if paths.is_empty() {
        return Ok(());
    }

    let invocation = Invocation::for_command_line_error(args, command_line).await?;
    let writer = Writer::new(paths)?;
    let mut state = State::new(invocation, writer);
    let events = [
        state.started_event(),
        state.command_line_event(),
        state.options_parsed_event(),
        state.finished_event(BazelExitCode::CommandLineError),
    ];
    for event in events {
        state.write_event(&event);
    }
    state.shutdown()
}

impl<S> Layer<S> for BepLayer
where
    S: Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != TRACE_TARGET {
            return;
        }

        let mut visitor = TraceEventVisitor::default();
        event.record(&mut visitor);
        let Some(event) = visitor.event.as_deref() else {
            return;
        };
        let Ok(mut state) = self.state.lock() else {
            return;
        };

        let build_event = match event {
            "started" if !state.started => {
                state.started = true;
                Some(state.started_event())
            }
            "command_line" if state.started && !state.command_line_emitted && !state.finished => {
                state.command_line_emitted = true;
                Some(state.command_line_event())
            }
            "options_parsed"
                if state.started && !state.options_parsed_emitted && !state.finished =>
            {
                state.options_parsed_emitted = true;
                Some(state.options_parsed_event())
            }
            event @ ("pattern_aborted" | "pattern_interrupted")
                if state.started && !state.pattern_emitted && !state.finished =>
            {
                state.pattern_emitted = true;
                let reason = if event == "pattern_interrupted" {
                    proto::aborted::AbortReason::UserInterrupted
                } else {
                    proto::aborted::AbortReason::Incomplete
                };
                state.pattern_aborted_event(reason)
            }
            "finished" if state.started && !state.finished => {
                state.finished = true;
                Some(state.finished_event(BazelExitCode::from_code(visitor.exit_code.unwrap_or(1))))
            }
            _ => None,
        };
        if let Some(event) = build_event {
            state.write_event(&event);
        }
    }
}

impl Visit for TraceEventVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "exit_code" {
            self.exit_code = u8::try_from(value).ok();
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "bep_event" {
            self.event = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

impl Invocation {
    async fn new(cli: &Cli, matches: &ArgMatches) -> Result<Self> {
        let args: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let working_directory =
            std::env::current_dir().context("failed to determine the working directory for BEP")?;
        let workspace_directory = Workspace::find_root(&working_directory)
            .await
            .context("failed to find the workspace directory for BEP")?
            .unwrap_or_else(|| working_directory.clone());
        let explicit_options = explicit_options(cli, matches);
        let (command, patterns) = match &cli.command {
            Commands::Version => ("version", Vec::new()),
            Commands::Build { targets, .. } => ("build", targets.clone()),
            Commands::Test { targets, .. } => ("test", targets.clone()),
            Commands::Run { target, .. } => ("run", vec![target.clone()]),
            Commands::Query(_) => ("query", Vec::new()),
            Commands::Cquery(_) => ("cquery", Vec::new()),
            Commands::Aquery(_) => ("aquery", Vec::new()),
            Commands::Clean(_) => ("clean", Vec::new()),
            Commands::Shutdown(_) => ("shutdown", Vec::new()),
            Commands::Mod(_) => ("mod", Vec::new()),
        };

        Ok(Self {
            args,
            command: command.to_owned(),
            explicit_options,
            host: hostname(),
            patterns,
            start_time: timestamp_now(),
            startup_options: cli.startup.canonical(),
            user: username(),
            uuid: Uuid::new_v4().to_string(),
            working_directory: working_directory.display().to_string(),
            workspace_directory: workspace_directory.display().to_string(),
        })
    }

    async fn for_command_line_error(
        args: &[String],
        command_line: UnparsedCommandLine,
    ) -> Result<Self> {
        // Full Clap parsing failed, so this fallback can only recover basic BEP metadata.
        let working_directory =
            std::env::current_dir().context("failed to determine the working directory for BEP")?;
        let workspace_directory = Workspace::find_root(&working_directory)
            .await
            .context("failed to find the workspace directory for BEP")?
            .unwrap_or_else(|| working_directory.clone());
        Ok(Self {
            args: args.to_vec(),
            command: command_line.command,
            explicit_options: command_line.explicit_options,
            host: hostname(),
            patterns: Vec::new(),
            start_time: timestamp_now(),
            startup_options: command_line.startup_options,
            user: username(),
            uuid: Uuid::new_v4().to_string(),
            working_directory: working_directory.display().to_string(),
            workspace_directory: workspace_directory.display().to_string(),
        })
    }
}

impl OutputPaths {
    fn from_cli(cli: &Cli) -> Self {
        Self {
            binary: cli.build_event_binary_file.clone(),
            json: cli.build_event_json_file.clone(),
            text: cli.build_event_text_file.clone(),
        }
    }

    /// The path for an option, if it is a BEP output option.
    fn path_mut(&mut self, option: &Arg) -> Option<&mut Option<PathBuf>> {
        match option.get_id().as_str() {
            "build_event_binary_file" => Some(&mut self.binary),
            "build_event_json_file" => Some(&mut self.json),
            "build_event_text_file" => Some(&mut self.text),
            _ => None,
        }
    }

    fn is_empty(&self) -> bool {
        self.binary.is_none() && self.json.is_none() && self.text.is_none()
    }
}

/// A command line that Clap rejected, read as far as possible to report the failure.
///
/// The arguments are read with the definitions of the parser that rejected them, so each value is
/// where the parser takes it from. For example, in `--host_jvm_args --build_event_json_file=x`,
/// the second argument is a JVM argument rather than a BEP output. Unlike the parser, this keeps
/// going after an unknown option. Do not use it once standard command-line parsing has succeeded.
#[derive(Default)]
struct UnparsedCommandLine {
    /// The command, if it is known.
    command: String,
    /// The startup options, before the command, in canonical form.
    startup_options: Vec<String>,
    /// The other options, with full names and `=` values if they are known.
    explicit_options: Vec<String>,
}

impl UnparsedCommandLine {
    /// Reads the command line, and the BEP outputs that it asks for.
    fn new(args: &[String]) -> (Self, OutputPaths) {
        let mut cli = Cli::command();
        // Gives each subcommand the global options, and each option its number of values.
        cli.build();

        let mut command_line = Self::default();
        let mut paths = OutputPaths::default();
        // Before the command come startup options and razel's global options.
        let mut options = cli.get_arguments().collect::<Vec<_>>();
        let mut after_command = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            // The remaining arguments are not options.
            if arg == "--" {
                break;
            }
            let Some((option, value)) = find_option(&options, arg) else {
                if arg.starts_with('-') {
                    // Unknown options, and options in a form Bazel rejects, are reported as given.
                    command_line.explicit_options.push(arg.clone());
                } else if !after_command {
                    after_command = true;
                    // An unknown command only has razel's global options.
                    options = match cli.find_subcommand(arg) {
                        Some(command) => {
                            command_line.command = command.get_name().to_owned();
                            command.get_arguments().collect()
                        }
                        None => cli
                            .get_arguments()
                            .filter(|option| option.is_global_set())
                            .collect(),
                    };
                }
                continue;
            };
            let value = match value {
                None if takes_next_value(option, args.as_slice().first()) => {
                    args.next().map(String::as_str)
                }
                value => value,
            };

            if let Some(path) = paths.path_mut(option)
                && let Some(value) = value.filter(|value| !value.is_empty())
            {
                *path = Some(value.into());
            }
            let name = match (option.get_long(), option.get_short()) {
                (Some(long), _) => format!("--{long}"),
                (None, Some(short)) => format!("-{short}"),
                (None, None) => arg.clone(),
            };
            let canonical = match value {
                Some(value) => format!("{name}={value}"),
                None => name,
            };
            if after_command || option.is_global_set() {
                command_line.explicit_options.push(canonical);
            } else {
                command_line.startup_options.push(canonical);
            }
        }
        (command_line, paths)
    }
}

/// Finds the option that an argument gives, with the value in the same argument.
fn find_option<'option, 'arg>(
    options: &[&'option Arg],
    arg: &'arg str,
) -> Option<(&'option Arg, Option<&'arg str>)> {
    if let Some(flag) = arg.strip_prefix("--") {
        let (name, value) = flag
            .split_once('=')
            .map_or((flag, None), |(name, value)| (name, Some(value)));
        let option = options
            .iter()
            .copied()
            .find(|option| option.get_long() == Some(name))?;
        return (value.is_none() || option.get_action().takes_values()).then_some((option, value));
    }

    // Like Bazel, a short option is the single character alone, as in `-c opt`.
    let mut chars = arg.strip_prefix('-')?.chars();
    let (Some(short), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let option = options
        .iter()
        .copied()
        .find(|option| option.get_short() == Some(short))?;
    Some((option, None))
}

/// Whether an option without a value in its argument takes the next argument, as Clap does.
fn takes_next_value(option: &Arg, next: Option<&String>) -> bool {
    option
        .get_num_args()
        .is_some_and(|values| values.min_values() > 0)
        && !option.is_require_equals_set()
        && next.is_some_and(|next| !next.starts_with('-') || option.is_allow_hyphen_values_set())
}

impl State {
    fn new(invocation: Invocation, writer: Writer) -> Self {
        Self {
            invocation,
            writer,
            writer_error: None,
            started: false,
            command_line_emitted: false,
            options_parsed_emitted: false,
            pattern_emitted: false,
            finished: false,
        }
    }

    fn write_event(&mut self, event: &proto::BuildEvent) {
        if self.writer_error.is_none() {
            self.writer_error = self.writer.write_event(event).err();
        }
    }

    fn shutdown(&mut self) -> Result<()> {
        let flush_error = self.writer.flush().err();
        if let Some(error) = self.writer_error.take() {
            return Err(error).context("failed to write Build Event Protocol output");
        }
        if let Some(error) = flush_error {
            return Err(error).context("failed to flush Build Event Protocol output");
        }
        Ok(())
    }

    // Bazel still populates the deprecated millisecond field for older BEP consumers.
    #[allow(deprecated)]
    fn started_event(&self) -> proto::BuildEvent {
        let mut children = vec![command_line_id(), options_parsed_id()];
        if !self.invocation.patterns.is_empty() {
            children.push(pattern_id(&self.invocation.patterns));
        }
        children.push(finished_id());

        proto::BuildEvent {
            id: Some(started_id()),
            children,
            last_message: false,
            payload: Some(proto::build_event::Payload::Started(proto::BuildStarted {
                uuid: self.invocation.uuid.clone(),
                start_time_millis: timestamp_millis(&self.invocation.start_time),
                start_time: Some(self.invocation.start_time),
                build_tool_version: env!("CARGO_PKG_VERSION").to_owned(),
                options_description: self.invocation.explicit_options.join(" "),
                command: self.invocation.command.clone(),
                working_directory: self.invocation.working_directory.clone(),
                workspace_directory: self.invocation.workspace_directory.clone(),
                server_pid: i64::from(std::process::id()),
                host: self.invocation.host.clone(),
                user: self.invocation.user.clone(),
            })),
        }
    }

    fn command_line_event(&self) -> proto::BuildEvent {
        proto::BuildEvent {
            id: Some(command_line_id()),
            children: Vec::new(),
            last_message: false,
            payload: Some(proto::build_event::Payload::UnstructuredCommandLine(
                proto::UnstructuredCommandLine {
                    args: self.invocation.args.clone(),
                },
            )),
        }
    }

    fn options_parsed_event(&self) -> proto::BuildEvent {
        proto::BuildEvent {
            id: Some(options_parsed_id()),
            children: Vec::new(),
            last_message: false,
            payload: Some(proto::build_event::Payload::OptionsParsed(
                proto::OptionsParsed {
                    // Razel doesn't read rc files yet, so every startup option is explicit.
                    startup_options: self.invocation.startup_options.clone(),
                    explicit_startup_options: self.invocation.startup_options.clone(),
                    cmd_line: self.invocation.explicit_options.clone(),
                    explicit_cmd_line: self.invocation.explicit_options.clone(),
                    invocation_policy: None,
                    tool_tag: String::new(),
                },
            )),
        }
    }

    fn pattern_aborted_event(
        &self,
        reason: proto::aborted::AbortReason,
    ) -> Option<proto::BuildEvent> {
        if self.invocation.patterns.is_empty() {
            return None;
        }
        let description = if reason == proto::aborted::AbortReason::UserInterrupted {
            "command interrupted"
        } else {
            "target pattern expansion is not implemented"
        };
        Some(proto::BuildEvent {
            id: Some(pattern_id(&self.invocation.patterns)),
            children: Vec::new(),
            last_message: false,
            payload: Some(proto::build_event::Payload::Aborted(proto::Aborted {
                reason: reason.into(),
                description: description.to_owned(),
            })),
        })
    }

    // Bazel still populates the deprecated millisecond field for older BEP consumers.
    #[allow(deprecated)]
    fn finished_event(&self, exit_code: BazelExitCode) -> proto::BuildEvent {
        let finish_time = timestamp_now();
        proto::BuildEvent {
            id: Some(finished_id()),
            children: Vec::new(),
            last_message: true,
            payload: Some(proto::build_event::Payload::Finished(
                proto::BuildFinished {
                    overall_success: exit_code == BazelExitCode::Success,
                    finish_time_millis: timestamp_millis(&finish_time),
                    exit_code: Some(proto::build_finished::ExitCode {
                        name: exit_code.name().to_owned(),
                        code: i32::from(exit_code.code()),
                    }),
                    finish_time: Some(finish_time),
                    anomaly_report: None,
                    failure_detail: None,
                },
            )),
        }
    }
}

impl Writer {
    fn new(paths: OutputPaths) -> Result<Self> {
        let pool = DescriptorPool::decode(DESCRIPTOR_BYTES)
            .context("failed to decode the Build Event Protocol descriptor set")?;
        let descriptor = pool
            .get_message_by_name("build_event_stream.BuildEvent")
            .context("Build Event Protocol descriptor set has no BuildEvent message")?;
        // Bazel accepts its binary, JSON, and text file flags simultaneously.
        let mut sinks = Vec::new();
        if let Some(path) = paths.binary {
            sinks.push(Sink::Binary(open(&path)?));
        }
        if let Some(path) = paths.json {
            sinks.push(Sink::Json(open(&path)?));
        }
        if let Some(path) = paths.text {
            sinks.push(Sink::Text(open(&path)?));
        }
        Ok(Self {
            binary_buffer: BytesMut::new(),
            descriptor,
            message_buffer: BytesMut::new(),
            sinks,
        })
    }

    fn write_event(&mut self, event: &proto::BuildEvent) -> std::io::Result<()> {
        self.message_buffer.clear();
        event
            .encode(&mut self.message_buffer)
            .map_err(std::io::Error::other)?;
        let dynamic = DynamicMessage::decode(self.descriptor.clone(), self.message_buffer.as_ref())
            .map_err(std::io::Error::other)?;
        self.binary_buffer.clear();
        event
            .encode_length_delimited(&mut self.binary_buffer)
            .map_err(std::io::Error::other)?;
        for sink in &mut self.sinks {
            sink.write_event(&self.binary_buffer, &dynamic)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        for sink in &mut self.sinks {
            sink.flush()?;
        }
        Ok(())
    }
}

impl Sink {
    fn write_event(&mut self, binary: &[u8], dynamic: &DynamicMessage) -> std::io::Result<()> {
        match self {
            Self::Binary(writer) => writer.write_all(binary),
            Self::Json(writer) => {
                let mut encoded = Vec::new();
                let mut serializer = serde_json::Serializer::new(&mut encoded);
                dynamic
                    .serialize_with_options(&mut serializer, &SerializeOptions::new())
                    .map_err(std::io::Error::other)?;
                encoded.push(b'\n');
                writer.write_all(&encoded)
            }
            Self::Text(writer) => {
                let message = format!("{dynamic:#}");
                writer.write_all(b"event {\n")?;
                writer.write_all(message.as_bytes())?;
                writer.write_all(b"\n}\n\n")
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Binary(writer) | Self::Json(writer) | Self::Text(writer) => writer.flush(),
        }
    }
}

fn open(path: &Path) -> Result<BufWriter<File>> {
    File::create(path)
        .map(|file| BufWriter::with_capacity(OUTPUT_BUFFER_CAPACITY, file))
        .with_context(|| format!("failed to create BEP output file {}", path.display()))
}

fn started_id() -> proto::BuildEventId {
    event_id(proto::build_event_id::Id::Started(
        proto::build_event_id::BuildStartedId {},
    ))
}

fn command_line_id() -> proto::BuildEventId {
    event_id(proto::build_event_id::Id::UnstructuredCommandLine(
        proto::build_event_id::UnstructuredCommandLineId {},
    ))
}

fn options_parsed_id() -> proto::BuildEventId {
    event_id(proto::build_event_id::Id::OptionsParsed(
        proto::build_event_id::OptionsParsedId {},
    ))
}

fn pattern_id(patterns: &[String]) -> proto::BuildEventId {
    event_id(proto::build_event_id::Id::Pattern(
        proto::build_event_id::PatternExpandedId {
            pattern: patterns.to_vec(),
        },
    ))
}

fn finished_id() -> proto::BuildEventId {
    event_id(proto::build_event_id::Id::BuildFinished(
        proto::build_event_id::BuildFinishedId {},
    ))
}

fn event_id(id: proto::build_event_id::Id) -> proto::BuildEventId {
    proto::BuildEventId { id: Some(id) }
}

fn timestamp_now() -> Timestamp {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    let nanos = i32::try_from(duration.subsec_nanos()).unwrap_or(999_999_999);
    Timestamp { seconds, nanos }
}

fn timestamp_millis(timestamp: &Timestamp) -> i64 {
    timestamp
        .seconds
        .saturating_mul(1_000)
        .saturating_add(i64::from(timestamp.nanos / 1_000_000))
}

#[cfg(unix)]
fn hostname() -> String {
    // SAFETY: on success uname initializes utsname, whose fields are NUL-terminated C strings.
    let hostname = unsafe {
        let mut name = std::mem::MaybeUninit::<libc::utsname>::uninit();
        if libc::uname(name.as_mut_ptr()) != 0 {
            return hostname_from_env();
        }
        let name = name.assume_init();
        std::ffi::CStr::from_ptr(name.nodename.as_ptr())
            .to_string_lossy()
            .into_owned()
    };
    if let Some(short) = hostname.split('.').next()
        && !short.is_empty()
    {
        return short.to_owned();
    }
    hostname_from_env()
}

#[cfg(not(unix))]
fn hostname() -> String {
    hostname_from_env()
}

fn hostname_from_env() -> String {
    first_environment_value(&["HOSTNAME", "COMPUTERNAME"])
        .split('.')
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn username() -> String {
    first_environment_value(&["USER", "LOGNAME", "USERNAME"])
}

fn first_environment_value(names: &[&str]) -> String {
    names
        .iter()
        .filter_map(std::env::var_os)
        .map(|value| value.to_string_lossy().into_owned())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

/// The command-line spelling of an output value.
fn possible(output: impl ValueEnum) -> clap::builder::PossibleValue {
    output
        .to_possible_value()
        .expect("outputs have command-line spellings")
}

fn explicit_options(cli: &Cli, matches: &ArgMatches) -> Vec<String> {
    let mut options = Vec::new();
    if matches.value_source("ignore_dev_dependency") == Some(ValueSource::CommandLine) {
        options.push(format!(
            "--ignore_dev_dependency={}",
            cli.ignore_dev_dependency
        ));
    }
    // The options of module resolution.
    let explicit_global = |id| matches.value_source(id) == Some(ValueSource::CommandLine);
    if explicit_global("registry") {
        options.extend(cli.registry.iter().map(|url| format!("--registry={url}")));
    }
    for (id, mode) in [
        ("check_direct_dependencies", cli.check_direct_dependencies),
        ("check_bazel_compatibility", cli.check_bazel_compatibility),
    ] {
        if explicit_global(id) {
            let mode = mode.to_possible_value().unwrap();
            options.push(format!("--{id}={}", mode.get_name()));
        }
    }
    if explicit_global("allow_yanked_versions") {
        let allowed = cli.allow_yanked_versions.iter();
        options.extend(allowed.map(|modules| format!("--allow_yanked_versions={modules}")));
    }
    if explicit_global("override_module") {
        let overrides = cli.override_module.iter();
        options.extend(
            overrides.map(|(name, path)| format!("--override_module={name}={}", path.display())),
        );
    }
    for (name, path) in [
        ("build_event_binary_file", &cli.build_event_binary_file),
        ("build_event_json_file", &cli.build_event_json_file),
        ("build_event_text_file", &cli.build_event_text_file),
    ] {
        if matches.value_source(name) == Some(ValueSource::CommandLine)
            && let Some(path) = path
        {
            options.push(format!("--{name}={}", path.display()));
        }
    }
    // Each query command has the common query options and an output.
    let (subcommand, query, build) = match &cli.command {
        Commands::Version => ("version", None, None),
        Commands::Build { options, .. } => ("build", None, Some(options)),
        Commands::Test { options, .. } => ("test", None, Some(options)),
        Commands::Run { options, .. } => ("run", None, Some(options)),
        Commands::Query(query) => ("query", Some((&query.query, possible(query.output))), None),
        Commands::Cquery(cquery) => (
            "cquery",
            Some((&cquery.query, possible(cquery.output))),
            Some(&cquery.build),
        ),
        Commands::Aquery(aquery) => (
            "aquery",
            Some((&aquery.query, possible(aquery.output))),
            Some(&aquery.build),
        ),
        Commands::Clean(_) => ("clean", None, None),
        Commands::Shutdown(_) => ("shutdown", None, None),
        Commands::Mod(_) => ("mod", None, None),
    };
    let Some(matches) = matches.subcommand_matches(subcommand) else {
        return options;
    };
    let explicit = |id| matches.value_source(id) == Some(ValueSource::CommandLine);
    if let Some((query, output)) = query {
        if explicit("output") {
            options.push(format!("--output={}", output.get_name()));
        }
        if explicit("query_file")
            && let Some(path) = &query.query_file
        {
            options.push(format!("--query_file={}", path.display()));
        }
    }
    if let Commands::Query(query) = &cli.command
        && explicit("order_output")
    {
        options.push(format!(
            "--order_output={}",
            query.order_output.to_possible_value().unwrap().get_name()
        ));
    }
    // Booleans whose negations take no value. At most one of an option and its negation is set,
    // because each overrides the other.
    let booleans: Vec<(&str, &str, Option<bool>)> = match &cli.command {
        Commands::Clean(clean) => vec![
            ("expunge", "noexpunge", clean.expunge),
            ("async", "noasync", clean.asynchronous),
        ],
        Commands::Aquery(aquery) => aquery.aquery.booleans().collect(),
        _ => Vec::new(),
    };
    for (id, negation, value) in booleans {
        if explicit(id)
            && let Some(enabled) = value
        {
            options.push(format!("--{}", if enabled { id } else { negation }));
        } else if explicit(negation) {
            options.push(format!("--{negation}"));
        }
    }
    if let Commands::Clean(_) = &cli.command
        && explicit("expunge_async")
    {
        options.push("--expunge_async".to_owned());
    }
    if let Commands::Shutdown(shutdown) = &cli.command
        && explicit("iff_heap_size_greater_than")
    {
        options.push(format!(
            "--iff_heap_size_greater_than={}",
            shutdown.iff_heap_size_greater_than
        ));
    }
    if let Some(build) = build {
        // Like Bazel's canonical form: full names, `=` values, and booleans as --name/--noname.
        for (id, name, value) in [
            ("cpu", "cpu", &build.cpu),
            ("host_cpu", "host_cpu", &build.host_cpu),
            (
                "compilation_mode",
                "compilation_mode",
                &build.compilation_mode,
            ),
            (
                "host_compilation_mode",
                "host_compilation_mode",
                &build.host_compilation_mode,
            ),
        ] {
            if explicit(id) {
                options.push(format!("--{name}={value}"));
            }
        }
        for (id, enabled) in [
            ("force_pic", build.force_pic),
            ("no_force_pic", build.no_force_pic.map(|disabled| !disabled)),
        ] {
            if explicit(id)
                && let Some(enabled) = enabled
            {
                options.push(
                    if enabled {
                        "--force_pic"
                    } else {
                        "--noforce_pic"
                    }
                    .to_owned(),
                );
            }
        }
        if explicit("defines") {
            options.extend(
                build
                    .defines
                    .iter()
                    .map(|(name, value)| format!("--define={name}={value}")),
            );
        }
        if explicit("platform")
            && let Some(platform) = &build.platform
        {
            options.push(format!("--platforms={platform}"));
        }
    }
    options
}

// These helpers emit ordinary tracing events; BepLayer is only one possible subscriber.
pub(crate) fn started() {
    tracing::info!(target: TRACE_TARGET, bep_event = "started");
}

pub(crate) fn command_line() {
    tracing::info!(target: TRACE_TARGET, bep_event = "command_line");
}

pub(crate) fn options_parsed() {
    tracing::info!(target: TRACE_TARGET, bep_event = "options_parsed");
}

pub(crate) fn pattern_aborted() {
    tracing::info!(target: TRACE_TARGET, bep_event = "pattern_aborted");
}

pub(crate) fn pattern_interrupted() {
    tracing::info!(target: TRACE_TARGET, bep_event = "pattern_interrupted");
}

pub(crate) fn finished(exit_code: BazelExitCode) {
    tracing::info!(
        target: TRACE_TARGET,
        bep_event = "finished",
        exit_code = i64::from(exit_code.code())
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn interrupted_pattern_reports_user_interrupted() {
        let temp = assert_fs::TempDir::new().unwrap();
        let json = temp.path().join("interrupted.json");
        let invocation = Invocation {
            args: Vec::new(),
            command: "build".to_owned(),
            explicit_options: Vec::new(),
            host: String::new(),
            patterns: vec!["//:target".to_owned()],
            start_time: timestamp_now(),
            startup_options: Vec::new(),
            user: String::new(),
            uuid: String::new(),
            working_directory: String::new(),
            workspace_directory: String::new(),
        };
        let writer = Writer::new(OutputPaths {
            json: Some(json.clone()),
            ..Default::default()
        })
        .unwrap();
        let state = Arc::new(Mutex::new(State::new(invocation, writer)));
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(BepLayer {
                state: state.clone(),
            }),
            || {
                started();
                command_line();
                options_parsed();
                pattern_interrupted();
                finished(BazelExitCode::Interrupted);
            },
        );
        state.lock().unwrap().shutdown().unwrap();

        let events = std::fs::read_to_string(json)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 5);
        assert_eq!(events[3]["aborted"]["reason"], "USER_INTERRUPTED");
        assert_eq!(events[3]["aborted"]["description"], "command interrupted");
        assert_eq!(events[4]["finished"]["exitCode"]["code"], 8);
    }

    fn parsed_explicit_options(args: &[&str]) -> Vec<String> {
        use clap::{CommandFactory, FromArgMatches};

        let matches = Cli::command()
            .try_get_matches_from(std::iter::once("razel").chain(args.iter().copied()))
            .unwrap();
        let cli = Cli::from_arg_matches(&matches).unwrap();
        explicit_options(&cli, &matches)
    }

    #[test]
    fn explicit_options_report_module_resolution_flags() {
        assert!(parsed_explicit_options(&["mod", "graph"]).is_empty());
        assert_eq!(
            parsed_explicit_options(&[
                "mod",
                "graph",
                "--registry=https://a.example",
                "--registry",
                "file:///registry",
                "--check_direct_dependencies=error",
                "--check_bazel_compatibility=off",
                "--allow_yanked_versions=a@1.0,b@2.0",
                "--override_module=local=../local",
            ]),
            [
                "--registry=https://a.example",
                "--registry=file:///registry",
                "--check_direct_dependencies=error",
                "--check_bazel_compatibility=off",
                "--allow_yanked_versions=a@1.0,b@2.0",
                "--override_module=local=../local",
            ]
        );
    }

    #[test]
    fn explicit_options_report_shared_build_and_query_flags() {
        let build_options = [
            "-c",
            "dbg",
            "--cpu=arm",
            "--host_cpu=k8",
            "--host_compilation_mode=fastbuild",
            "--define",
            "a=1",
            "--define=b=2",
            "--force_pic=0",
            "--platforms=//:red",
        ];
        let expected = [
            "--cpu=arm",
            "--host_cpu=k8",
            "--compilation_mode=dbg",
            "--host_compilation_mode=fastbuild",
            "--noforce_pic",
            "--define=a=1",
            "--define=b=2",
            "--platforms=//:red",
        ];
        for command in ["build", "test", "run", "cquery", "aquery"] {
            let args = [&[command][..], &build_options, &["//:target"]].concat();
            assert_eq!(parsed_explicit_options(&args), expected, "{command}");
        }

        // Only options given on the command line are explicit, and --noforce_pic=false
        // canonicalizes to the enabled spelling.
        assert_eq!(
            parsed_explicit_options(&["build", "--noforce_pic=false", "//:target"]),
            ["--force_pic"]
        );
        assert!(parsed_explicit_options(&["cquery", "//:target"]).is_empty());

        assert_eq!(
            parsed_explicit_options(&[
                "cquery",
                "--output=label_kind",
                "--query_file=selection.cquery",
                "--cpu=arm",
            ]),
            [
                "--output=label_kind",
                "--query_file=selection.cquery",
                "--cpu=arm"
            ]
        );
        assert_eq!(
            parsed_explicit_options(&["query", "--order_output", "no", "//:target"]),
            ["--order_output=no"]
        );
        assert!(parsed_explicit_options(&["query", "//:target"]).is_empty());

        // aquery's booleans are canonical, and the last of each and its negation wins.
        assert_eq!(
            parsed_explicit_options(&[
                "aquery",
                "--output=commands",
                "--include_commandline=no",
                "--include_artifacts",
                "--noinclude_artifacts",
                "--noinclude_file_write_contents",
                "--include_file_write_contents",
                "//:target",
            ]),
            [
                "--output=commands",
                "--noinclude_commandline",
                "--noinclude_artifacts",
                "--include_file_write_contents",
            ]
        );
        assert!(parsed_explicit_options(&["aquery", "//:target"]).is_empty());
    }

    #[test]
    fn explicit_options_report_clean_and_shutdown_flags() {
        assert!(parsed_explicit_options(&["clean"]).is_empty());
        // Booleans are canonical, and the last of a boolean and its negation wins.
        assert_eq!(
            parsed_explicit_options(&[
                "clean",
                "--expunge_async",
                "--async=no",
                "--expunge",
                "--noexpunge",
            ]),
            ["--noexpunge", "--noasync", "--expunge_async"]
        );
        assert_eq!(
            parsed_explicit_options(&["clean", "--noexpunge", "--expunge=yes", "--noasync"]),
            ["--expunge", "--noasync"]
        );

        assert!(parsed_explicit_options(&["shutdown"]).is_empty());
        assert_eq!(
            parsed_explicit_options(&["shutdown", "--iff_heap_size_greater_than", "100"]),
            ["--iff_heap_size_greater_than=100"]
        );
    }

    fn unparsed(args: &[&str]) -> (UnparsedCommandLine, OutputPaths) {
        UnparsedCommandLine::new(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn parse_error_fallback_keeps_values_of_shared_build_flags() {
        let (command_line, paths) = unparsed(&[
            "cquery",
            "-c",
            "dbg",
            "--define",
            "a=1",
            "--query_file",
            "q.txt",
            "--unknown",
            // Like Bazel, a short option doesn't include its value.
            "-copt",
            "-c=opt",
            "//:target",
        ]);
        assert_eq!(command_line.command, "cquery");
        assert!(command_line.startup_options.is_empty());
        assert_eq!(
            command_line.explicit_options,
            [
                "--compilation_mode=dbg",
                "--define=a=1",
                "--query_file=q.txt",
                "--unknown",
                "-copt",
                "-c=opt",
            ]
        );
        assert!(paths.is_empty());
    }

    #[test]
    fn parse_error_fallback_takes_values_like_clap() {
        // A JVM argument that looks like a BEP option is not a BEP output.
        let (command_line, paths) = unparsed(&[
            "--host_jvm_args",
            "--build_event_json_file=existing.txt",
            "query",
        ]);
        assert_eq!(command_line.command, "query");
        assert_eq!(
            command_line.startup_options,
            ["--host_jvm_args=--build_event_json_file=existing.txt"]
        );
        assert!(command_line.explicit_options.is_empty());
        assert!(paths.is_empty());

        // The value of a global option is not the command.
        let (command_line, paths) = unparsed(&[
            "--build_event_json_file",
            "events.json",
            "--host_jvm_args",
            "query",
            "version",
            "--unknown",
        ]);
        assert_eq!(command_line.command, "version");
        assert_eq!(command_line.startup_options, ["--host_jvm_args=query"]);
        assert_eq!(
            command_line.explicit_options,
            ["--build_event_json_file=events.json", "--unknown"]
        );
        assert_eq!(paths.json.as_deref(), Some(Path::new("events.json")));
    }

    #[test]
    fn parse_error_fallback_finds_startup_options_before_the_command() {
        let (command_line, paths) = unparsed(&[
            "--nohome_rc",
            "--bazelrc",
            "/tmp/bazelrc",
            "--build_event_json_file=events.json",
            "--batch=1",
            "query",
            "--batch",
            "--build_event_text_file",
            "events.txt",
            "--",
            "--build_event_binary_file=events.bin",
        ]);
        assert_eq!(command_line.command, "query");
        assert_eq!(
            command_line.startup_options,
            ["--nohome_rc", "--bazelrc=/tmp/bazelrc"]
        );
        // `--batch` takes no value, and isn't an option of the command.
        assert_eq!(
            command_line.explicit_options,
            [
                "--build_event_json_file=events.json",
                "--batch=1",
                "--batch",
                "--build_event_text_file=events.txt",
            ]
        );
        assert_eq!(paths.json.as_deref(), Some(Path::new("events.json")));
        assert_eq!(paths.text.as_deref(), Some(Path::new("events.txt")));
        assert!(paths.binary.is_none());

        // An unknown command only has razel's global options.
        let (command_line, paths) =
            unparsed(&["bogus", "--nohome_rc", "--build_event_json_file=x"]);
        assert_eq!(command_line.command, "");
        assert!(command_line.startup_options.is_empty());
        assert_eq!(
            command_line.explicit_options,
            ["--nohome_rc", "--build_event_json_file=x"]
        );
        assert_eq!(paths.json.as_deref(), Some(Path::new("x")));
    }
}
