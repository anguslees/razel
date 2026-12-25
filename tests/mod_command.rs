//! The `mod` command, on a workspace whose modules are in a registry on the local filesystem.

use assert_cmd::Command;
use assert_fs::TempDir;
use assert_fs::prelude::*;
use predicates::prelude::*;

const REGISTRY: &str = "--registry=file://%workspace%/registry";

/// A workspace with a registry of its own, so that the tests read nothing from the network:
///
/// ```text
/// root -> a@1.0 -> b@1.1
///      -> b@1.0 (selected: b@1.1)
/// ```
///
/// Every module also depends on `bazel_tools`, which razel has built in. The registry has the
/// modules that it depends on, each of which depends on nothing else.
fn workspace() -> TempDir {
    let temp = TempDir::new().unwrap();
    let file = |path: &str, content: &str| temp.child(path).write_str(content).unwrap();
    file(
        "MODULE.bazel",
        r#"module(name = "root", version = "0.1")
bazel_dep(name = "a", version = "1.0")
bazel_dep(name = "b", version = "1.0", repo_name = "my_b")
bazel_dep(name = "dev", version = "1.0", dev_dependency = True)
"#,
    );
    file(
        "registry/modules/a/1.0/MODULE.bazel",
        "module(name = \"a\", version = \"1.0\")\nbazel_dep(name = \"b\", version = \"1.1\")\n",
    );
    file(
        "registry/modules/a/1.0/source.json",
        r#"{"url": "https://example.com/a-1.0.tar.gz", "integrity": "sha256-a", "strip_prefix": "a-1.0"}"#,
    );
    for version in ["1.0", "1.1"] {
        file(
            &format!("registry/modules/b/{version}/MODULE.bazel"),
            &format!("module(name = \"b\", version = \"{version}\")\n"),
        );
    }
    file(
        "registry/modules/dev/1.0/MODULE.bazel",
        "module(name = \"dev\", version = \"1.0\")\n",
    );
    for (name, version) in bazel_tools_deps() {
        file(
            &format!("registry/modules/{name}/{version}/MODULE.bazel"),
            &format!("module(name = \"{name}\", version = \"{version}\")\n"),
        );
    }
    temp
}

/// The modules that razel's `bazel_tools` asks for, each as its name and its version, from the
/// `MODULE.bazel` file that razel embeds.
fn bazel_tools_deps() -> Vec<(String, String)> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/third_party/bazel_tools/embedded_tools/MODULE.bazel"
    );
    let module = std::fs::read_to_string(path).unwrap();
    let attribute = |line: &str, name: &str| {
        let (_, rest) = line.split_once(&format!("{name} = \""))?;
        Some(rest.split_once('"')?.0.to_owned())
    };
    let deps = module
        .lines()
        .filter(|line| line.starts_with("bazel_dep("))
        .map(|line| {
            let name = attribute(line, "name").expect(line);
            let version = attribute(line, "version").expect(line);
            (name, version)
        })
        .collect::<Vec<_>>();
    assert!(!deps.is_empty(), "{path} has no bazel_dep()");
    deps
}

/// The URL that `%workspace%` makes of [`REGISTRY`]: razel resolves the links in the path of
/// the workspace, and a temporary directory is behind one on macOS.
fn registry_url(workspace: &TempDir) -> String {
    let root = std::fs::canonicalize(workspace.path()).unwrap();
    format!("file://{}/registry", root.display())
}

fn razel_mod(workspace: &TempDir) -> Command {
    let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel"))
        .expect("razel binary should exist");
    let mut command = Command::new(binary);
    command
        .current_dir(workspace.path())
        .args(["mod", REGISTRY]);
    command
}

#[test]
fn graph_resolves_modules_from_a_registry() {
    let workspace = workspace();
    razel_mod(&workspace)
        .arg("graph")
        .assert()
        .success()
        .stdout(
            "<root> (root@0.1)\n\
             ├───a@1.0 \n\
             │   └───b@1.1 (*) \n\
             ├───b@1.1 \n\
             └───dev@1.0 \n\
             \n",
        )
        .stderr(predicate::str::contains(
            "WARNING: For repository 'my_b', the root module requires module version b@1.0, but \
             got b@1.1 in the resolved dependency graph.",
        ));

    razel_mod(&workspace)
        .args(["graph", "--verbose", "--include_unused"])
        .args(["--charset=ascii", "--check_direct_dependencies=off"])
        .assert()
        .success()
        .stdout(
            "<root> (root@0.1)\n\
             |___a@1.0 \n\
             |   |___b@1.1 (*) \n\
             |___b@1.0 (to 1.1, cause a@1.0)\n\
             |___b@1.1 (was 1.0, cause a@1.0)\n\
             |___dev@1.0 \n\
             \n",
        )
        .stderr(predicate::str::contains("WARNING").not());
}

#[test]
fn bazel_tools_is_the_module_that_razel_has_built_in() {
    let workspace = workspace();
    // No registry has `bazel_tools`. Like Bazel's, it has no version.
    assert!(!workspace.child("registry/modules/bazel_tools").exists());
    razel_mod(&workspace)
        .args(["graph", "--include_builtin", "--depth=1", "--charset=ascii"])
        .assert()
        .success()
        .stdout(
            "<root> (root@0.1)\n\
             |___a@1.0 \n\
             |___b@1.1 \n\
             |___bazel_tools@_ \n\
             |___dev@1.0 \n\
             \n",
        );

    // Every module depends on it, and it on the modules of its `MODULE.bazel` file.
    let output = razel_mod(&workspace)
        .args([
            "deps",
            "bazel_tools",
            "--include_builtin",
            "--charset=ascii",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let output = String::from_utf8(output).unwrap();
    assert!(
        output.starts_with("<root> (root@0.1)\n|___bazel_tools@_ \n"),
        "{output}"
    );
    let mut named_deps = 0;
    for (name, version) in bazel_tools_deps() {
        // A dependency without a repository name only sets the least version of a module that
        // something else depends on.
        let named = !["bazel_features", "rules_apple", "rules_swift", "abseil-cpp"]
            .contains(&name.as_str());
        let line = format!("    |___{name}@{version} \n");
        assert_eq!(output.contains(&line), named, "{name}: {output}");
        named_deps += usize::from(named);
    }
    // Each of them depends on `bazel_tools` in turn.
    let cycles = output.matches("|___bazel_tools@_ (cycle) \n").count();
    assert_eq!(cycles, named_deps, "{output}");

    razel_mod(&workspace)
        .args(["show_repo", "bazel_tools"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "## bazel_tools@_:\nBuiltin repo embedded in razel, from Bazel ",
        ));

    // The output of `bazel mod dump_repo_mapping bazel_tools` of Bazel 9.3.3, the Bazel that
    // razel's `@bazel_tools` is from: update it with `third_party/bazel_tools`.
    razel_mod(&workspace)
        .args(["dump_repo_mapping", "bazel_tools"])
        .assert()
        .success()
        .stdout(concat!(
            "{",
            r#""local_config_xcode":"bazel_tools+xcode_configure_extension+local_config_xcode","#,
            r#""local_jdk":"rules_java++toolchains+local_jdk","#,
            r#""remote_java_tools":"rules_java++toolchains+remote_java_tools","#,
            r#""remote_coverage_tools":"bazel_tools+remote_coverage_tools_extension+remote_coverage_tools","#,
            r#""buildozer_binary":"buildozer++buildozer_binary+buildozer_binary","#,
            r#""local_config_winsdk":"bazel_tools+winsdk_configure+local_config_winsdk","#,
            r#""bazel_tools":"bazel_tools","#,
            r#""rules_license":"rules_license+","#,
            r#""buildozer":"buildozer+","#,
            r#""platforms":"platforms","#,
            r#""zlib":"zlib+","#,
            r#""com_google_protobuf":"protobuf+","#,
            r#""rules_java":"rules_java+","#,
            r#""rules_cc":"rules_cc+","#,
            r#""rules_python":"rules_python+","#,
            r#""rules_shell":"rules_shell+","#,
            r#""apple_support":"apple_support+""#,
            "}\n",
        ));
}

#[test]
fn path_queries_end_on_modules_that_depend_on_each_other() {
    let workspace = workspace();
    let file = |path: &str, content: &str| workspace.child(path).write_str(content).unwrap();
    file(
        "MODULE.bazel",
        "module(name = \"root\", version = \"0.1\")\n\
         bazel_dep(name = \"p\", version = \"1.0\")\n\
         bazel_dep(name = \"q\", version = \"1.0\")\n",
    );
    for (name, dep) in [("p", "q"), ("q", "p")] {
        file(
            &format!("registry/modules/{name}/1.0/MODULE.bazel"),
            &format!(
                "module(name = \"{name}\", version = \"1.0\")\n\
                 bazel_dep(name = \"{dep}\", version = \"1.0\")\n"
            ),
        );
    }

    // Each of the two modules is a cycle only under itself.
    razel_mod(&workspace)
        .args(["all_paths", "p", "q"])
        .assert()
        .success()
        .stdout(
            "<root> (root@0.1)\n\
             ├───p@1.0 # \n\
             │   └───q@1.0 # \n\
             │       └───p@1.0 (cycle) \n\
             └───q@1.0 # \n\
             \u{20}   └───p@1.0 # \n\
             \u{20}       └───q@1.0 (cycle) \n\
             \n",
        );

    // Bazel 9.3.3 overflows its stack on these, as razel did. The second is in every
    // workspace: each module that the built-in module depends on depends on it in turn.
    for args in [
        &["all_paths", "p", "q"][..],
        &["all_paths", "bazel_tools", "platforms", "--include_builtin"],
        &["explain", "bazel_tools", "platforms", "--include_builtin"],
    ] {
        let output = razel_mod(&workspace)
            .args(args)
            .arg("--output=json")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.starts_with("{\n  \"key\": \"<root>\",\n")
                && output.ends_with("  \"cycles\": [],\n  \"root\": true\n}\n"),
            "{args:?}: {output}"
        );
        // A cycle is where a module is under itself, with nothing under it.
        assert!(output.contains("\"cycles\": [\n"), "{args:?}: {output}");
    }
}

#[test]
fn file_registry_urls_have_their_paths_escaped() {
    // The registry is in a directory with a space in its name, in a workspace with one.
    let temp = workspace();
    let workspace = temp.child("my ws");
    std::fs::create_dir(workspace.path()).unwrap();
    std::fs::rename(
        temp.child("MODULE.bazel").path(),
        workspace.child("MODULE.bazel").path(),
    )
    .unwrap();
    std::fs::rename(
        temp.child("registry").path(),
        workspace.child("my registry").path(),
    )
    .unwrap();
    let razel_mod = |registry: &str| {
        let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel")).unwrap();
        let mut command = Command::new(binary);
        command
            .current_dir(workspace.path())
            .args(["mod", &format!("--registry={registry}")]);
        command
    };

    let root = std::fs::canonicalize(workspace.path()).unwrap();
    let root = root.display().to_string();
    let encoded_root = root.replace(' ', "%20");
    for registry in [
        // Bazel rejects `%workspace%` in a workspace with such a path.
        "file://%workspace%/my%20registry".to_owned(),
        format!("file://{encoded_root}/my%20registry"),
    ] {
        razel_mod(&registry)
            .args(["graph", "--depth=1", "--check_direct_dependencies=off"])
            .assert()
            .success()
            .stdout("<root> (root@0.1)\n├───a@1.0 \n├───b@1.1 \n└───dev@1.0 \n\n");
        // The URL of a file of the registry keeps the escapes.
        razel_mod(&registry)
            .args(["show_repo", "a", "--check_direct_dependencies=off"])
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(
                "  remote_module_file_urls = \
                 [\"file://{encoded_root}/my%20registry/modules/a/1.0/MODULE.bazel\"],\n"
            )));
    }

    // Like in Bazel, a space is not a character of a URL.
    let registry = format!("file://{encoded_root}/my registry");
    razel_mod(&registry)
        .arg("graph")
        .assert()
        .code(37)
        .stdout("")
        .stderr(predicate::str::contains(format!(
            "Invalid registry URL: {registry}: Illegal character in path at index {}: {registry}",
            registry.find(' ').unwrap()
        )));
}

#[test]
fn ignore_dev_dependency_drops_the_root_modules_dev_dependencies() {
    let workspace = workspace();
    razel_mod(&workspace)
        .args(["graph", "--ignore_dev_dependency", "--depth=1"])
        .assert()
        .success()
        .stdout("<root> (root@0.1)\n├───a@1.0 \n└───b@1.1 \n\n");
}

#[test]
fn shows_repos_and_repo_mappings() {
    let workspace = workspace();
    let module_file = format!("{}/modules/a/1.0/MODULE.bazel", registry_url(&workspace));
    let output = razel_mod(&workspace)
        .args(["show_repo", "a"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let output = String::from_utf8(output).unwrap();
    assert!(
        output.starts_with(&format!(
            r#"## a@1.0:
load("@@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
http_archive(
  name = "a+",
  urls = ["https://example.com/a-1.0.tar.gz"],
  integrity = "sha256-a",
  strip_prefix = "a-1.0",
  remote_patches = {{}},
  remote_file_urls = {{}},
  remote_file_integrity = {{}},
  remote_module_file_urls = ["{module_file}"],
  remote_module_file_integrity = "sha256-"#
        )),
        "{output}"
    );
    assert!(
        output.ends_with("  remote_patch_strip = 0,\n)\n\n"),
        "{output}"
    );

    razel_mod(&workspace)
        .args(["dump_repo_mapping", "", "a+"])
        .assert()
        .success()
        .stdout(
            "{\"\":\"\",\"root\":\"\",\"a\":\"a+\",\"my_b\":\"b+\",\"dev\":\"dev+\",\
             \"bazel_tools\":\"bazel_tools\"}\n\
             {\"a\":\"a+\",\"b\":\"b+\",\"bazel_tools\":\"bazel_tools\"}\n",
        );
}

#[test]
fn exit_codes_are_bazels() {
    let workspace = workspace();
    // Like Bazel, a missing subcommand is not a command-line error.
    razel_mod(&workspace)
        .assert()
        .code(37)
        .stdout("")
        .stderr(predicate::str::contains("No subcommand specified"));
    razel_mod(&workspace)
        .arg("bogus")
        .assert()
        .code(37)
        .stderr(predicate::str::contains("Invalid subcommand"));
    razel_mod(&workspace)
        .args(["deps", "nonexistent"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicate::str::contains(
            "In module argument nonexistent: Module nonexistent does not exist in the dependency \
             graph. Type 'razel help mod' for syntax and help.",
        ));
    razel_mod(&workspace)
        .args(["graph", "--charset=latin1"])
        .assert()
        .code(2);
    razel_mod(&workspace)
        .arg("tidy")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "razel can't evaluate module extensions yet",
        ));
    razel_mod(&workspace)
        .arg("path")
        .assert()
        .success()
        .stdout("No target modules specified.\n");

    // A module that no registry has fails the resolution.
    workspace
        .child("MODULE.bazel")
        .write_str("bazel_dep(name = \"missing\", version = \"1.0\")\n")
        .unwrap();
    razel_mod(&workspace)
        .arg("graph")
        .assert()
        .code(37)
        .stdout("")
        .stderr(predicate::str::contains(format!(
            "in module dependency chain <root> -> missing@1.0: module missing@1.0 not found in \
             registries:\n* {}/modules/missing/1.0/MODULE.bazel: not found",
            registry_url(&workspace)
        )));

    workspace
        .child("MODULE.bazel")
        .write_str("def f():\n    pass\n")
        .unwrap();
    razel_mod(&workspace).arg("graph").assert().code(37).stderr(
        predicate::str::contains("syntax error in MODULE.bazel file for <root>").and(
            predicate::str::contains("functions may not be defined in MODULE.bazel files."),
        ),
    );
}

#[test]
fn mod_needs_a_workspace() {
    let temp = TempDir::new().unwrap();
    let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel")).unwrap();
    Command::new(binary)
        .current_dir(temp.path())
        .args(["mod", "graph"])
        .assert()
        .code(2);
}
