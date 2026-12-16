use assert_cmd::Command;
use predicates::prelude::*;

fn razel_command() -> Command {
    let binary = std::fs::canonicalize(assert_cmd::cargo::cargo_bin!("razel"))
        .expect("razel binary should exist");
    Command::new(binary)
}

fn basic_command() -> Command {
    let mut command = razel_command();
    command.current_dir(format!("{}/examples/basic", env!("CARGO_MANIFEST_DIR")));
    command
}

fn inventory_command() -> Command {
    let mut command = razel_command();
    command.current_dir(format!(
        "{}/tests/fixtures/query_inventory",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

fn rule_types_command() -> Command {
    let mut command = razel_command();
    command.current_dir(format!(
        "{}/tests/fixtures/rule_types",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

fn native_rule_inputs_command() -> Command {
    let mut command = razel_command();
    command.current_dir(format!(
        "{}/tests/fixtures/native_rule_inputs",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

fn recursive_prefix_command() -> Command {
    let mut command = razel_command();
    command.current_dir(format!(
        "{}/tests/fixtures/recursive_prefix",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

fn fixture_command(name: &str) -> Command {
    let mut command = razel_command();
    command.current_dir(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

#[test]
fn query_basic_exact_targets() {
    basic_command()
        .arg("query")
        .arg(":hello_world")
        .assert()
        .success()
        .stdout("//:hello_world\n");

    basic_command()
        .arg("query")
        .arg("//nested:hello_world_nested")
        .assert()
        .success()
        .stdout("//nested:hello_world_nested\n");
}

#[test]
fn query_exact_patterns_must_name_existing_targets() {
    // Like Bazel, a missing target fails the query, whether alone, as an operand, or in a
    // binding nothing uses.
    for (expression, missing, package) in [
        ("//:not_exist", "//:not_exist", ""),
        ("//:all + //:not_exist", "//:not_exist", ""),
        ("//:all - //:not_exist", "//:not_exist", ""),
        (
            "//:all ^ //nested:not_exist",
            "//nested:not_exist",
            "nested",
        ),
        ("deps(//:not_exist)", "//:not_exist", ""),
        ("let unused = //:not_exist in //:all", "//:not_exist", ""),
        (
            "let x = //:all in let x = //:not_exist in $x",
            "//:not_exist",
            "",
        ),
    ] {
        let name = missing.rsplit_once(':').unwrap().1;
        // Bazel names the BUILD file by its absolute path. razel finds the workspace from its
        // working directory, whose path has symlinks resolved.
        let package_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/basic")
            .join(package);
        let build_file = std::fs::canonicalize(package_dir)
            .unwrap()
            .join("BUILD.bazel");
        let error = format!(
            "no such target '{missing}': target '{name}' not declared in package '{package}' \
             defined by {}",
            build_file.display()
        );
        basic_command()
            .args(["query", expression])
            .assert()
            .code(7)
            .stdout("")
            .stderr(predicate::str::contains(error.as_str()));
        // Streamed output may already include the results found before the error.
        basic_command()
            .args(["query", "--order_output=no", expression])
            .assert()
            .code(7)
            .stderr(predicate::str::contains(error.as_str()));
    }

    // Only exact patterns are checked: subtracting every target is not an error.
    basic_command()
        .args(["query", "//nested/... + //nested:all - //nested:*"])
        .assert()
        .success()
        .stdout("");
}

#[test]
fn query_basic_recursive_rules_remain_compatible() {
    basic_command()
        .arg("query")
        .arg("//...")
        .assert()
        .success()
        .stdout("//:hello_world\n//nested:hello_world_nested\n");
}

#[test]
fn query_label_kind_all_contains_rules_only() {
    inventory_command()
        .args(["query", "--output=label_kind", "//:all"])
        .assert()
        .success()
        .stdout(concat!(
            "filegroup rule //:condition\n",
            "genrule rule //:consume\n",
            "inventory_rule rule //:custom\n",
            "filegroup rule //:cycle_a\n",
            "filegroup rule //:cycle_b\n",
            "filegroup rule //:group\n",
        ));
}

#[test]
fn query_label_kind_all_targets_exposes_loaded_inventory() {
    inventory_command()
        .args(["query", "--output=label_kind", "//:*"])
        .assert()
        .success()
        .stdout(concat!(
            "source file //:BUILD.bazel\n",
            "filegroup rule //:condition\n",
            "genrule rule //:consume\n",
            "inventory_rule rule //:custom\n",
            "generated file //:custom.out\n",
            "filegroup rule //:cycle_a\n",
            "filegroup rule //:cycle_b\n",
            "source file //:exported.txt\n",
            "generated file //:final.out\n",
            "filegroup rule //:group\n",
            "source file //:missing_a.txt\n",
            "source file //:missing_b.txt\n",
            "source file //:missing_c.txt\n",
            "source file //:missing_default.txt\n",
            "source file //:private_tool\n",
            "source file //:scalar_condition\n",
        ));
}

#[test]
fn query_exact_source_and_generated_targets() {
    inventory_command()
        .args(["query", "--output=label_kind", "//:missing_a.txt"])
        .assert()
        .success()
        .stdout("source file //:missing_a.txt\n");

    inventory_command()
        .args(["query", "--output=label_kind", "//:custom.out"])
        .assert()
        .success()
        .stdout("generated file //:custom.out\n");
}

#[test]
fn query_recursive_membership_distinguishes_rules_and_all_targets() {
    inventory_command()
        .args(["query", "//..."])
        .assert()
        .success()
        .stdout(concat!(
            "//:condition\n",
            "//:consume\n",
            "//:custom\n",
            "//:cycle_a\n",
            "//:cycle_b\n",
            "//:group\n",
            "//nested:nested_group\n",
        ));

    inventory_command()
        .args(["query", "//...:*"])
        .assert()
        .success()
        .stdout(concat!(
            "//:BUILD.bazel\n",
            "//:condition\n",
            "//:consume\n",
            "//:custom\n",
            "//:custom.out\n",
            "//:cycle_a\n",
            "//:cycle_b\n",
            "//:exported.txt\n",
            "//:final.out\n",
            "//:group\n",
            "//:missing_a.txt\n",
            "//:missing_b.txt\n",
            "//:missing_c.txt\n",
            "//:missing_default.txt\n",
            "//:private_tool\n",
            "//:scalar_condition\n",
            "//nested:BUILD.bazel\n",
            "//nested:missing_nested.txt\n",
            "//nested:nested_group\n",
        ));
}

#[test]
fn query_all_targets_alias_matches_star() {
    let star = inventory_command()
        .args(["query", "//:*"])
        .output()
        .expect("query should execute");
    let alias = inventory_command()
        .args(["query", "//:all-targets"])
        .output()
        .expect("query should execute");
    assert!(star.status.success());
    assert!(alias.status.success());
    assert_eq!(star.stdout, alias.stdout);
}

#[test]
fn query_orders_results_by_label_unless_unordered() {
    inventory_command()
        .args(["query", "//:group + //:custom.out"])
        .assert()
        .success()
        .stdout("//:custom.out\n//:group\n");

    inventory_command()
        .args(["query", "--order_output=no", "//:group + //:custom.out"])
        .assert()
        .success()
        .stdout("//:group\n//:custom.out\n");

    // Both orders select the same targets.
    let lines = |args: &[&str]| {
        let output = inventory_command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    for expression in [
        "//:* - //:all",
        "//... ^ //:*",
        "//nested:* + //:all + //:group",
        "let targets = //...:* in $targets - //:* + $targets ^ //nested:all",
        "deps(//nested:nested_group) + //:group",
    ] {
        let sorted = lines(&["query", expression]);
        let mut unordered = lines(&["query", "--order_output=no", expression]);
        unordered.sort();
        // These labels sort like their strings, as all their packages are `` or `nested`.
        assert_eq!(sorted, unordered, "{expression}");
        assert!(!sorted.is_empty(), "{expression}");
    }
}

#[test]
fn query_dependency_orders_are_not_supported_yet() {
    for order in ["deps", "full"] {
        inventory_command()
            .args(["query", &format!("--order_output={order}"), "//:all"])
            .assert()
            .code(2)
            .stdout("")
            .stderr(predicate::str::contains(format!(
                "--order_output={order} is not supported yet"
            )));
    }
}

#[test]
fn query_union_deduplicates_targets() {
    inventory_command()
        .args(["query", "//:group + //:group"])
        .assert()
        .success()
        .stdout("//:group\n");
}

#[test]
fn query_loads_all_public_attribute_types() {
    rule_types_command()
        .args(["query", "--output=label_kind", "//:*"])
        .assert()
        .success()
        .stdout(concat!(
            "source file //:BUILD.bazel\n",
            "sample_binary rule //:binary\n",
            "source file //:missing_dep.txt\n",
            "source file //:missing_key_dep.txt\n",
            "source file //:missing_list_dep.txt\n",
            "source file //:missing_list_dict_dep.txt\n",
            "source file //:missing_string_keyed_dep.txt\n",
            "sample_test rule //:test\n",
            "all_types_rule rule //:typed\n",
            "generated file //:typed.out\n",
            "generated file //:typed_a.out\n",
            "generated file //:typed_b.out\n",
        ));
}

#[test]
fn query_discovers_sources_from_native_rule_attributes() {
    native_rule_inputs_command()
        .args(["query", "--output=label_kind", "//:*"])
        .assert()
        .success()
        .stdout(concat!(
            "source file //:BUILD.bazel\n",
            "cc_binary rule //:app\n",
            "source file //:app.data\n",
            "source file //:compiler.in\n",
            "source file //:filegroup.data\n",
            "source file //:filegroup.src\n",
            "filegroup rule //:files\n",
            "source file //:lib.cc\n",
            "source file //:lib.data\n",
            "source file //:lib.def\n",
            "source file //:lib.h\n",
            "source file //:lib.inc\n",
            "cc_library rule //:library\n",
            "source file //:linker.in\n",
            "source file //:linkstamp.cc\n",
            "source file //:main.cc\n",
            "source file //:module.cppm\n",
            "sh_binary rule //:script\n",
            "source file //:script.data\n",
            "source file //:script.sh\n",
        ));
}

#[test]
fn recursive_query_does_not_require_prefix_package() {
    recursive_prefix_command()
        .args(["query", "//foo/..."])
        .assert()
        .success()
        .stdout("//foo/bar:descendant\n");
}

#[test]
fn recursive_query_streams_results_before_a_late_package_error() {
    fixture_command("recursive_streaming")
        .args(["query", "//..."])
        .assert()
        .failure()
        .stdout("//a:early\n")
        .stderr(predicate::str::contains("missing.bzl"));
}

#[test]
fn deps_query_preserves_results_before_a_late_package_error() {
    fixture_command("recursive_streaming")
        .args(["query", "deps(//...)"])
        .assert()
        .failure()
        .stdout("//a:early\n")
        .stderr(predicate::str::contains("missing.bzl"));
}

#[test]
fn somepath_query_prints_a_shortest_path_in_dependency_order() {
    // Each expected output is Bazel 9.3.3's.
    let query = |args: &[&str]| fixture_command("somepath").arg("query").args(args).assert();

    // Like Bazel, a top-level somepath() prints its path from start to end, whatever the order.
    for order in ["--order_output=auto", "--order_output=no"] {
        query(&[order, "somepath(//:b, //:c)"])
            .success()
            .stdout("//:b\n//:d\n//:cycle\n//:c\n");
    }
    query(&["--output=label_kind", "somepath(//:b, //:e.txt)"])
        .success()
        .stdout(concat!(
            "filegroup rule //:b\n",
            "filegroup rule //:d\n",
            "filegroup rule //:cycle\n",
            "filegroup rule //:c\n",
            "source file //:e.txt\n",
        ));
    // Elsewhere, its results are in label order like any others'.
    query(&["somepath(//:b, //:c) + //:unrelated"])
        .success()
        .stdout("//:b\n//:c\n//:cycle\n//:d\n//:unrelated\n");
    query(&["let path = somepath(//:b, //:c) in $path"])
        .success()
        .stdout("//:b\n//:c\n//:cycle\n//:d\n");

    for (expression, path) in [
        ("somepath(//:a, //:d)", "//:a\n//:b\n//:d\n"),
        (
            "somepath(//:a + //:unrelated, //:d.txt)",
            "//:a\n//:b\n//:d\n//:d.txt\n",
        ),
        // Like upstream Bazel's test_query_sees_aspect_hints_deps_on_starlark_rule.
        ("somepath(//:foo, //:hint)", "//:foo\n//:bar\n//:hint\n"),
        // A start that is also an end is a path by itself.
        ("somepath(//:a, //:a)", "//:a\n"),
        ("somepath(somepath(//:b, //:c), //:d)", "//:d\n"),
        // With no path, the result is empty.
        ("somepath(//:d, //:a)", ""),
        ("somepath(//:a, //:unrelated)", ""),
    ] {
        query(&[expression]).success().stdout(path);
    }
}

#[test]
fn somepath_query_fails_for_errors_it_reaches() {
    let query = |expression: &str| {
        fixture_command("somepath")
            .args(["query", expression])
            .assert()
    };
    for expression in [
        "somepath(//:a, //:missing)",
        "somepath(//:missing, //:a)",
        "somepath(//:a, //:missing + //:a)",
        "somepath(//:missing + //:a, //:a)",
    ] {
        query(expression)
            .code(7)
            .stdout("")
            .stderr(predicate::str::contains(
                "no such target '//:missing': target 'missing' not declared in package ''",
            ));
    }
    // Without a path, the search reaches every dependency.
    query("somepath(//:partly_broken, //:unrelated)")
        .code(7)
        .stdout("")
        .stderr(predicate::str::contains("Package 'missing' not found"));
    for expression in ["somepath(//:a)", "somepath(//:a, //:b, //:c)"] {
        query(expression)
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("somepath() expects two arguments"));
    }
}

#[test]
fn somepath_query_succeeds_before_errors_it_does_not_reach() {
    // Bazel evaluates both arguments and loads the whole closure first, so it fails all of these.
    for (expression, path) in [
        ("somepath(//:a + //:missing, //:a)", "//:a\n"),
        ("somepath(//:a, //:a + //:missing)", "//:a\n"),
        ("somepath(//:missing, //:a - //:a)", ""),
        (
            "somepath(//:partly_broken, //:d)",
            "//:partly_broken\n//:d\n",
        ),
    ] {
        fixture_command("somepath")
            .args(["query", expression])
            .assert()
            .success()
            .stdout(path);
    }
}

#[test]
fn invalid_rule_definitions_and_missing_mandatory_attrs_fail_loading() {
    fixture_command("invalid_noncallable")
        .args(["query", "//:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not callable"));

    fixture_command("invalid_mandatory")
        .args(["query", "//:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "missing mandatory attribute `required`",
        ));

    fixture_command("invalid_output_select")
        .args(["query", "//:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "attribute `out` is not configurable",
        ));

    fixture_command("recursive_missing_load")
        .args(["query", "//..."])
        .assert()
        .failure()
        .stderr(predicate::str::contains("missing.bzl"));

    fixture_command("invalid_defaults")
        .args(["query", "//:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "non-default `provides` is not supported",
        ));

    fixture_command("invalid_test_name")
        .args(["query", "//:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "test rule `bad_name` must have a name ending in `_test`",
        ));

    fixture_command("invalid_allow_empty")
        .args(["query", "//:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "attribute default may not be empty",
        ));
}

#[test]
fn label_values_keep_defining_module_context_while_strings_use_build_context() {
    fixture_command("label_context")
        .args(["query", "--output=label_kind", "//:*"])
        .assert()
        .success()
        .stdout(concat!(
            "source file //:BUILD.bazel\n",
            "context_rule rule //:direct\n",
            "source file //:from_build.txt\n",
            "context_rule rule //:macro\n",
        ));
}

#[test]
fn bazel_tools_is_visible_without_a_dependency() {
    // The fixture loads a .bzl file from @bazel_tools, which names a target.
    fixture_command("bazel_tools")
        .args(["query", "deps(//:all)"])
        .assert()
        .success()
        .stdout(concat!(
            "//:debian.txt\n",
            "//:default.txt\n",
            "//:from_bazel_tools\n",
            "//:selected\n",
            "@@bazel_tools//src/conditions:debian_build\n",
        ));
}

#[test]
fn bazel_tools_packages_load_from_razel() {
    fixture_command("bazel_tools")
        .args([
            "query",
            "--output=label_kind",
            "@bazel_tools//tools/bash/runfiles:all + @bazel_tools//src/conditions:debian_build",
        ])
        .assert()
        .success()
        .stdout(concat!(
            "config_setting rule @@bazel_tools//src/conditions:debian_build\n",
            "alias rule @@bazel_tools//tools/bash/runfiles:runfiles\n",
        ));

    // Packages of @bazel_tools are found under a directory, like those of any repository.
    fixture_command("bazel_tools")
        .args(["query", "@bazel_tools//tools/bash/..."])
        .assert()
        .success()
        .stdout("@@bazel_tools//tools/bash/runfiles:runfiles\n");

    fixture_command("bazel_tools")
        .args(["query", "@bazel_tools//tools/missing:all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Package 'tools/missing' not found",
        ));
}
