use crate::bazel::label::CanonicalRepo;
use crate::bazel::package::{BoxFileStore, File, FileStore};
use crate::starlark::globals::module::{ModuleBuilder, ModuleExtra, RepoExtra};
use allocative::Allocative;
use starlark::environment::Module as StarlarkModule;
use starlark::{
    collections::SmallMap,
    environment::{Globals, GlobalsBuilder},
    eval::Evaluator,
    syntax::{AstModule, Dialect},
};
use std::{path::Path, sync::LazyLock};
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, Allocative)]
pub struct BazelDep {
    pub name: String,
    pub version: String,
    pub repo_name: String,
    pub dev_dependency: bool,
}

/// Modules whose repos keep the module name as their canonical name, as in Bazel's
/// `ModuleKey.WELL_KNOWN_MODULES`.
const WELL_KNOWN_MODULES: [&str; 2] = ["bazel_tools", "platforms"];

/// The canonical name of the repo of a module, as in Bazel's `ModuleKey.getCanonicalRepoName()`.
///
/// It is `name+` when the dependency graph has a single version of the module, so that updating
/// the module does not rename its repo. When `multiple_version_override` keeps several versions,
/// give `version` to name the repo of each, `name+version`. Well-known modules keep their name.
pub(crate) fn canonical_repo_name(name: &str, version: Option<&str>) -> CanonicalRepo<'static> {
    if WELL_KNOWN_MODULES.contains(&name) {
        CanonicalRepo::new(name.to_owned())
    } else {
        CanonicalRepo::new(format!("{name}+{}", version.unwrap_or_default()))
    }
}

/// MODULE.bazel file
///
/// A Bazel project that can have multiple versions, each of which can have dependencies on other modules.
///
/// In a local Bazel workspace, a module is represented by a `Repository`.
///
/// See https://bazel.build/external/module
#[derive(Debug, Clone)]
pub struct Module {
    #[allow(dead_code)]
    pub name: String,
    #[allow(dead_code)]
    pub version: String,
    pub repo_name: String,
    pub bazel_deps: Vec<BazelDep>,
    #[allow(dead_code)]
    pub archive_overrides: Vec<String>,
    #[allow(dead_code)]
    pub local_path_overrides: Vec<String>,
    #[allow(dead_code)]
    pub git_overrides: Vec<String>,
    #[allow(dead_code)]
    pub use_extensions: Vec<String>,
}

impl<'a> TryFrom<ModuleBuilder<'a>> for Module {
    type Error = anyhow::Error;

    fn try_from(value: ModuleBuilder<'a>) -> Result<Self, Self::Error> {
        let name = value
            .name
            .ok_or_else(|| anyhow::anyhow!("Module name is required"))?;
        let repo_name = value.repo_name.unwrap_or_else(|| name.clone());
        let version = value
            .version
            .ok_or_else(|| anyhow::anyhow!("Module version is required"))?;

        Ok(Self {
            name,
            version,
            repo_name,
            bazel_deps: value.bazel_deps,
            archive_overrides: value.archive_overrides,
            local_path_overrides: value.local_path_overrides,
            git_overrides: value.git_overrides,
            use_extensions: value.use_extensions,
        })
    }
}

const DIALECT_MODULE: Dialect = Dialect {
    enable_load: false,
    ..Dialect::Standard
};

static MODULE_GLOBALS: LazyLock<Globals> = LazyLock::new(|| {
    GlobalsBuilder::standard()
        .with(crate::starlark::globals::module::module_bazel)
        .build()
});

pub(crate) async fn eval_module(
    files: &BoxFileStore<'static>,
    path: &str,
    is_root: bool,
    ignore_dev_dependency: bool,
) -> anyhow::Result<Module> {
    let mut builder = eval_module_include(files, path, is_root, ignore_dev_dependency).await?;

    // TODO: parallelise parsing of includes.

    let mut includes = builder.includes.clone();
    while let Some(include) = includes.pop() {
        // Handle include path relative to the current file's directory.
        // Since path is relative to repo root, we need to join them.
        let current_dir = Path::new(path).parent().unwrap_or(Path::new(""));
        let sub_path_buf = current_dir.join(&include);
        let sub_path = sub_path_buf.to_str().ok_or_else(|| {
            anyhow::anyhow!("Invalid unicode in include path: {:?}", sub_path_buf)
        })?;

        let sub_builder =
            eval_module_include(files, sub_path, is_root, ignore_dev_dependency).await?;
        includes.extend(sub_builder.includes.clone());
        builder.merge(sub_builder);
    }

    Module::try_from(builder)
}

// TODO: move ModuleExtra to the scope-limited (and sync) eval_module() call below,
// and change this into eval_module() -> Result<ModuleBuilder>.
// The includes loop then becomes ModuleBuilder.merge_into() or similar.
async fn eval_module_include(
    files: &BoxFileStore<'static>,
    path: &str,
    is_root: bool,
    ignore_dev_dependency: bool,
) -> anyhow::Result<ModuleBuilder<'static>> {
    let files_owned = files.clone();

    let bzl_module = if is_root {
        ModuleExtra::new_root(files_owned)
    } else {
        ModuleExtra::new(files_owned)
    }
    .with_ignore_dev_dependency(ignore_dev_dependency);

    // Fetch file contents
    let file = files.read_file(path).await?;
    let mut content = String::new();
    (*file).open().await?.read_to_string(&mut content).await?;

    let ast: AstModule =
        AstModule::parse(path, content, &DIALECT_MODULE).map_err(|e| e.into_anyhow())?;

    StarlarkModule::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&bzl_module);
        eval.eval_module(ast, &MODULE_GLOBALS)?;
        Ok::<_, starlark::Error>(())
    })
    .map_err(|e| e.into_anyhow())?;

    Ok(bzl_module.into_inner())
}

/// REPO.bazel
///
/// The `REPO.bazel` file is used to mark the topmost boundary of the directory tree that constitutes a repo. It doesn't need to contain anything to serve as a repo boundary file; however, it can also be used to specify some common attributes for all build targets inside the repo.
///
/// See https://bazel.build/rules/lib/globals/repo
#[allow(dead_code)]
pub struct Repo {
    /// The list of directories to ignore in this repository.
    ignore_directories: Vec<String>,

    /// Declares metadata that applies to every rule in the repository. It must be called at most once per `REPO.bazel` file. If called, it must be the first call in the `REPO.bazel` file.
    // TODO: this type is incorrect.  Needs to be **kwargs (string->any), or explicitly enumerate the args.
    repo: SmallMap<String, String>,
}

#[allow(dead_code)]
static REPO_GLOBALS: LazyLock<Globals> = LazyLock::new(|| {
    GlobalsBuilder::standard()
        .with(crate::starlark::globals::module::repo_bazel)
        .build()
});

#[allow(dead_code)]
pub(crate) async fn eval_repo(path: &Path) -> anyhow::Result<Module> {
    let repo_bazel = RepoExtra::new();

    // TODO: update this to use FileStore if needed, or keeping Path is fine for now if it's separate
    let ast: AstModule =
        AstModule::parse_file(path, &DIALECT_MODULE).map_err(|e| e.into_anyhow())?;

    StarlarkModule::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&repo_bazel);
        eval.eval_module(ast, &REPO_GLOBALS)?;
        Ok::<_, starlark::Error>(())
    })
    .map_err(|e| e.into_anyhow())?;

    todo!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bazel::package::{DynFileStore, TypeErasingFileStore};
    use crate::bazel::repo::InMemoryFileStore;
    use std::collections::HashMap;

    fn module_files() -> BoxFileStore<'static> {
        let files = HashMap::from([
            (
                "MODULE.bazel".to_owned(),
                br#"
module(name = "root", version = "1.0")
bazel_dep(name = "normal", version = "1.0")
include("fragment.MODULE.bazel")
"#
                .to_vec(),
            ),
            (
                "fragment.MODULE.bazel".to_owned(),
                br#"bazel_dep(name = "dev", version = "1.0", dev_dependency = True)"#.to_vec(),
            ),
        ]);
        std::sync::Arc::from(DynFileStore::new_box(Box::new(TypeErasingFileStore(
            InMemoryFileStore::new(files),
        ))))
    }

    #[test]
    fn module_repos_are_named_like_bazel() {
        assert_eq!(
            canonical_repo_name("rules_cc", None),
            CanonicalRepo::new("rules_cc+")
        );
        assert_eq!(
            canonical_repo_name("rules_cc", Some("0.2.17")),
            CanonicalRepo::new("rules_cc+0.2.17")
        );
        for version in [None, Some("1.0.0")] {
            assert_eq!(
                canonical_repo_name("bazel_tools", version),
                crate::bazel::label::BAZEL_TOOLS_REPO
            );
            assert_eq!(
                canonical_repo_name("platforms", version),
                CanonicalRepo::new("platforms")
            );
        }
    }

    #[tokio::test]
    async fn dev_dependencies_are_root_only_and_respect_ignore_flag() {
        let files = module_files();
        let root = eval_module(&files, "MODULE.bazel", true, false)
            .await
            .unwrap();
        assert_eq!(
            root.bazel_deps
                .iter()
                .map(|dependency| dependency.name.as_str())
                .collect::<Vec<_>>(),
            ["normal", "dev"]
        );

        let ignored = eval_module(&files, "MODULE.bazel", true, true)
            .await
            .unwrap();
        assert_eq!(
            ignored
                .bazel_deps
                .iter()
                .map(|dependency| dependency.name.as_str())
                .collect::<Vec<_>>(),
            ["normal"]
        );

        for ignore in [false, true] {
            let non_root = eval_module(&files, "MODULE.bazel", false, ignore)
                .await
                .unwrap();
            assert_eq!(
                non_root
                    .bazel_deps
                    .iter()
                    .map(|dependency| dependency.name.as_str())
                    .collect::<Vec<_>>(),
                ["normal"]
            );
        }
    }
}
