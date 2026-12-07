def _implementation(ctx):
    fail("loading queries must not invoke rule implementations")

custom_rule = rule(
    implementation = _implementation,
    attrs = {
        "deps": attr.label_list(),
    },
)
