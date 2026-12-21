//! The result of resolving the modules of a workspace.

use super::module_file::{ExtensionUsage, ModuleFile, Override};
use super::registry::{Registry, RegistryModuleFile};
use super::{AttrValue, BAZEL_TOOLS, DepSpec, ModuleKey, RepoSpec, Version};
use crate::bazel::label::{ApparentRepo, CanonicalLabel, CanonicalRepo};
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use tokio::sync::OnceCell;

/// Where a module's `MODULE.bazel` file is from, which is where its repository is from.
#[derive(Clone, Debug)]
pub enum ModuleSource {
    /// The workspace.
    Root,
    Registry {
        registry: Arc<Registry>,
        module_file: RegistryModuleFile,
    },
    /// Razel itself, for `bazel_tools`, which Bazel has built in: razel embeds its files.
    Builtin,
    /// An override of the root module that isn't to a registry.
    Override(RepoSpec),
}

/// A module of the dependency graph, after the versions were selected.
#[derive(Debug)]
pub struct Module {
    pub key: ModuleKey,
    /// What the module's `MODULE.bazel` file declares. Its dependencies are the versions that
    /// the module asks for, not the ones that were selected.
    pub file: Arc<ModuleFile>,
    /// The modules that the module depends on, by the name that each one's repository has
    /// within the module.
    pub deps: IndexMap<String, ModuleKey>,
    pub source: ModuleSource,
    repo_spec: OnceCell<Option<RepoSpec>>,
}

impl Module {
    pub(crate) fn new(
        key: ModuleKey,
        file: Arc<ModuleFile>,
        deps: IndexMap<String, ModuleKey>,
        source: ModuleSource,
    ) -> Self {
        Self {
            key,
            file,
            deps,
            source,
            repo_spec: OnceCell::new(),
        }
    }
}

/// A module that was discovered, whether or not the selected versions depend on it. Bazel's
/// `mod` command shows these to explain the selection.
#[derive(Clone, Debug)]
pub struct DiscoveredModule {
    pub name: String,
    pub version: Version,
    /// The selected modules that the module depends on, by repository name.
    pub deps: IndexMap<String, ModuleKey>,
    /// The modules that the module's `MODULE.bazel` file asks for, by repository name.
    pub original_deps: IndexMap<String, ModuleKey>,
}

/// The module that a dependency is on, given the root module's name and overrides.
pub(crate) fn overridden_dep(
    dep: &DepSpec,
    root_name: &str,
    overrides: &IndexMap<String, Override>,
) -> ModuleKey {
    if !root_name.is_empty() && dep.name == root_name {
        return ModuleKey::ROOT;
    }
    let version = match overrides.get(&dep.name) {
        Some(Override::NonRegistry(_)) => Version::EMPTY,
        Some(Override::SingleVersion { version, .. }) if !version.is_empty() => version.clone(),
        // Like Bazel, the built-in module isn't from a registry, unless the root module says
        // otherwise.
        None if dep.name == BAZEL_TOOLS => Version::EMPTY,
        _ => dep.version.clone(),
    };
    ModuleKey::new(dep.name.clone(), version)
}

/// Identifies a module extension: the `.bzl` file that defines it, and its name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtensionId {
    pub bzl_file: CanonicalLabel<'static>,
    /// The name of the extension. For a repository rule that a module uses, it is the label of
    /// the rule's `.bzl` file as the module wrote it, a space, and the name of the rule.
    pub extension_name: String,
}

impl ExtensionId {
    /// The name that the names of the extension's repositories start with, before a number
    /// that tells it from other extensions of the same name.
    fn base_name(&self) -> String {
        let name = match self.extension_name.split_once(' ') {
            Some((_, rule)) => rule,
            None => &self.extension_name,
        };
        format!("{}+{name}", self.bzl_file.repo().as_str())
    }
}

impl fmt::Display for ExtensionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}%{}", self.bzl_file, self.extension_name)
    }
}

/// The canonical names of the repositories of modules and of module extensions.
#[derive(Debug, Default)]
pub(crate) struct RepoNames {
    modules: HashMap<ModuleKey, String>,
    /// The name that the names of each extension's repositories start with, in the order that
    /// modules first use the extensions.
    extensions: IndexMap<ExtensionId, String>,
    /// The extension of each usage of each module, in the order of the module's usages.
    usages: HashMap<ModuleKey, Vec<ExtensionId>>,
    /// The repositories that the root module puts in place of ones that extensions generate,
    /// by the name that the extension gives the repository.
    repo_overrides: HashMap<ExtensionId, HashMap<String, String>>,
}

impl RepoNames {
    /// Names the repositories of the modules `keys`, and of the extensions that `modules` use.
    /// `modules` are in the order of a breadth-first search from the root module.
    pub(crate) fn new<'a>(
        keys: impl IntoIterator<Item = &'a ModuleKey>,
        modules: impl IntoIterator<Item = &'a Module> + Clone,
    ) -> anyhow::Result<Self> {
        let keys = keys.into_iter().collect::<Vec<_>>();
        let mut versions = HashMap::<&str, usize>::new();
        for key in &keys {
            *versions.entry(&key.name).or_default() += 1;
        }
        let mut names = Self {
            // A repository has its module's version only to tell it from other versions.
            modules: keys
                .iter()
                .map(|key| {
                    (
                        (*key).clone(),
                        key.canonical_repo_name(versions[&*key.name] > 1),
                    )
                })
                .collect(),
            ..Self::default()
        };

        let mut taken = HashSet::new();
        for module in modules.clone() {
            let mapping = names.bazel_deps_mapping(module);
            let mut ids = Vec::new();
            for usage in &module.file.extension_usages {
                let id = extension_id(usage, &mapping)?;
                if !names.extensions.contains_key(&id) {
                    let base = id.base_name();
                    let unique = std::iter::once(base.clone())
                        .chain((2..).map(|attempt| format!("{base}{attempt}")))
                        .find(|candidate| !taken.contains(candidate))
                        .expect("an unused name");
                    taken.insert(unique.clone());
                    names.extensions.insert(id.clone(), unique);
                }
                ids.push(id);
            }
            names.usages.insert(module.key.clone(), ids);
        }

        // The root module names the replacements as it sees them, without the replacements.
        if let Some(root) = modules.into_iter().find(|module| module.key.is_root()) {
            let mapping = names.mapping(root);
            let ids = &names.usages[&root.key];
            let mut repo_overrides = HashMap::<ExtensionId, HashMap<String, String>>::new();
            for (usage, id) in root.file.extension_usages.iter().zip(ids) {
                for (overridden, repo_override) in &usage.repo_overrides {
                    if let Some(repo) = mapping.get(&repo_override.overriding_repo_name) {
                        repo_overrides
                            .entry(id.clone())
                            .or_default()
                            .insert(overridden.clone(), repo.clone());
                    }
                }
            }
            names.repo_overrides = repo_overrides;
        }
        Ok(names)
    }

    pub(crate) fn module_repo(&self, key: &ModuleKey) -> Option<&str> {
        self.modules.get(key).map(String::as_str)
    }

    pub(crate) fn extension_ids(&self, key: &ModuleKey) -> &[ExtensionId] {
        self.usages.get(key).map_or(&[], Vec::as_slice)
    }

    /// Whether `repo` is the canonical name of a repository of one of the extensions.
    fn is_extension_repo(&self, repo: &str) -> bool {
        self.extensions.values().any(|extension| {
            repo.strip_prefix(extension.as_str())
                .is_some_and(|rest| rest.starts_with('+'))
        })
    }

    /// The canonical names of the repositories of the module itself and of the modules that it
    /// depends on, by the names that they have within the module.
    fn bazel_deps_mapping(&self, module: &Module) -> IndexMap<String, String> {
        let mut mapping = IndexMap::new();
        let own = self.modules.get(&module.key).cloned().unwrap_or_default();
        if module.key.is_root() {
            mapping.insert(String::new(), String::new());
        }
        if !module.file.repo_name.is_empty() {
            mapping.insert(module.file.repo_name.clone(), own);
        }
        for (repo_name, dep) in &module.deps {
            if let Some(repo) = self.modules.get(dep) {
                mapping.insert(repo_name.clone(), repo.clone());
            }
        }
        mapping
    }

    /// The canonical names of the repositories that the module sees, by the names that they
    /// have within the module. Like Bazel, the repositories of extensions come first.
    pub(crate) fn mapping(&self, module: &Module) -> IndexMap<String, String> {
        let modules = self.bazel_deps_mapping(module);
        let mut mapping = IndexMap::new();
        let ids = self.extension_ids(&module.key);
        for (usage, id) in module.file.extension_usages.iter().zip(ids) {
            let overrides = self.repo_overrides.get(id);
            for (local, exported) in &usage.imports {
                // A module's name for a module wins. Evaluation rejects such clashes anyway.
                if modules.contains_key(local) {
                    continue;
                }
                let repo = overrides
                    .and_then(|overrides| overrides.get(exported))
                    .cloned()
                    .unwrap_or_else(|| format!("{}+{exported}", self.extensions[id]));
                mapping.insert(local.clone(), repo);
            }
        }
        mapping.extend(modules);
        mapping
    }
}

/// The extension that a module uses with `usage`. `mapping` is of the module and the modules
/// that it depends on, which are the repositories that the module has names for. A repository
/// that the module names by its canonical name needs no such name.
fn extension_id(
    usage: &ExtensionUsage,
    mapping: &IndexMap<String, String>,
) -> anyhow::Result<ExtensionId> {
    let canonical = |apparent: &ApparentRepo<'_>| {
        let repo = mapping.get(apparent.as_str())?;
        Some(CanonicalRepo::new(repo.clone()))
    };
    let bzl_file = usage
        .bzl_file
        .clone()
        .into_canonical(canonical)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid label for module extension found at {}: no repo visible as '{}' here",
                usage.location,
                usage.bzl_file.repo()
            )
        })?;
    Ok(ExtensionId {
        bzl_file,
        extension_name: usage.extension_name.clone(),
    })
}

/// The canonical names of the repositories that the root module sees, by the names that they
/// have within it, or `None` if the names depend on the versions that are selected.
///
/// The names are the same as [`ModuleGraph::repo_mapping`] gives for the root module, but
/// they take only the root module's `MODULE.bazel` file to know: the repository of a module
/// has the module's version only if several versions of the module are selected, which takes a
/// `multiple_version_override`.
pub(crate) fn root_repo_mapping(
    root: &Arc<ModuleFile>,
) -> anyhow::Result<Option<IndexMap<String, String>>> {
    let several_versions = |value: &Override| matches!(value, Override::MultipleVersion { .. });
    if root.overrides.values().any(several_versions) {
        return Ok(None);
    }
    let deps = root
        .deps
        .iter()
        .map(|(repo_name, dep)| {
            let key = overridden_dep(dep, &root.name, &root.overrides);
            // Whichever version is selected, its repository has the same name.
            (repo_name.clone(), ModuleKey::new(key.name, Version::EMPTY))
        })
        .collect::<IndexMap<_, _>>();
    let keys = deps
        .values()
        .cloned()
        .chain([ModuleKey::ROOT])
        .collect::<HashSet<_>>();
    let module = Module::new(ModuleKey::ROOT, root.clone(), deps, ModuleSource::Root);
    let names = RepoNames::new(&keys, [&module])?;
    Ok(Some(names.mapping(&module)))
}

/// The canonical names of the repositories of the module `key`, whose `MODULE.bazel` file
/// declares `module`, and of the modules that it depends on, by the names that they have within
/// the module. It is `None` if the names depend on the versions that are selected.
///
/// The names are the same as [`ModuleGraph::module_deps_mapping`] gives, but they take only the
/// `MODULE.bazel` files of the module and of the root module to know. The root module matters
/// in two ways: a dependency on a module of the root module's name is on the root module, and a
/// `multiple_version_override` puts the versions of a module in the names of its repositories.
///
/// The repositories that the module imports from module extensions aren't among them: unlike
/// the root module's, their names depend on the extensions that the modules before it use.
pub(crate) fn module_deps_mapping(
    root: &ModuleFile,
    key: &ModuleKey,
    module: &ModuleFile,
) -> Option<IndexMap<String, String>> {
    let several_versions = |value: &Override| matches!(value, Override::MultipleVersion { .. });
    if root.overrides.values().any(several_versions) {
        return None;
    }
    let mut mapping = IndexMap::new();
    if !module.repo_name.is_empty() {
        mapping.insert(module.repo_name.clone(), key.canonical_repo_name(false));
    }
    for (repo_name, dep) in &module.deps {
        // Whichever version is selected, its repository has the same name.
        let dep = overridden_dep(dep, &root.name, &root.overrides);
        mapping.insert(repo_name.clone(), dep.canonical_repo_name(false));
    }
    Some(mapping)
}

/// The modules that a workspace depends on, with the version of each that was selected.
///
/// This is what Bazel calls the resolved dependency graph. It has what the modules declare,
/// and how their repositories are named, but not the contents of the repositories.
#[derive(Debug)]
pub struct ModuleGraph {
    /// The modules that the root module depends on, in the order of a breadth-first search.
    modules: IndexMap<ModuleKey, Module>,
    discovered: IndexMap<ModuleKey, DiscoveredModule>,
    overrides: IndexMap<String, Override>,
    names: RepoNames,
    /// The modules by the canonical names of their repositories.
    repos: HashMap<String, ModuleKey>,
    warnings: Vec<String>,
}

impl ModuleGraph {
    pub(crate) fn new(
        modules: IndexMap<ModuleKey, Module>,
        discovered: IndexMap<ModuleKey, DiscoveredModule>,
        overrides: IndexMap<String, Override>,
        warnings: Vec<String>,
    ) -> anyhow::Result<Self> {
        let names = RepoNames::new(modules.keys(), modules.values())?;
        let repos = modules
            .keys()
            .filter_map(|key| Some((names.module_repo(key)?.to_owned(), key.clone())))
            .collect();
        Ok(Self {
            modules,
            discovered,
            overrides,
            names,
            repos,
            warnings,
        })
    }

    pub fn root(&self) -> &Module {
        &self.modules[&ModuleKey::ROOT]
    }

    /// The selected modules, in the order of a breadth-first search from the root module.
    #[allow(dead_code)] // for now
    pub fn modules(&self) -> impl Iterator<Item = &Module> {
        self.modules.values()
    }

    pub fn module(&self, key: &ModuleKey) -> Option<&Module> {
        self.modules.get(key)
    }

    /// Every module that was discovered, with the selected modules among them.
    pub fn discovered(&self) -> &IndexMap<ModuleKey, DiscoveredModule> {
        &self.discovered
    }

    /// The root module's overrides that are in effect, by the name of the module they
    /// override.
    pub fn overrides(&self) -> &IndexMap<String, Override> {
        &self.overrides
    }

    /// What to warn the user about the resolution.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The canonical name of the repository of a selected module.
    pub fn canonical_repo_name(&self, key: &ModuleKey) -> Option<&str> {
        self.names.module_repo(key)
    }

    /// The selected module whose repository has the canonical name `repo`.
    pub fn module_of_repo(&self, repo: &str) -> Option<&Module> {
        self.modules.get(self.repos.get(repo)?)
    }

    /// The canonical names of the repositories that a selected module sees, by the names that
    /// they have within the module.
    pub fn repo_mapping(&self, key: &ModuleKey) -> Option<IndexMap<String, String>> {
        Some(self.names.mapping(self.modules.get(key)?))
    }

    /// The canonical names of the repositories of a selected module and of the modules that it
    /// depends on, by the names that they have within the module: [`Self::repo_mapping`]
    /// without the repositories of module extensions.
    pub fn module_deps_mapping(&self, key: &ModuleKey) -> Option<IndexMap<String, String>> {
        Some(self.names.bazel_deps_mapping(self.modules.get(key)?))
    }

    /// The extension of each of the extension usages of a selected module, in their order.
    pub fn extension_ids(&self, key: &ModuleKey) -> &[ExtensionId] {
        self.names.extension_ids(key)
    }

    /// Whether `repo` is the canonical name of a repository that a module extension, or a
    /// repository rule that a module uses, generates.
    pub fn is_extension_repo(&self, repo: &str) -> bool {
        self.names.is_extension_repo(repo)
    }

    /// How to define the repository of a selected module, or `None` for a module whose
    /// repository isn't defined by a repository rule: the root module, and `bazel_tools`, whose
    /// files razel embeds.
    ///
    /// For a module from a registry, this reads the registry when it is first asked for.
    pub async fn repo_spec(&self, key: &ModuleKey) -> anyhow::Result<Option<RepoSpec>> {
        let module = self
            .modules
            .get(key)
            .ok_or_else(|| anyhow::anyhow!("module {key} is not in the dependency graph"))?;
        let spec = module
            .repo_spec
            .get_or_try_init(|| async {
                match &module.source {
                    ModuleSource::Root | ModuleSource::Builtin => Ok(None),
                    ModuleSource::Override(spec) => Ok(Some(spec.clone())),
                    ModuleSource::Registry {
                        registry,
                        module_file,
                    } => {
                        let mut spec =
                            registry
                                .repo_spec(key, module_file)
                                .await
                                .map_err(|error| {
                                    error.context(format!(
                                        "Unable to get module repo spec for {key} from registry"
                                    ))
                                })?;
                        self.patch(&key.name, &mut spec);
                        anyhow::Ok(Some(spec))
                    }
                }
            })
            .await?;
        Ok(spec.clone())
    }

    /// Adds the patches of the root module's `single_version_override` of the module `name`.
    fn patch(&self, name: &str, spec: &mut RepoSpec) {
        let Some(Override::SingleVersion {
            patches,
            patch_cmds,
            patch_strip,
            ..
        }) = self.overrides.get(name)
        else {
            return;
        };
        if patches.is_empty() && patch_cmds.is_empty() && *patch_strip == 0 {
            return;
        }
        spec.attributes.extend([
            ("patches".to_owned(), AttrValue::strings(patches)),
            ("patch_cmds".to_owned(), AttrValue::strings(patch_cmds)),
            (
                "patch_args".to_owned(),
                AttrValue::strings([format!("-p{patch_strip}")]),
            ),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bazel::bzlmod::module_file::testing::{eval_registry, eval_root};

    fn key(name: &str, version: &str) -> ModuleKey {
        ModuleKey::new(name, Version::parse(version).unwrap())
    }

    /// A module whose dependencies are selected at the versions that it asks for.
    fn module(key: ModuleKey, file: ModuleFile) -> Module {
        let deps = file
            .deps
            .iter()
            .map(|(repo_name, dep)| (repo_name.clone(), dep.key()))
            .collect();
        Module::new(key, Arc::new(file), deps, ModuleSource::Root)
    }

    fn pairs(mapping: &IndexMap<String, String>) -> Vec<(&str, &str)> {
        mapping
            .iter()
            .map(|(apparent, canonical)| (apparent.as_str(), canonical.as_str()))
            .collect()
    }

    const ROOT: &str = r#"
module(name = "root", version = "1.0", repo_name = "me")
bazel_dep(name = "rules", version = "1.0")
bazel_dep(name = "platforms", version = "1.0.0")
bazel_dep(name = "other", version = "2.0", repo_name = "renamed")
ext = use_extension("@rules//pkg:ext.bzl", "ext")
use_repo(ext, "generated", local = "exported")
own = use_extension("//:own.bzl", "own")
use_repo(own, "mine")
http_archive = use_repo_rule("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
http_archive(name = "archive")
other_archive = use_repo_rule("//:other.bzl", "http_archive")
other_archive(name = "second")
"#;

    #[tokio::test]
    async fn names_the_repositories_that_the_root_module_sees() {
        let root = Arc::new(eval_root(ROOT).await.unwrap());
        let mapping = root_repo_mapping(&root).unwrap().unwrap();
        assert_eq!(
            pairs(&mapping),
            [
                ("generated", "rules++ext+generated"),
                ("local", "rules++ext+exported"),
                ("mine", "+own+mine"),
                ("archive", "+http_archive+archive"),
                // Another repository rule of the same name gets a number.
                ("second", "+http_archive2+second"),
                ("", ""),
                ("me", ""),
                ("rules", "rules+"),
                // Bazel names the repositories of these modules after the modules.
                ("platforms", "platforms"),
                ("renamed", "other+"),
                ("bazel_tools", "bazel_tools"),
            ]
        );
    }

    #[tokio::test]
    async fn root_mapping_follows_overrides() {
        let root = eval_root(
            r#"
module(name = "root")
bazel_dep(name = "root", version = "1.0", repo_name = "self")
bazel_dep(name = "local", version = "1.0")
bazel_dep(name = "pinned", version = "1.0")
bazel_dep(name = "dep", version = "1.0")
local_path_override(module_name = "local", path = "../local")
single_version_override(module_name = "pinned", version = "2.0")
ext = use_extension("@dep//:ext.bzl", "ext")
use_repo(ext, "a", "b")
override_repo(ext, a = "pinned")
inject_repo(ext, c = "local")
"#,
        )
        .await
        .unwrap();
        let mapping = root_repo_mapping(&Arc::new(root)).unwrap().unwrap();
        assert_eq!(
            pairs(&mapping),
            [
                // A repository that the root module overrides is the one it is replaced with.
                ("a", "pinned+"),
                ("b", "dep++ext+b"),
                ("", ""),
                ("root", ""),
                // A dependency on the root module's own name is on the root module.
                ("self", ""),
                ("local", "local+"),
                ("pinned", "pinned+"),
                ("dep", "dep+"),
                ("bazel_tools", "bazel_tools"),
            ]
        );

        // With several versions of a module, the names depend on the selection.
        let root = eval_root(
            "bazel_dep(name = 'a', version = '1.0')\n\
             multiple_version_override(module_name = 'a', versions = ['1.0', '2.0'])",
        )
        .await
        .unwrap();
        assert_eq!(root_repo_mapping(&Arc::new(root)).unwrap(), None);
    }

    #[tokio::test]
    async fn extensions_must_be_in_visible_repositories() {
        let root = eval_root("use_extension('@missing//:ext.bzl', 'ext')")
            .await
            .unwrap();
        let error = root_repo_mapping(&Arc::new(root)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid label for module extension found at /ws/MODULE.bazel:1:1: no repo visible \
             as '@missing' here"
        );
    }

    #[tokio::test]
    async fn extensions_in_repositories_by_their_canonical_names_need_no_name() {
        // The module has no name for the repository `rules+`: it calls it `rules`. Bazel 9.3.3
        // takes a canonical name for one that the module has for a repository, so that it
        // rejects this file with "no repo visible as '@rules+' here".
        let root = eval_root(
            r#"
module(name = "root")
bazel_dep(name = "rules", version = "1.0")
ext = use_extension("@@rules+//:ext.bzl", "ext")
use_repo(ext, "canonical")
same = use_extension("@rules//:ext.bzl", "ext")
use_repo(same, "apparent")
unseen = use_extension("@@unseen+//pkg:ext.bzl", "ext")
use_repo(unseen, "other")
main = use_extension("@@//:ext.bzl", "ext")
use_repo(main, "mine")
"#,
        )
        .await
        .unwrap();
        let root = Arc::new(root);
        let mapping = root_repo_mapping(&root).unwrap().unwrap();
        assert_eq!(
            pairs(&mapping)[..4],
            [
                // Both labels are of the same extension.
                ("canonical", "rules++ext+canonical"),
                ("apparent", "rules++ext+apparent"),
                // A canonical name may be of a repository that the module doesn't see.
                ("other", "unseen++ext+other"),
                ("mine", "+ext+mine"),
            ]
        );

        let root = module(ModuleKey::ROOT, (*root).clone());
        let keys = [ModuleKey::ROOT, key("rules", "1.0")];
        let names = RepoNames::new(&keys, [&root]).unwrap();
        let ids = names
            .extension_ids(&ModuleKey::ROOT)
            .iter()
            .map(ExtensionId::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "@@rules+//:ext.bzl%ext",
                "@@rules+//:ext.bzl%ext",
                "@@unseen+//pkg:ext.bzl%ext",
                "@@//:ext.bzl%ext",
            ]
        );
    }

    #[tokio::test]
    async fn names_repositories_across_the_graph() {
        let root = module(ModuleKey::ROOT, eval_root(ROOT).await.unwrap());
        let rules_key = key("rules", "1.0");
        let rules = module(
            rules_key.clone(),
            eval_registry(
                &rules_key,
                r#"
module(name = "rules", version = "1.0")
bazel_dep(name = "other", version = "2.0")
ext = use_extension("//pkg:ext.bzl", "ext")
use_repo(ext, "generated")
clash = use_extension("//elsewhere:ext.bzl", "ext")
use_repo(clash, "clashing")
theirs = use_extension("@other//:ext.bzl", "ext")
use_repo(theirs, "theirs")
rule = use_repo_rule("//:rule.bzl", "rule")
rule(name = "made")
"#,
            )
            .await
            .unwrap(),
        );
        let keys = [
            ModuleKey::ROOT,
            rules_key.clone(),
            key("platforms", "1.0.0"),
            key("other", "2.0"),
            ModuleKey::bazel_tools(),
        ];
        let names = RepoNames::new(&keys, [&root, &rules]).unwrap();

        // The root module's mapping is the one that takes only its own file to know.
        let root_file = root.file.clone();
        assert_eq!(
            names.mapping(&root),
            root_repo_mapping(&root_file).unwrap().unwrap()
        );

        assert_eq!(
            pairs(&names.mapping(&rules)),
            [
                // The same extension as the root module uses.
                ("generated", "rules++ext+generated"),
                // Another extension of the same name in the same repository gets a number.
                ("clashing", "rules++ext2+clashing"),
                ("theirs", "other++ext+theirs"),
                ("made", "rules++rule+made"),
                ("rules", "rules+"),
                ("other", "other+"),
                ("bazel_tools", "bazel_tools"),
            ]
        );
        // The names of the modules' own repositories take only two files to know. Those of the
        // extensions' don't: `clashing` has a number for the extension that came before it.
        let module_repos = names.bazel_deps_mapping(&rules);
        assert_eq!(
            pairs(&module_repos),
            [
                ("rules", "rules+"),
                ("other", "other+"),
                ("bazel_tools", "bazel_tools")
            ]
        );
        assert_eq!(
            module_deps_mapping(&root.file, &rules_key, &rules.file),
            Some(module_repos)
        );

        let ids = names
            .extension_ids(&rules_key)
            .iter()
            .map(ExtensionId::to_string)
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "@@rules+//pkg:ext.bzl%ext",
                "@@rules+//elsewhere:ext.bzl%ext",
                "@@other+//:ext.bzl%ext",
                "@@rules+//:MODULE.bazel%//:rule.bzl rule",
            ]
        );
        assert_eq!(
            names.extension_ids(&ModuleKey::ROOT)[2].to_string(),
            "@@//:MODULE.bazel%@bazel_tools//tools/build_defs/repo:http.bzl http_archive"
        );
    }

    #[tokio::test]
    async fn names_the_repositories_of_the_modules_that_a_module_depends_on() {
        let key = key("dep", "1.0");
        let dep = eval_registry(
            &key,
            r#"
module(name = "dep", version = "1.0", repo_name = "me")
bazel_dep(name = "root", version = "0.1")
bazel_dep(name = "local", version = "1.0", repo_name = "renamed")
bazel_dep(name = "pinned", version = "1.0")
bazel_dep(name = "platforms", version = "1.0.0")
bazel_dep(name = "unseen", version = "1.0", repo_name = None)
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "generated")
"#,
        )
        .await
        .unwrap();
        let root = eval_root(
            r#"
module(name = "root")
local_path_override(module_name = "local", path = "../local")
single_version_override(module_name = "pinned", version = "2.0")
"#,
        )
        .await
        .unwrap();
        let mapping = module_deps_mapping(&root, &key, &dep).unwrap();
        assert_eq!(
            pairs(&mapping),
            [
                ("me", "dep+"),
                // A dependency on the root module's name is on the root module.
                ("root", ""),
                // Overrides change where a module is from, but not the name of its repository.
                ("renamed", "local+"),
                ("pinned", "pinned+"),
                ("platforms", "platforms"),
                ("bazel_tools", "bazel_tools"),
            ]
        );

        // Under a root module of another name, `root` is a module like the others. Only the
        // root module sees the main repository as `@`.
        let other_root = eval_root("module(name = 'other')").await.unwrap();
        let mapping = module_deps_mapping(&other_root, &key, &dep).unwrap();
        assert_eq!(mapping["root"], "root+");
        assert!(!mapping.contains_key(""));

        // With several versions of a module, the names depend on the selection.
        let several = eval_root(
            "bazel_dep(name = 'a', version = '1.0')\n\
             multiple_version_override(module_name = 'a', versions = ['1.0', '2.0'])",
        )
        .await
        .unwrap();
        assert_eq!(module_deps_mapping(&several, &key, &dep), None);
    }

    #[tokio::test]
    async fn several_versions_of_a_module_have_their_versions_in_their_names() {
        let root = module(
            ModuleKey::ROOT,
            eval_root(
                "bazel_dep(name = 'a', version = '1.0', repo_name = 'a1')\n\
                 bazel_dep(name = 'a', version = '2.0', repo_name = 'a2')\n\
                 bazel_dep(name = 'b', version = '1.0')",
            )
            .await
            .unwrap(),
        );
        let keys = [
            ModuleKey::ROOT,
            key("a", "1.0"),
            key("a", "2.0"),
            key("b", "1.0"),
        ];
        let names = RepoNames::new(&keys, [&root]).unwrap();
        assert_eq!(names.module_repo(&key("a", "1.0")), Some("a+1.0"));
        assert_eq!(names.module_repo(&key("a", "2.0")), Some("a+2.0"));
        assert_eq!(names.module_repo(&key("b", "1.0")), Some("b+"));
        assert_eq!(names.module_repo(&ModuleKey::ROOT), Some(""));
        assert_eq!(names.module_repo(&key("c", "1.0")), None);
        assert_eq!(
            pairs(&names.mapping(&root))[..4],
            [("", ""), ("a1", "a+1.0"), ("a2", "a+2.0"), ("b", "b+")]
        );
    }

    #[test]
    fn overrides_change_what_a_dependency_is_on() {
        let dep = |name: &str, version: &str| DepSpec {
            name: name.to_owned(),
            version: Version::parse(version).unwrap(),
        };
        let local = RepoSpec {
            bzl_file: String::new(),
            rule: String::new(),
            attributes: Vec::new(),
        };
        let pinned = |version: &str| Override::SingleVersion {
            version: Version::parse(version).unwrap(),
            registry: String::new(),
            patches: Vec::new(),
            patch_cmds: Vec::new(),
            patch_strip: 0,
        };
        let overrides = IndexMap::from([
            ("local".to_owned(), Override::NonRegistry(local)),
            ("pinned".to_owned(), pinned("3.0")),
            ("patched".to_owned(), pinned("")),
        ]);
        for (dep, expected) in [
            (dep("plain", "1.0"), key("plain", "1.0")),
            (dep("local", "1.0"), key("local", "")),
            (dep("pinned", "1.0"), key("pinned", "3.0")),
            (dep("patched", "1.0"), key("patched", "1.0")),
            (dep("root", "1.0"), ModuleKey::ROOT),
        ] {
            assert_eq!(overridden_dep(&dep, "root", &overrides), expected);
        }
        // A root module without a name isn't the module that an empty name would be.
        assert_eq!(
            overridden_dep(&dep("root", "1.0"), "", &overrides),
            key("root", "1.0")
        );

        // The built-in module has no version, whatever version a module asks for, unless the
        // root module overrides it with a version.
        let tools = dep("bazel_tools", "1.0");
        assert_eq!(
            overridden_dep(&tools, "root", &overrides),
            ModuleKey::bazel_tools()
        );
        let overrides = IndexMap::from([("bazel_tools".to_owned(), pinned("2.0"))]);
        assert_eq!(
            overridden_dep(&tools, "root", &overrides),
            key("bazel_tools", "2.0")
        );
        let overrides = IndexMap::from([("bazel_tools".to_owned(), pinned(""))]);
        assert_eq!(
            overridden_dep(&tools, "root", &overrides),
            key("bazel_tools", "1.0")
        );
    }
}
