//! The actions that analysis registers to build targets, as `aquery` reports them.
//!
//! Paths, command lines and messages follow Bazel's, so that `aquery` output can be compared.

use crate::bazel::label::{CanonicalLabel, CanonicalRepo, MAIN_REPO};
use crate::bazel::package::PackageId;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

/// The shell that runs genrule commands, from Bazel's default shell toolchain.
pub(crate) const SHELL: &str = "/bin/bash";

/// The environment of spawned actions under Bazel's default strict action environment.
pub(crate) const DEFAULT_ENVIRONMENT: &[(&str, &str)] = &[("PATH", "/bin:/usr/bin:/usr/local/bin")];

/// The platform that actions run on. Razel runs actions on the host, as Bazel does without
/// registered execution platforms.
pub(crate) const EXECUTION_PLATFORM: &str = "@@platforms//host:host";

/// The longest command that Bazel passes to the shell with `-c`, in UTF-16 code units. Longer
/// commands are written to a script.
const MAX_COMMAND_LENGTH: usize = 64000;

/// A file that actions read or write.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Artifact {
    /// The path from the execution root: the artifact's root, such as
    /// `bazel-out/k8-fastbuild/bin` or nothing for source files, then its repository's files,
    /// then the path within the repository.
    exec_path: String,
    /// Where the path from the artifact's root starts.
    root_relative_start: usize,
    /// The repository that the file belongs to.
    repo: CanonicalRepo<'static>,
    /// Where the path within the repository starts.
    repo_relative_start: usize,
}

impl Artifact {
    /// The file `name` of `package`, under `root`.
    fn new(root: &str, package: &PackageId<'_>, name: &str) -> Self {
        let root_relative = join(&package.exec_path(), name);
        let root_relative_start = if root.is_empty() { 0 } else { root.len() + 1 };
        let repo_files = package.repository.exec_path();
        let repo_relative_start = root_relative_start
            + if repo_files.is_empty() {
                0
            } else {
                repo_files.len() + 1
            };
        Self {
            exec_path: join(root, &root_relative),
            root_relative_start,
            repo: package.repository.clone().into_owned(),
            repo_relative_start,
        }
    }

    /// The source file `label`.
    pub(crate) fn source(label: &CanonicalLabel<'_>) -> Self {
        Self::new("", &PackageId::of_label(label), label.name())
    }

    /// The file `label` that actions generate in `bin_directory`.
    pub(crate) fn derived(bin_directory: &str, label: &CanonicalLabel<'_>) -> Self {
        Self::new(bin_directory, &PackageId::of_label(label), label.name())
    }

    /// The files in `output_path` that stamped actions read the workspace status from.
    pub(crate) fn workspace_status(output_path: &str) -> [Self; 2] {
        let root = PackageId::new(MAIN_REPO, "");
        ["stable-status.txt", "volatile-status.txt"].map(|name| Self::new(output_path, &root, name))
    }

    pub(crate) fn exec_path(&self) -> &str {
        &self.exec_path
    }

    /// The path from the artifact's root, as Bazel's `Artifact.prettyPrint()`.
    pub(crate) fn root_relative_path(&self) -> &str {
        &self.exec_path[self.root_relative_start..]
    }

    /// The path within the artifact's repository.
    fn repo_relative_path(&self) -> &str {
        &self.exec_path[self.repo_relative_start..]
    }

    /// The path in the runfiles tree, relative to the main repository's runfiles.
    pub(crate) fn runfiles_path(&self) -> String {
        join(&self.repo.runfiles_path(), self.repo_relative_path())
    }

    /// The path that the runfiles libraries' `Rlocation` takes, starting with the repository's
    /// runfiles directory.
    pub(crate) fn rlocation_path(&self) -> String {
        join(self.repo.runfiles_directory(), self.repo_relative_path())
    }
}

/// The directory in `output_path` where actions of the configuration named `mnemonic` write
/// files, such as `bazel-out/k8-fastbuild/bin`.
pub(crate) fn bin_directory(output_path: &str, mnemonic: &str) -> String {
    format!("{output_path}/{mnemonic}/bin")
}

/// Joins two relative paths, either of which may be empty.
pub(crate) fn join(parent: &str, child: &str) -> String {
    match (parent.is_empty(), child.is_empty()) {
        (true, _) => child.to_owned(),
        (_, true) => parent.to_owned(),
        _ => format!("{parent}/{child}"),
    }
}

/// Quotes `text` for a POSIX shell as Bazel's `ShellEscaper` does: unchanged if it only has safe
/// characters, otherwise in single quotes.
pub(crate) fn shell_escape(text: &str) -> Cow<'_, str> {
    if text.is_empty() {
        Cow::Borrowed("''")
    } else if text
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"@%-_+:,./".contains(&byte))
    {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("'{}'", text.replace('\'', "'\\''")))
    }
}

/// An action, which runs a command or writes a file.
#[derive(Clone, Debug)]
pub(crate) struct Action {
    /// The kind of action, such as `Genrule`.
    pub(crate) mnemonic: &'static str,
    /// The message that describes the action while it runs.
    pub(crate) progress_message: String,
    pub(crate) inputs: Vec<Artifact>,
    pub(crate) outputs: Vec<Artifact>,
    pub(crate) kind: ActionKind,
}

#[derive(Clone, Debug)]
pub(crate) enum ActionKind {
    /// Runs a command.
    Spawn {
        arguments: Vec<String>,
        environment: &'static [(&'static str, &'static str)],
        /// Requirements on how the command runs, such as `no-remote`.
        execution_info: BTreeMap<String, String>,
    },
    /// Writes `contents` to the only output.
    FileWrite { contents: String, executable: bool },
}

impl Action {
    /// A digest of everything that determines what the action does, in configuration `checksum`.
    pub(crate) fn key(&self, checksum: &str) -> String {
        let mut hasher = blake3::Hasher::new();
        // Each field is preceded by its length, so that different fields never hash the same.
        let mut field = |value: &str| {
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(value.as_bytes());
        };
        field(self.mnemonic);
        field(checksum);
        for (name, artifacts) in [("inputs", &self.inputs), ("outputs", &self.outputs)] {
            field(name);
            let mut paths = artifacts
                .iter()
                .map(Artifact::exec_path)
                .collect::<Vec<_>>();
            paths.sort_unstable();
            for path in paths {
                field(path);
            }
        }
        match &self.kind {
            ActionKind::Spawn {
                arguments,
                environment,
                execution_info,
            } => {
                field("arguments");
                arguments.iter().for_each(|argument| field(argument));
                field("environment");
                for (name, value) in *environment {
                    field(name);
                    field(value);
                }
                field("execution_info");
                for (name, value) in execution_info {
                    field(name);
                    field(value);
                }
            }
            ActionKind::FileWrite {
                contents,
                executable,
            } => {
                field("contents");
                field(contents);
                field(if *executable { "executable" } else { "regular" });
            }
        }
        hasher.finalize().to_hex().to_string()
    }

    /// The arguments of the command that the action runs, if it runs one.
    pub(crate) fn arguments(&self) -> Option<&[String]> {
        match &self.kind {
            ActionKind::Spawn { arguments, .. } => Some(arguments),
            ActionKind::FileWrite { .. } => None,
        }
    }
}

/// Requirements on how the actions of a rule with `tags` run: the tags that Bazel treats as
/// execution requirements, with empty values.
pub(crate) fn execution_info_from_tags<'t>(
    tags: impl IntoIterator<Item = &'t str>,
) -> BTreeMap<String, String> {
    tags.into_iter()
        .filter(|tag| {
            [
                "block-",
                "requires-",
                "no-",
                "supports-",
                "disable-",
                "cpu:",
                "resources:",
            ]
            .iter()
            .any(|prefix| tag.starts_with(prefix))
                || matches!(*tag, "local" | "worker-key-mnemonic")
        })
        .map(|tag| (tag.to_owned(), String::new()))
        .collect()
}

/// Where a configured target's actions run and write.
pub(crate) struct ActionOwner<'o> {
    pub(crate) label: &'o CanonicalLabel<'o>,
    /// Where the configuration's actions write files, such as `bazel-out/k8-fastbuild/bin`.
    pub(crate) bin_directory: &'o str,
    /// Whether the target builds a tool, in the execution configuration.
    pub(crate) for_tool: bool,
}

impl ActionOwner<'_> {
    /// `message`, followed by ` [for tool]` for tools, as Bazel's progress messages are.
    pub(crate) fn progress_message(&self, message: impl fmt::Display) -> String {
        if self.for_tool {
            format!("{message} [for tool]")
        } else {
            message.to_string()
        }
    }

    /// The actions that run `command` with Bash. A command too long for the shell's arguments
    /// runs from a script named after the owner with `script_suffix`, which an earlier action
    /// writes and the command reads.
    pub(crate) fn bash_actions(&self, command: BashCommand, script_suffix: &str) -> Vec<Action> {
        let BashCommand {
            mnemonic,
            progress_message,
            command,
            mut inputs,
            outputs,
            execution_info,
        } = command;
        let mut actions = Vec::with_capacity(2);
        let arguments = if command.encode_utf16().count() <= MAX_COMMAND_LENGTH {
            vec![SHELL.to_owned(), "-c".to_owned(), command]
        } else {
            let script = Artifact::new(
                self.bin_directory,
                &PackageId::of_label(self.label),
                &format!("{}{script_suffix}", self.label.name()),
            );
            let arguments = vec![SHELL.to_owned(), script.exec_path().to_owned()];
            actions.push(Action {
                mnemonic: "FileWrite",
                progress_message: self.progress_message(format_args!(
                    "Writing script {}",
                    script.root_relative_path()
                )),
                inputs: Vec::new(),
                outputs: vec![script.clone()],
                kind: ActionKind::FileWrite {
                    contents: format!("#!/bin/bash\n{command}"),
                    executable: true,
                },
            });
            inputs.push(script);
            arguments
        };
        actions.push(Action {
            mnemonic,
            progress_message,
            inputs,
            outputs,
            kind: ActionKind::Spawn {
                arguments,
                environment: DEFAULT_ENVIRONMENT,
                execution_info,
            },
        });
        actions
    }
}

/// A command for Bash to run, and what it reads and writes.
pub(crate) struct BashCommand {
    /// The kind of action, such as `Genrule`.
    pub(crate) mnemonic: &'static str,
    pub(crate) progress_message: String,
    pub(crate) command: String,
    pub(crate) inputs: Vec<Artifact>,
    pub(crate) outputs: Vec<Artifact>,
    pub(crate) execution_info: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The output path that `Workspace::output_path()` gives.
    const OUTPUT_PATH: &str = "bazel-out";

    #[test]
    fn artifacts_have_bazel_paths() {
        let main = CanonicalLabel::new(MAIN_REPO, "pkg/sub", "file.txt");
        let root = CanonicalLabel::new(MAIN_REPO, "", "file.txt");
        let external = CanonicalLabel::new(CanonicalRepo::new("ext+"), "pkg", "file.txt");
        let external_root = CanonicalLabel::new(CanonicalRepo::new("ext+"), "", "file.txt");

        let source = Artifact::source(&main);
        assert_eq!(source.exec_path(), "pkg/sub/file.txt");
        assert_eq!(source.root_relative_path(), "pkg/sub/file.txt");
        assert_eq!(source.runfiles_path(), "pkg/sub/file.txt");
        assert_eq!(source.rlocation_path(), "_main/pkg/sub/file.txt");
        assert_eq!(Artifact::source(&root).exec_path(), "file.txt");

        let source = Artifact::source(&external);
        assert_eq!(source.exec_path(), "external/ext+/pkg/file.txt");
        assert_eq!(source.runfiles_path(), "../ext+/pkg/file.txt");
        assert_eq!(source.rlocation_path(), "ext+/pkg/file.txt");
        let source = Artifact::source(&external_root);
        assert_eq!(source.exec_path(), "external/ext+/file.txt");
        assert_eq!(source.runfiles_path(), "../ext+/file.txt");

        let bin = bin_directory(OUTPUT_PATH, "k8-fastbuild");
        assert_eq!(bin, "bazel-out/k8-fastbuild/bin");
        let derived = Artifact::derived(&bin, &root);
        assert_eq!(derived.exec_path(), "bazel-out/k8-fastbuild/bin/file.txt");
        assert_eq!(derived.root_relative_path(), "file.txt");
        assert_eq!(derived.runfiles_path(), "file.txt");
        let derived = Artifact::derived(&bin_directory(OUTPUT_PATH, "k8-opt-exec"), &external);
        assert_eq!(
            derived.exec_path(),
            "bazel-out/k8-opt-exec/bin/external/ext+/pkg/file.txt"
        );
        assert_eq!(derived.root_relative_path(), "external/ext+/pkg/file.txt");
        assert_eq!(derived.runfiles_path(), "../ext+/pkg/file.txt");
        assert_eq!(derived.rlocation_path(), "ext+/pkg/file.txt");

        let [stable, volatile] = Artifact::workspace_status(OUTPUT_PATH);
        assert_eq!(stable.exec_path(), "bazel-out/stable-status.txt");
        assert_eq!(stable.root_relative_path(), "stable-status.txt");
        assert_eq!(volatile.exec_path(), "bazel-out/volatile-status.txt");
    }

    #[test]
    fn shell_escaping_quotes_unsafe_arguments() {
        assert_eq!(shell_escape(""), "''");
        assert_eq!(shell_escape("a/b.c@d%e-f_g+h:i,j"), "a/b.c@d%e-f_g+h:i,j");
        assert_eq!(shell_escape("a b"), "'a b'");
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
        assert_eq!(shell_escape("$HOME"), "'$HOME'");
    }

    #[test]
    fn execution_info_keeps_bazel_execution_tags() {
        let info = execution_info_from_tags([
            "manual",
            "no-remote",
            "requires-network",
            "cpu:2",
            "local",
            "custom",
            "block-network",
            "no-remote",
        ]);
        assert_eq!(
            info.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "block-network",
                "cpu:2",
                "local",
                "no-remote",
                "requires-network"
            ]
        );
        assert!(info.values().all(String::is_empty));
    }

    #[test]
    fn long_commands_run_from_a_script() {
        let label = CanonicalLabel::new(MAIN_REPO, "pkg", "gen");
        let bin = bin_directory(OUTPUT_PATH, "k8-opt-exec");
        let owner = ActionOwner {
            label: &label,
            bin_directory: &bin,
            for_tool: true,
        };
        let output = Artifact::derived(&bin, &label);
        let command = |length| BashCommand {
            mnemonic: "Genrule",
            progress_message: owner.progress_message("Executing genrule //pkg:gen"),
            command: "x".repeat(length),
            inputs: Vec::new(),
            outputs: vec![output.clone()],
            execution_info: BTreeMap::new(),
        };
        let actions = owner.bash_actions(command(MAX_COMMAND_LENGTH), ".genrule_script.sh");
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].progress_message,
            "Executing genrule //pkg:gen [for tool]"
        );
        assert_eq!(actions[0].arguments().unwrap()[..2], [SHELL, "-c"]);

        let actions = owner.bash_actions(command(MAX_COMMAND_LENGTH + 1), ".genrule_script.sh");
        let [script, run] = &actions[..] else {
            panic!("expected a script and a command: {actions:?}");
        };
        let script_path = "bazel-out/k8-opt-exec/bin/pkg/gen.genrule_script.sh";
        assert_eq!(script.mnemonic, "FileWrite");
        assert_eq!(
            script.progress_message,
            "Writing script pkg/gen.genrule_script.sh [for tool]"
        );
        assert_eq!(script.outputs[0].exec_path(), script_path);
        assert!(matches!(
            &script.kind,
            ActionKind::FileWrite { contents, executable: true }
                if contents.starts_with("#!/bin/bash\nxxx")
        ));
        assert_eq!(run.arguments().unwrap(), [SHELL, script_path]);
        assert_eq!(run.inputs[0].exec_path(), script_path);

        // Keys differ with whatever the action does, and are stable otherwise.
        assert_eq!(run.key("abc"), run.key("abc"));
        assert_ne!(run.key("abc"), run.key("abd"));
        assert_ne!(run.key("abc"), script.key("abc"));
        assert_eq!(run.key("abc").len(), 64);
    }
}
