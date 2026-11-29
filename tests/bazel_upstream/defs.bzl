"""Defines the parts of upstream Bazel that its integration tests need.

Each package of @io_bazel calls upstream_package(). upstream_tests.bzl
describes the upstream targets to define in each package, with their upstream
labels; generate.py creates it from upstream BUILD files.
"""

load("@rules_shell//shell:sh_test.bzl", "sh_test")
load(":upstream_tests.bzl", "UPSTREAM_PACKAGES")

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
    doc = "Replaces an upstream Bazel binary with the binary under test.",
    attrs = {
        "binary": attr.label(
            default = Label("//tests/bazel_upstream:bazel"),
            executable = True,
            cfg = "target",
        ),
        "out": attr.output(mandatory = True),
    },
)

# buildifier: disable=unnamed-macro
def upstream_package():
    """Defines the upstream targets of the current @io_bazel package."""
    package = UPSTREAM_PACKAGES.get(native.package_name(), {})

    for name, out in package.get("binaries", {}).items():
        _bazel_binary(name = name, out = out)

    for name, group in package.get("groups", {}).items():
        native.filegroup(name = name, srcs = group.get("srcs", []))

    if package.get("exports"):
        native.exports_files(package["exports"])

    for test in package.get("tests", []):
        tags = list(test.get("tags", []))
        if test.get("missing"):
            tags.append("bazel_upstream_incomplete")

        sh_test(
            name = test["name"],
            srcs = [test["src"]],
            args = test.get("args"),
            data = test.get("data"),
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
