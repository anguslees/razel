use assert_cmd::Command;

fn command() -> Command {
    let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel"))
        .expect("razel binary should exist");
    let mut command = Command::new(binary);
    command.current_dir(format!(
        "{}/tests/fixtures/actions",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

/// Runs `aquery` for a fixed CPU, so that output directories don't depend on the host.
fn aquery(args: &[&str]) -> std::process::Output {
    static COMMAND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = COMMAND_LOCK.lock().unwrap();
    command()
        .args(["aquery", "--cpu=k8", "--host_cpu=k8"])
        .args(args)
        .output()
        .expect("razel should execute")
}

fn stdout(output: &std::process::Output) -> &str {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &std::process::Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

/// The first line of each action in text output.
fn actions(output: &std::process::Output) -> Vec<&str> {
    stdout(output)
        .lines()
        .filter(|line| line.starts_with("action '"))
        .collect()
}

/// The value of the lines starting with `field` in text output, one for each action.
fn fields<'o>(output: &'o std::process::Output, field: &str) -> Vec<&'o str> {
    stdout(output)
        .lines()
        .filter_map(|line| line.strip_prefix(field))
        .collect()
}

const SETUP: &str = "source external/bazel_tools/tools/genrule/genrule-setup.sh; ";

#[test]
fn text_output_describes_genrule_actions_like_bazel() {
    let output = aquery(&["deps(//pkg)"]);
    let text = stdout(&output);
    let first = text.split("\n\n").next().unwrap();
    let key = first
        .lines()
        .find_map(|line| line.strip_prefix("  ActionKey: "))
        .unwrap();
    let checksum = first
        .lines()
        .find_map(|line| line.strip_prefix("# Configuration: "))
        .unwrap();
    assert_eq!(
        first,
        format!(
            "action 'Executing genrule @@//pkg'
  Mnemonic: Genrule
  Target: //pkg:pkg
  Configuration: k8-fastbuild
  Execution platform: @@platforms//host:host
  ActionKey: {key}
  Inputs: [bazel-out/k8-fastbuild/bin/sub/generated.txt, external/bazel_tools/tools/genrule/genrule-setup.sh]
  Outputs: [bazel-out/k8-fastbuild/bin/pkg/pkg.txt]
  Environment: [PATH=/bin:/usr/bin:/usr/local/bin]
  Command Line: (exec /bin/bash \\
    -c \\
    'source external/bazel_tools/tools/genrule/genrule-setup.sh; cp bazel-out/k8-fastbuild/bin/sub/generated.txt bazel-out/k8-fastbuild/bin/pkg/pkg.txt # bazel-out/k8-fastbuild/bin/pkg bazel-out/k8-fastbuild/bin/pkg bazel-out/k8-fastbuild/bin/sub/generated.txt')
# Configuration: {checksum}
# Execution platform: @@platforms//host:host"
        )
    );
    assert_eq!(key.len(), 64);

    // Like Bazel's, deps() yields targets breadth first, and tools build in the exec
    // configuration.
    assert_eq!(
        actions(&output),
        [
            "action 'Executing genrule @@//pkg'",
            "action 'Generating @@//:generate'",
            "action 'Executing genrule @@//:tool [for tool]'",
        ]
    );
    assert_eq!(
        fields(&output, "  Configuration: "),
        ["k8-fastbuild", "k8-fastbuild", "k8-opt-exec"]
    );
    assert_eq!(
        fields(&output, "  Inputs: ")[1],
        "[a.txt, b.txt, bazel-out/k8-opt-exec/bin/tool.sh, c.txt, \
         external/bazel_tools/tools/genrule/genrule-setup.sh, sub/d.txt]"
    );
    assert_eq!(
        fields(&output, "  ExecutionInfo: "),
        ["{cpu:2: '', local: '', no-remote: '', requires-network: ''}"]
    );
}

#[test]
fn genrule_commands_expand_make_variables_and_locations_like_bazel() {
    let output = aquery(&["--output=commands", "//:generate"]);
    assert_eq!(
        stdout(&output),
        format!(
            "/bin/bash -c '{SETUP}bazel-out/k8-opt-exec/bin/tool.sh c.txt b.txt a.txt sub/d.txt > \
             bazel-out/k8-fastbuild/bin/sub/generated.txt; echo bazel-out/k8-fastbuild/bin/sub \
             bazel-out/k8-fastbuild/bin ./a.txt ./b.txt ./c.txt sub/d.txt sub/d.txt ./tool.sh \
             _main/a.txt _main/b.txt _main/c.txt bazel-out/k8-fastbuild/bin \
             bazel-out/k8-fastbuild/bin fastbuild $HOME \"it'\\''s\"'\n"
        )
    );

    // `cmd_bash` takes precedence over `cmd`, and its select() follows the configuration.
    let output = aquery(&["--output=commands", "//:multiple"]);
    assert_eq!(
        stdout(&output),
        format!(
            "/bin/bash -c '{SETUP}touch bazel-out/k8-fastbuild/bin/one.txt \
             bazel-out/k8-fastbuild/bin/sub/two.txt # bazel-out/k8-fastbuild/bin \
             bazel-out/k8-fastbuild/bin/sub/generated.txt bazel-out/k8-fastbuild/bin/tool.sh'\n"
        )
    );
    let output = aquery(&[
        "--output=commands",
        "--define=style=fancy",
        "--define=STYLE=bold",
        "//:multiple",
    ]);
    assert_eq!(
        stdout(&output),
        format!(
            "/bin/bash -c '{SETUP}echo fancy bold > bazel-out/k8-fastbuild/bin/one.txt; touch \
             bazel-out/k8-fastbuild/bin/sub/two.txt'\n"
        )
    );

    // The compilation mode names the output directory too.
    let output = aquery(&["--output=commands", "-c", "opt", "//pkg"]);
    assert!(
        stdout(&output).contains("cp bazel-out/k8-opt/bin/sub/generated.txt "),
        "{}",
        stdout(&output)
    );
}

#[test]
fn long_commands_run_from_a_script_that_an_action_writes() {
    let output = aquery(&["--include_file_write_contents", "//:long"]);
    assert_eq!(
        actions(&output),
        [
            "action 'Writing script long.genrule_script.sh'",
            "action 'Executing genrule @@//:long'",
        ]
    );
    assert_eq!(fields(&output, "  Mnemonic: "), ["FileWrite", "Genrule"]);
    assert_eq!(fields(&output, "  IsExecutable: "), ["true"]);
    let contents = fields(&output, "  FileWriteContents: [")[0];
    // The base64 of "#!/bin/bash\nsource ".
    assert!(
        contents.starts_with("IyEvYmluL2Jhc2gKc291cmNl"),
        "{contents}"
    );
    assert_eq!(
        fields(&output, "  Inputs: "),
        [
            "[]",
            "[bazel-out/k8-fastbuild/bin/long.genrule_script.sh, \
             external/bazel_tools/tools/genrule/genrule-setup.sh]",
        ]
    );

    let output = aquery(&["--output=commands", "//:long"]);
    assert_eq!(
        stdout(&output),
        "/bin/bash bazel-out/k8-fastbuild/bin/long.genrule_script.sh\n"
    );
}

#[test]
fn options_leave_out_parts_of_the_text_output() {
    let output = aquery(&[
        "--include_commandline=false",
        "--noinclude_artifacts",
        "//:stamped",
    ]);
    let text = stdout(&output);
    for missing in ["Inputs:", "Outputs:", "Command Line:", "FileWriteContents:"] {
        assert!(!text.contains(missing), "{text}");
    }
    assert!(text.contains("  Environment: [PATH="), "{text}");

    // The last of an option and its negation wins.
    let output = aquery(&["--noinclude_artifacts", "--include_artifacts", "//:stamped"]);
    // Stamped actions read the workspace status.
    assert_eq!(
        fields(&output, "  Inputs: "),
        [
            "[bazel-out/stable-status.txt, bazel-out/volatile-status.txt, \
          external/bazel_tools/tools/genrule/genrule-setup.sh]"
        ]
    );
}

#[test]
fn summary_counts_matching_actions() {
    let output = aquery(&["--output=summary", "deps(//pkg) + //:long"]);
    assert_eq!(
        stdout(&output),
        "5 total actions.

Mnemonics:
  FileWrite: 1
  Genrule: 4

Configurations:
  k8-opt-exec: 1
  k8-fastbuild: 4

Execution Platforms:
  @@platforms//host:host: 5
"
    );

    let output = aquery(&["--output=summary", "mnemonic(Nothing, //:all)"]);
    assert_eq!(stdout(&output), "No actions matched.\n");
}

#[test]
fn filter_functions_select_actions_of_the_targets_they_wrap() {
    let matching = |query: &str| {
        let output = aquery(&["--include_commandline=false", query]);
        actions(&output)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // Patterns match whole paths and mnemonics.
    assert_eq!(
        matching("inputs('.*tool.sh', deps(//pkg))"),
        ["action 'Generating @@//:generate'"]
    );
    assert_eq!(
        matching("outputs('.*/tool.sh', deps(//pkg))"),
        ["action 'Executing genrule @@//:tool [for tool]'"]
    );
    assert_eq!(
        matching("mnemonic('File.*', //:all)"),
        ["action 'Writing script long.genrule_script.sh'"]
    );
    assert!(matching("mnemonic(File, //:all)").is_empty());
    // One file must match every pattern of a function, and actions every function.
    assert_eq!(
        matching("inputs('sub/.*', inputs('.*d.txt', //:generate))"),
        ["action 'Generating @@//:generate'"]
    );
    assert!(matching("inputs('a.txt', inputs('.*d.txt', //:generate))").is_empty());
    assert_eq!(
        matching("mnemonic(Genrule, outputs('.*long.txt', //:long))"),
        ["action 'Executing genrule @@//:long'"]
    );
    // Like Bazel's, filters off the outermost chain of functions pass their targets on.
    assert_eq!(
        matching("let x = inputs('.*a.txt', //:generate) in $x + //pkg"),
        [
            "action 'Generating @@//:generate'",
            "action 'Executing genrule @@//pkg'",
        ]
    );
}

#[test]
fn invalid_filters_fail_with_the_expression() {
    let output = aquery(&["deps(inputs('.*', //:tool))"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        stderr(&output),
        "Error: aquery filter functions (inputs, outputs, mnemonic) produce actions, and \
         therefore can't be the input of other function types: deps\n\
         deps(inputs('.*', //:tool))\n"
    );

    let output = aquery(&["inputs('(', //:tool)"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Error: Wrong query syntax: "),
        "{}",
        stderr(&output)
    );

    let output = aquery(&["inputs('.*')"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("must have exactly 2 arguments"),
        "{}",
        stderr(&output)
    );

    // A filter off the chain fails when it is evaluated.
    let output = aquery(&["//:tool + deps(inputs('(', //:tool))"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("Illegal 'inputs' pattern regexp '('"),
        "{}",
        stderr(&output)
    );

    // cquery's functions are not aquery's.
    let output = aquery(&["config(//:tool, target)"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("Function config is not supported by aquery"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn dependency_cycles_fail_analysis_without_recursing_forever() {
    // Like Bazel, a cycle fails the build. The universe traversal reports it too, but only after
    // it yields the genrule, whose analysis then meets the cycle first.
    for (target, cycle) in [
        ("//cycle:uses_groups", "@@//cycle:group_a"),
        ("//cycle:uses_aliases", "@@//cycle:alias_a"),
    ] {
        let output = aquery(&[target]);
        assert_eq!(output.status.code(), Some(1), "{target}");
        assert!(output.stdout.is_empty(), "{target}");
        assert_eq!(
            stderr(&output),
            format!("Error: configured dependency cycle detected at `{cycle}`\n"),
            "{target}"
        );
    }
}

#[test]
fn invalid_options_and_missing_targets_exit_like_bazel() {
    // Like Bazel, build options that make no configuration are an error on the command line.
    for platform in ["//:tool", "//:missing", "//missing:platform"] {
        let output = aquery(&[&format!("--platforms={platform}"), "//:generate"]);
        assert_eq!(output.status.code(), Some(2), "{platform}");
        assert!(output.stdout.is_empty(), "{platform}");
    }
    // A missing target fails analysis, so the build fails, whether evaluation or, with a target
    // platform, the check that named targets are compatible loads it first.
    for args in [
        &["//missing:target"][..],
        &["--platforms=//:red_platform", "//missing:target"],
        &[
            "--platforms=//:red_platform",
            "somepath(//:tool, //:tool + //missing:target)",
        ],
    ] {
        let output = aquery(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&output).contains("Package 'missing' not found"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn evaluation_stays_lazy_without_a_target_platform() {
    // Without a target platform, nothing checks the named targets before evaluation, so
    // somepath() finishes its path before reaching a pattern that would fail.
    let output = aquery(&[
        "--output=commands",
        "somepath(//:tool, //:tool + //missing:target)",
    ]);
    assert_eq!(
        stdout(&output),
        format!(
            "/bin/bash -c '{SETUP}echo '\\''echo tool'\\'' > bazel-out/k8-fastbuild/bin/tool.sh'\n"
        )
    );
}

#[test]
fn tool_aliases_name_the_tool_by_the_attribute_or_the_actual_target() {
    // Like Bazel, a tool reached through aliases is named by the label in `tools` and by the
    // target at the end of the chain, but not by an alias in the middle.
    for target in ["//alias:uses_outer", "//alias:uses_tool"] {
        let output = aquery(&["--output=commands", target]);
        assert!(
            stdout(&output).contains("; bazel-out/k8-opt-exec/bin/tool.sh > "),
            "{target}: {}",
            stdout(&output)
        );
    }
    let output = aquery(&["//alias:uses_inner"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "Error: in cmd attribute of genrule rule @@//alias:uses_inner: label '@@//alias:inner' in \
         $(location) expression is not a declared prerequisite of this rule\n"
    );
}

#[test]
fn analysis_errors_anywhere_in_the_universe_fail_the_query() {
    // Like Bazel, every compatible target that the patterns reach is analyzed, so an invalid one
    // fails the query even when none of its actions would be written: through a generated file,
    // a tool, a filter, or a set operation that removes it.
    for query in [
        "//bad:no_command.txt",
        "//bad:no_command except //bad:no_command",
        "mnemonic(Nothing, //bad:no_command)",
        "//bad:no_command.txt + //:tool",
        // As in cquery, results stream, so the valid target's actions may come first.
        "//bad:uses_no_command",
    ] {
        let output = aquery(&["--output=commands", query]);
        assert_eq!(output.status.code(), Some(1), "{query}");
        assert!(
            stderr(&output).starts_with(
                "Error: in cmd attribute of genrule rule @@//bad:no_command: missing value for \
                 `cmd` attribute"
            ),
            "{query}: {}",
            stderr(&output)
        );
    }

    // Like Bazel, analysis skips targets that are incompatible with the target platform.
    let output = aquery(&["--platforms=//:red_platform", "//incompatible:all"]);
    assert_eq!(stdout(&output), "");

    // Targets that razel can't analyze yet only fail the query when their actions are written.
    let output = aquery(&["//unsupported:empty except //unsupported:empty"]);
    assert_eq!(stdout(&output), "");
}

#[test]
fn genrule_errors_match_bazel() {
    for (target, error) in [
        (
            "//bad:no_source",
            "in cmd attribute of genrule rule @@//bad:no_source: variable '$<' : no input file",
        ),
        (
            "//bad:undeclared",
            "in cmd attribute of genrule rule @@//bad:undeclared: label '@@//:a.txt' in $(location) \
             expression is not a declared prerequisite of this rule",
        ),
        (
            "//bad:no_command",
            "in cmd attribute of genrule rule @@//bad:no_command: missing value for `cmd` \
             attribute, you can also set `cmd_ps` or `cmd_bat` on Windows and `cmd_bash` on \
             other platforms.",
        ),
        (
            "//unsupported:empty",
            "aquery does not support the actions of empty rules yet, such as \
             `@@//unsupported:empty`",
        ),
        (
            "//unsupported:uses_empty",
            "razel cannot tell the files of empty rules yet, such as `@@//unsupported:empty`",
        ),
    ] {
        let output = aquery(&[target]);
        assert_eq!(output.status.code(), Some(1), "{target}");
        assert_eq!(stderr(&output), format!("Error: {error}\n"), "{target}");
    }
}

#[test]
fn incompatible_targets_have_no_actions_unless_requested() {
    let platform = "--platforms=//:red_platform";
    let output = aquery(&[platform, "--output=commands", "//:all"]);
    let commands = stdout(&output);
    assert!(commands.contains("/bin/red.txt"), "{commands}");
    for skipped in ["/bin/blue.txt", "/bin/uses_blue.txt"] {
        assert!(!commands.contains(skipped), "{commands}");
    }

    // Like Bazel, an incompatible target that a pattern names fails the query, with the chain of
    // dependencies that makes it incompatible.
    for (query, chain) in [
        ("//:blue_only", vec!["@@//:blue_only"]),
        (
            "deps(//:uses_blue)",
            vec!["@@//:uses_blue", "@@//:blue_only"],
        ),
        ("//:blue.txt", vec!["@@//:blue.txt"]),
    ] {
        let output = aquery(&[platform, query]);
        assert_eq!(output.status.code(), Some(1), "{query}");
        assert!(output.stdout.is_empty(), "{query}");
        let stderr = stderr(&output);
        let lines = stderr.lines().collect::<Vec<_>>();
        assert_eq!(
            lines[0],
            format!(
                "Error: Target {} is incompatible and cannot be built, but was explicitly \
                 requested.",
                chain[0]
            )
        );
        assert_eq!(lines[1], "Dependency chain:");
        assert_eq!(lines.len(), chain.len() + 2, "{stderr}");
        for (line, label) in lines[2..].iter().zip(&chain) {
            assert!(line.starts_with(&format!("    {label} (")), "{stderr}");
        }
        assert!(
            lines.last().unwrap().ends_with(
                "   <-- target platform (@@//:red_platform) didn't satisfy constraint @@//:blue"
            ),
            "{stderr}"
        );
    }
}

#[test]
fn somepath_yields_the_actions_of_targets_on_the_path() {
    let matching = |query: &str| {
        let output = aquery(&["--include_commandline=false", query]);
        actions(&output)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // Like Bazel's, the actions of the path's targets, from its start. Source files have none.
    let path = [
        "action 'Executing genrule @@//pkg'",
        "action 'Generating @@//:generate'",
    ];
    assert_eq!(matching("somepath(//pkg, //:a.txt)"), path);
    // The path to a tool goes through the exec configuration.
    assert_eq!(
        matching("somepath(//:generate, //:tool)"),
        [
            "action 'Generating @@//:generate'",
            "action 'Executing genrule @@//:tool [for tool]'",
        ]
    );
    assert!(matching("somepath(//pkg, //:long)").is_empty());

    // Filters around somepath() filter its actions.
    assert_eq!(
        matching("mnemonic(Genrule, somepath(//pkg, //:a.txt))"),
        path
    );
    assert_eq!(
        matching("inputs('.*tool.sh', somepath(//pkg, //:a.txt))"),
        ["action 'Generating @@//:generate'"]
    );

    // Like Bazel's, only a filter in the first argument that is a function call is on the outermost
    // chain. A filter elsewhere passes its targets on, filtering nothing.
    for query in [
        "somepath(deps(//pkg, 0), inputs('.*', //:a.txt))",
        "somepath(deps(//pkg, 0), mnemonic(Nothing, //:a.txt))",
    ] {
        assert_eq!(matching(query), path, "{query}");
    }

    // As for any other function, a filter can't be one of its arguments.
    for query in [
        "somepath(inputs('.*', //pkg), //:a.txt)",
        "somepath(//pkg, inputs('.*', //:a.txt))",
    ] {
        let output = aquery(&[query]);
        assert_eq!(output.status.code(), Some(1), "{query}");
        assert_eq!(
            stderr(&output),
            format!(
                "Error: aquery filter functions (inputs, outputs, mnemonic) produce actions, and \
                 therefore can't be the input of other function types: somepath\n{query}\n"
            )
        );
    }
}
