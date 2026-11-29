"""Runs upstream Bazel's integration tests against razel.

upstream_tests.bzl lists the upstream tests and the upstream files they depend
on. generate.py creates it from upstream BUILD files.
"""

load("@rules_shell//shell:sh_test.bzl", "sh_test")
load(":upstream_tests.bzl", "UPSTREAM_GROUPS", "UPSTREAM_TESTS")

# Upstream //src/test/X is mirrored as //tests/bazel_upstream/X.
_UPSTREAM_PREFIX = "src/test/"
_MIRROR_PREFIX = "tests/bazel_upstream/"

# Where upstream tests find //src:bazel and its variants.
_BAZEL_BINARIES = ["src/bazel", "src/bazel_jdk_minimal", "src/bazel_nojdk"]

def _label(path, repo = "@io_bazel"):
    """Converts a manifest entry, an @io_bazel path or a label, to a label."""
    return path if path.startswith("@") else repo + "//:" + path

def _bazel_binary_impl(ctx):
    ctx.actions.symlink(
        output = ctx.outputs.out,
        target_file = ctx.executable.binary,
        is_executable = True,
    )
    runfiles = ctx.runfiles([ctx.outputs.out])
    runfiles = runfiles.merge(ctx.attr.binary[DefaultInfo].default_runfiles)
    return [DefaultInfo(files = depset([ctx.outputs.out]), runfiles = runfiles)]

_bazel_binary = rule(
    implementation = _bazel_binary_impl,
    doc = "Puts the binary under test where upstream tests expect Bazel.",
    attrs = {
        "binary": attr.label(
            default = Label("//tests/bazel_upstream:bazel"),
            executable = True,
            cfg = "target",
        ),
        "out": attr.output(mandatory = True),
    },
)

def _restored_file_impl(ctx):
    ctx.actions.symlink(output = ctx.outputs.out, target_file = ctx.file.src)
    return [DefaultInfo(files = depset([ctx.outputs.out]))]

# One output per target: Bazel can confuse the outputs of a single target
# when one output path ends with another, e.g. tools/BUILD and src/main/tools/BUILD.
_restored_file = rule(
    implementation = _restored_file_impl,
    doc = "Restores a renamed file.",
    attrs = {
        "out": attr.output(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
    },
)

# buildifier: disable=unnamed-macro
def upstream_overlay():
    """Defines the targets of @io_bazel, the upstream Bazel source tree.

    Upstream label //pkg:name is available as @io_bazel//:pkg/name, for source
    files, upstream filegroups and sh_libraries, and the binaries under test.
    """
    for path in _BAZEL_BINARIES:
        _bazel_binary(name = path + "_under_test", out = path)

    renamed = native.glob(["**/BUILD.upstream", "**/BUILD.bazel.upstream"])
    restored = [path.removesuffix(".upstream") for path in renamed]
    for src, out in zip(renamed, restored):
        _restored_file(name = out + "_restored", src = src, out = out)

    for name, group in UPSTREAM_GROUPS.items():
        native.filegroup(
            name = name,
            srcs = [_label(path, repo = "") for path in group.get("srcs", [])],
        )

    # Source files that mirrored tests use directly.
    generated = {path: None for path in _BAZEL_BINARIES + restored}
    native.exports_files(sorted({
        path: None
        for tests in UPSTREAM_TESTS.values()
        for test in tests
        for path in [test["src"]] + test.get("data", [])
        if not path.startswith("@") and path not in UPSTREAM_GROUPS and path not in generated
    }))

def upstream_tests(name):
    """Mirrors the upstream test package that corresponds to this package.

    Args:
      name: Name of the test suite with the package's tests.
    """
    package = _UPSTREAM_PREFIX + native.package_name().removeprefix(_MIRROR_PREFIX)
    suite = []
    for test in UPSTREAM_TESTS[package]:
        tags = list(test.get("tags", []))
        if "manual" not in tags:
            suite.append(test["name"])

        # Keep upstream tests out of //... since most of them fail for now.
        tags.append("manual")
        if test.get("missing"):
            tags.append("bazel_upstream_incomplete")

        script = _label(test["src"])
        sh_test(
            name = test["name"],
            # Upstream scripts find their helpers relative to their own
            # path, so run them from @io_bazel rather than from here.
            srcs = [Label(":launcher.sh")],
            args = ["$(rlocationpath %s)" % script] + test.get("args", []),
            data = [script] + [_label(path) for path in test.get("data", [])],
            env = test.get("env"),
            # Upstream runs its tests with --test_env=PATH.
            env_inherit = ["PATH"],
            flaky = test.get("flaky"),
            local = test.get("local"),
            shard_count = test.get("shard_count"),
            size = test.get("size"),
            tags = tags,
            target_compatible_with = test.get("target_compatible_with"),
            timeout = test.get("timeout"),
        )

    native.test_suite(
        name = name,
        tests = suite,
        tags = ["manual"],
        # For upstream_test_suite.
        visibility = [Label(":__pkg__")],
    )

def upstream_test_suite(name):
    """Defines a test suite with all mirrored upstream tests."""
    native.test_suite(
        name = name,
        tests = [
            "//" + _MIRROR_PREFIX + package.removeprefix(_UPSTREAM_PREFIX)
            for package in UPSTREAM_TESTS
        ],
        tags = ["manual"],
    )
