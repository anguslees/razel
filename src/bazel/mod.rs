pub(crate) mod bazel_tools;
pub(crate) mod bzlmod;
pub(crate) mod config;
pub(crate) mod label;
pub(crate) mod package;
pub(crate) mod repo;
pub(crate) mod rule;
pub(crate) mod target;

/// The options of a command that change what the workspace is.
#[derive(Debug, Clone, Default)]
pub(crate) struct InvocationOptions {
    /// How to resolve the modules that the workspace depends on.
    pub modules: bzlmod::resolution::ResolutionOptions,
}

impl InvocationOptions {
    pub(crate) fn from_flags(cli: &crate::Cli) -> Self {
        Self {
            modules: bzlmod::resolution::ResolutionOptions {
                registries: cli.registry.clone(),
                ignore_dev_dependency: cli.ignore_dev_dependency,
                check_direct_dependencies: cli.check_direct_dependencies,
                check_bazel_compatibility: cli.check_bazel_compatibility,
                allow_yanked_versions: cli.allow_yanked_versions.clone(),
                // Like Bazel, the environment may also allow yanked versions.
                allow_yanked_versions_env: std::env::var("BZLMOD_ALLOW_YANKED_VERSIONS").ok(),
                module_overrides: cli.override_module.clone(),
            },
        }
    }
}
