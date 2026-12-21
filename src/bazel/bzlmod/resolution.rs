//! Resolution of the modules that a workspace depends on.
//!
//! Like Bazel, resolution first discovers the modules: it reads the `MODULE.bazel` file of each
//! module that the root module depends on, directly or not, at each version that some module
//! asks for. It then selects, for each module, the highest of those versions, and keeps the
//! modules that the root module still depends on.
//!
//! See <https://bazel.build/external/module#version-selection>.

use super::graph::{DiscoveredModule, Module, ModuleGraph, ModuleSource, overridden_dep};
use super::module_file::{ModuleFile, ModuleFileSource, Override, eval_module_file};
use super::registry::{DEFAULT_REGISTRY, Registries};
use super::{AttrValue, BAZEL_VERSION, ModuleKey, RepoSpec, Version, repo_rules};
use crate::bazel::package::{BoxFileStore, DynFileStore, TypeErasingFileStore};
use crate::bazel::repo::LocalFileStore;
use crate::http_cache::HttpCache;
use anyhow::Context;
use indexmap::{IndexMap, IndexSet};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What to do about a check that fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum CheckMode {
    Off,
    #[default]
    Warning,
    Error,
}

/// The options of Bazel that change how modules are resolved.
#[derive(Clone, Debug)]
pub struct ResolutionOptions {
    /// `--registry`: the registries to look for modules in, in order.
    pub registries: Vec<String>,
    /// `--ignore_dev_dependency`: whether to ignore the root module's dev dependencies, and
    /// with them its overrides.
    pub ignore_dev_dependency: bool,
    /// `--check_direct_dependencies`: what to do if a version of a module that the root module
    /// asks for isn't the one that is selected.
    pub check_direct_dependencies: CheckMode,
    /// `--check_bazel_compatibility`: what to do if a module doesn't work with the version of
    /// Bazel that razel is compatible with.
    pub check_bazel_compatibility: CheckMode,
    /// `--allow_yanked_versions`: the yanked versions to accept, as `NAME@VERSION` separated by
    /// commas, or `all`.
    pub allow_yanked_versions: Vec<String>,
    /// `BZLMOD_ALLOW_YANKED_VERSIONS`: the same, from the environment.
    pub allow_yanked_versions_env: Option<String>,
    /// `--override_module`: directories to take modules from, by the names of the modules.
    pub module_overrides: Vec<(String, PathBuf)>,
}

impl Default for ResolutionOptions {
    fn default() -> Self {
        Self {
            registries: Vec::new(),
            ignore_dev_dependency: false,
            check_direct_dependencies: CheckMode::Warning,
            check_bazel_compatibility: CheckMode::Error,
            allow_yanked_versions: Vec::new(),
            allow_yanked_versions_env: None,
            module_overrides: Vec::new(),
        }
    }
}

/// A module whose `MODULE.bazel` file was read.
#[derive(Debug)]
struct LoadedModule {
    file: Arc<ModuleFile>,
    source: ModuleSource,
}

/// A module of the graph that discovery finds.
#[derive(Debug)]
struct Discovered {
    module: Arc<LoadedModule>,
    /// What the module depends on, by repository name, after the root module's overrides.
    deps: IndexMap<String, ModuleKey>,
    /// What the module's `MODULE.bazel` file asks for, by repository name.
    original_deps: IndexMap<String, ModuleKey>,
    /// The dependencies without a repository name that are on modules of the graph.
    nodep_deps: Vec<ModuleKey>,
}

type DiscoveredGraph = IndexMap<ModuleKey, Discovered>;

struct Resolver<'a> {
    root: &'a Arc<ModuleFile>,
    /// What the `MODULE.bazel` file of `bazel_tools`, the module that Bazel has built in,
    /// declares.
    bazel_tools: &'a Arc<ModuleFile>,
    workspace: &'a Path,
    registries: Registries,
    options: &'a ResolutionOptions,
    overrides: IndexMap<String, Override>,
    /// The modules read so far. Discovery may take several rounds, which ask for the same ones.
    loaded: Mutex<HashMap<ModuleKey, Arc<LoadedModule>>>,
}

/// Resolves the modules that the root module, whose `MODULE.bazel` file declares `root`,
/// depends on. `workspace` is the directory of the root module.
///
/// `bazel_tools` is what the `MODULE.bazel` file of the module `bazel_tools` declares. Every
/// module depends on it, and no registry has it: Bazel has it built in.
pub(crate) async fn resolve(
    root: &Arc<ModuleFile>,
    bazel_tools: &Arc<ModuleFile>,
    workspace: &Path,
    http: Arc<dyn HttpCache>,
    options: &ResolutionOptions,
) -> anyhow::Result<ModuleGraph> {
    let overrides = root_overrides(root, options)?;
    let resolver = Resolver {
        root,
        bazel_tools,
        workspace,
        registries: Registries::new(workspace, http),
        options,
        overrides,
        loaded: Mutex::default(),
    };
    // Like Bazel, a registry that can't be one fails the resolution, whether or not a module
    // would be looked for in it.
    for url in resolver.registry_urls() {
        resolver.registries.get(url)?;
    }
    let discovered = resolver.discover().await?;

    let names = discovered
        .keys()
        .map(|key| key.name.as_str())
        .collect::<HashSet<_>>();
    let nonexistent = resolver
        .overrides
        .keys()
        .filter(|name| !names.contains(name.as_str()))
        .map(String::as_str)
        .collect::<Vec<_>>();
    if !nonexistent.is_empty() {
        anyhow::bail!(
            "the root module specifies overrides on nonexistent module(s): {}",
            nonexistent.join(", ")
        );
    }

    let selection = Selection::new(&discovered, &resolver.overrides)?;
    let selected = selection.reachable(&discovered, &resolver.overrides)?;

    let mut warnings = root.warnings.clone();
    for (name, value) in &resolver.overrides {
        if matches!(value, Override::SingleVersion { patches, .. } if !patches.is_empty()) {
            warnings.push(format!(
                "razel doesn't apply patches yet, so the MODULE.bazel file of module '{name}' was \
                 read without the patches of its single_version_override."
            ));
        }
    }
    check_direct_dependencies(&discovered, &selection, options, &mut warnings)?;
    check_bazel_compatibility(&discovered, &selected, options, &mut warnings)?;
    resolver
        .check_yanked(&discovered, &selected, &mut warnings)
        .await?;

    let modules = selected
        .iter()
        .map(|key| {
            let found = &discovered[key];
            let module = Module::new(
                key.clone(),
                found.module.file.clone(),
                selection.deps(&found.deps),
                found.module.source.clone(),
            );
            (key.clone(), module)
        })
        .collect();
    let inspection = discovered
        .iter()
        .map(|(key, found)| {
            let module = DiscoveredModule {
                name: found.module.file.name.clone(),
                version: found.module.file.version.clone(),
                deps: selection.deps(&found.deps),
                original_deps: found.original_deps.clone(),
            };
            (key.clone(), module)
        })
        .collect();
    ModuleGraph::new(modules, inspection, resolver.overrides, warnings)
}

/// The overrides that are in effect: the root module's, and those of `--override_module`.
fn root_overrides(
    root: &ModuleFile,
    options: &ResolutionOptions,
) -> anyhow::Result<IndexMap<String, Override>> {
    let mut overrides = root.overrides.clone();
    for (name, path) in &options.module_overrides {
        let spec = RepoSpec {
            bzl_file: repo_rules::LOCAL_BZL.to_owned(),
            rule: repo_rules::LOCAL_REPOSITORY.to_owned(),
            attributes: vec![("path".to_owned(), AttrValue::string(path.to_string_lossy()))],
        };
        overrides.insert(name.clone(), Override::NonRegistry(spec));
    }
    for (name, value) in &overrides {
        if !root.name.is_empty() && *name == root.name {
            anyhow::bail!("invalid override for the root module found: {value:?}");
        }
        let Override::SingleVersion { version, .. } = value else {
            continue;
        };
        // Like Bazel, this looks for the root module's dependency by its repository name.
        let Some(dep) = root.deps.get(name) else {
            continue;
        };
        if !version.is_empty() && !dep.version.is_empty() && dep.version > *version {
            anyhow::bail!(
                "module '{name}' is overridden to use version '{version}', which is lower than \
                 the version '{}' requested by the root module",
                dep.version
            );
        }
    }
    Ok(overrides)
}

impl Resolver<'_> {
    fn discovered(&self, module: Arc<LoadedModule>) -> Discovered {
        let file = &module.file;
        let overridden = |dep| overridden_dep(dep, &self.root.name, &self.overrides);
        Discovered {
            deps: file
                .deps
                .iter()
                .map(|(repo_name, dep)| (repo_name.clone(), overridden(dep)))
                .collect(),
            original_deps: file
                .deps
                .iter()
                .map(|(repo_name, dep)| (repo_name.clone(), dep.key()))
                .collect(),
            nodep_deps: file.nodep_deps.iter().map(overridden).collect(),
            module,
        }
    }

    /// The URLs of the registries to look for modules in, in order.
    fn registry_urls(&self) -> Vec<&str> {
        if self.options.registries.is_empty() {
            return vec![DEFAULT_REGISTRY];
        }
        self.options.registries.iter().map(String::as_str).collect()
    }

    /// Reads the `MODULE.bazel` file of each module that the root module depends on, at each
    /// version that a module asks for.
    ///
    /// A dependency without a repository name counts only if the graph has its module anyway.
    /// Whether it has is known once the graph is, so discovery starts again, with the names of
    /// the modules that it found, until that finds nothing more.
    async fn discover(&self) -> anyhow::Result<DiscoveredGraph> {
        let root = Arc::new(LoadedModule {
            file: self.root.clone(),
            source: ModuleSource::Root,
        });
        let mut known_names = HashSet::from([self.root.name.clone()]);
        loop {
            let mut graph = DiscoveredGraph::new();
            graph.insert(ModuleKey::ROOT, self.discovered(root.clone()));
            let mut predecessors = HashMap::<ModuleKey, ModuleKey>::new();
            let mut unfulfilled = HashSet::<String>::new();
            let mut horizon = vec![ModuleKey::ROOT];
            while !horizon.is_empty() {
                let mut next = IndexSet::<ModuleKey>::new();
                for key in &horizon {
                    let module = &graph[key];
                    let named = module.deps.values().map(|dep| (dep, true));
                    let unnamed = module.nodep_deps.iter().map(|dep| (dep, false));
                    for (dep, named) in named.chain(unnamed) {
                        if graph.contains_key(dep) {
                            continue;
                        }
                        if !named && !known_names.contains(&dep.name) {
                            unfulfilled.insert(dep.name.clone());
                            continue;
                        }
                        predecessors
                            .entry(dep.clone())
                            .or_insert_with(|| key.clone());
                        next.insert(dep.clone());
                    }
                }
                let loaded = futures::future::join_all(next.iter().map(|key| self.load(key))).await;
                for (key, loaded) in next.iter().zip(loaded) {
                    let loaded = loaded.with_context(|| {
                        format!(
                            "in module dependency chain {}",
                            dependency_chain(key, &predecessors)
                        )
                    })?;
                    graph.insert(key.clone(), self.discovered(loaded));
                }
                horizon = next.into_iter().collect();
            }

            let keys = graph.keys().cloned().collect::<HashSet<_>>();
            for module in graph.values_mut() {
                module.nodep_deps.retain(|dep| keys.contains(dep));
            }
            known_names = graph
                .values()
                .map(|module| module.module.file.name.clone())
                .collect();
            if unfulfilled.is_disjoint(&known_names) {
                return Ok(graph);
            }
        }
    }

    async fn load(&self, key: &ModuleKey) -> anyhow::Result<Arc<LoadedModule>> {
        if let Some(loaded) = self.loaded.lock().unwrap().get(key) {
            return Ok(loaded.clone());
        }
        let loaded = Arc::new(self.load_uncached(key).await?);
        self.loaded
            .lock()
            .unwrap()
            .insert(key.clone(), loaded.clone());
        Ok(loaded)
    }

    async fn load_uncached(&self, key: &ModuleKey) -> anyhow::Result<LoadedModule> {
        let module_override = self.overrides.get(&key.name);
        // Like Bazel, `bazel_tools` is the built-in module even if the root module overrides it
        // with a repository. Only an override that names a version looks in a registry.
        let from_registry = matches!(
            module_override,
            Some(Override::SingleVersion { .. } | Override::MultipleVersion { .. })
        );
        if *key == ModuleKey::bazel_tools() && !from_registry {
            check_declared(key, self.bazel_tools, false)?;
            return Ok(LoadedModule {
                file: self.bazel_tools.clone(),
                source: ModuleSource::Builtin,
            });
        }
        if let Some(Override::NonRegistry(spec)) = module_override {
            return self.load_overridden(key, spec).await;
        }
        if key.version.is_empty() {
            anyhow::bail!(
                "bad bazel_dep on module '{}' with no version. Did you forget to specify a \
                 version, or a non-registry override?",
                key.name
            );
        }

        // An override may name the one registry to take the module from.
        let registries = match module_override.and_then(Override::registry) {
            Some(registry) => vec![registry],
            None => self.registry_urls(),
        };
        let mut not_found = Vec::new();
        for url in registries {
            let registry = self.registries.get(url)?;
            let Some(module_file) = registry.module_file(key).await? else {
                // Like Bazel, name the file that the registry doesn't have.
                not_found.push(format!("* {}: not found", registry.module_file_url(key)));
                continue;
            };
            let content = String::from_utf8(module_file.content.to_vec())
                .with_context(|| format!("error reading MODULE.bazel file for {key}"))?;
            let source = ModuleFileSource {
                display_name: &module_file.url,
                content,
                files: None,
            };
            let file = eval_module_file(key, source, true).await?;
            check_declared(key, &file, true)?;
            return Ok(LoadedModule {
                file: Arc::new(file),
                source: ModuleSource::Registry {
                    registry,
                    module_file,
                },
            });
        }
        anyhow::bail!(
            "module {key} not found in registries:\n{}",
            not_found.join("\n")
        )
    }

    /// Reads the `MODULE.bazel` file of a module that an override takes from somewhere other
    /// than a registry.
    async fn load_overridden(
        &self,
        key: &ModuleKey,
        spec: &RepoSpec,
    ) -> anyhow::Result<LoadedModule> {
        let path = match (spec.rule.as_str(), spec.attribute("path")) {
            (repo_rules::LOCAL_REPOSITORY, Some(AttrValue::String(path))) => {
                self.workspace.join(path)
            }
            _ => anyhow::bail!(
                "razel can't fetch repositories yet, so it can't read the MODULE.bazel file of \
                 module '{}', which the root module overrides with {}",
                key.name,
                spec.rule
            ),
        };
        let module_file = path.join("MODULE.bazel");
        let content = tokio::fs::read_to_string(&module_file)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "MODULE.bazel expected but not found at {}: {error}",
                    module_file.display()
                )
            })?;
        let files: BoxFileStore<'static> = Arc::from(DynFileStore::new_box(Box::new(
            TypeErasingFileStore(LocalFileStore::new(path)),
        )));
        let display_name = module_file.display().to_string();
        let source = ModuleFileSource {
            display_name: &display_name,
            content,
            files: Some(&files),
        };
        // Like Bazel, only the root module has dev dependencies.
        let file = eval_module_file(key, source, true).await?;
        check_declared(key, &file, false)?;
        Ok(LoadedModule {
            file: Arc::new(file),
            source: ModuleSource::Override(spec.clone()),
        })
    }

    /// Fails if a selected version of a module was yanked from its registry, unless the user
    /// allows it.
    async fn check_yanked(
        &self,
        discovered: &DiscoveredGraph,
        selected: &[ModuleKey],
        warnings: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        let Some(allowed) = allowed_yanked_versions(self.options)? else {
            return Ok(());
        };
        let from_registry =
            selected
                .iter()
                .filter_map(|key| match &discovered[key].module.source {
                    ModuleSource::Registry { registry, .. } => Some((key, registry.clone())),
                    _ => None,
                });
        let yanked = from_registry.map(|(key, registry)| async move {
            let yanked = registry.yanked_versions(&key.name).await;
            (key, registry, yanked)
        });
        for (key, registry, yanked) in futures::future::join_all(yanked).await {
            match yanked {
                // Like Bazel, a registry that can't say what was yanked doesn't stop the build.
                Err(error) => warnings.push(format!(
                    "Could not read metadata file for module {} from registry {}: {error:#}",
                    key.name,
                    registry.url()
                )),
                Ok(yanked) => {
                    let Some(reason) = yanked.get(&key.version) else {
                        continue;
                    };
                    if !allowed.contains(key) {
                        anyhow::bail!(
                            "Yanked version detected in your resolved dependency graph: {key}, \
                             for the reason: {reason}.\nYanked versions may contain serious \
                             vulnerabilities and should not be used. To fix this, use a \
                             bazel_dep on a newer version of this module. To continue using \
                             this version, allow it using the --allow_yanked_versions flag or \
                             the BZLMOD_ALLOW_YANKED_VERSIONS env variable."
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

/// Checks that a `MODULE.bazel` file declares the module that it was read for.
fn check_declared(key: &ModuleKey, file: &ModuleFile, check_version: bool) -> anyhow::Result<()> {
    if file.name != key.name {
        anyhow::bail!(
            "the MODULE.bazel file of {key} declares a different name ({})",
            file.name
        );
    }
    if check_version && !key.version.is_empty() && file.version != key.version {
        anyhow::bail!(
            "the MODULE.bazel file of {key} declares a different version ({})",
            file.version
        );
    }
    Ok(())
}

/// The modules from the root module to `key`, each of which depends on the next.
fn dependency_chain(key: &ModuleKey, predecessors: &HashMap<ModuleKey, ModuleKey>) -> String {
    let mut chain = VecDeque::from([key.to_string()]);
    let mut current = key;
    while let Some(predecessor) = predecessors.get(current) {
        chain.push_front(predecessor.to_string());
        current = predecessor;
    }
    Vec::from(chain).join(" -> ")
}

/// The version of each module that was selected.
///
/// Modules are in groups, each of which gets the highest version that a module in it asks
/// for. Without overrides, all versions of a module are one group. With a
/// `multiple_version_override`, a version is in the group of the lowest of the override's
/// versions that isn't lower than it.
struct Selection {
    /// The versions that `multiple_version_override`s allow, by module name.
    allowed: HashMap<String, BTreeSet<Version>>,
    /// The selected version of each group. A group is a module's name and the highest version
    /// that it may select, which is empty where none is the limit.
    selected: HashMap<(String, Version), Version>,
}

impl Selection {
    fn new(
        discovered: &DiscoveredGraph,
        overrides: &IndexMap<String, Override>,
    ) -> anyhow::Result<Self> {
        let mut allowed = HashMap::new();
        for (name, value) in overrides {
            let Override::MultipleVersion { versions, .. } = value else {
                continue;
            };
            for version in versions {
                if !discovered.contains_key(&ModuleKey::new(name.clone(), version.clone())) {
                    anyhow::bail!(
                        "multiple_version_override for module {name} contains version {version}, \
                         but it doesn't exist in the dependency graph"
                    );
                }
            }
            allowed.insert(name.clone(), versions.iter().cloned().collect());
        }
        let mut selection = Self {
            allowed,
            selected: HashMap::new(),
        };
        for key in discovered.keys() {
            let selected = selection
                .selected
                .entry(selection.group(key))
                .or_insert_with(|| key.version.clone());
            if key.version > *selected {
                *selected = key.version.clone();
            }
        }
        Ok(selection)
    }

    fn group(&self, key: &ModuleKey) -> (String, Version) {
        let limit = self
            .allowed
            .get(&key.name)
            .and_then(|allowed| allowed.range(&key.version..).next())
            .cloned()
            .unwrap_or(Version::EMPTY);
        (key.name.clone(), limit)
    }

    /// The module that is selected in place of `key`.
    fn select(&self, key: &ModuleKey) -> ModuleKey {
        match self.selected.get(&self.group(key)) {
            Some(version) => ModuleKey::new(key.name.clone(), version.clone()),
            None => key.clone(),
        }
    }

    fn deps(&self, deps: &IndexMap<String, ModuleKey>) -> IndexMap<String, ModuleKey> {
        deps.iter()
            .map(|(repo_name, dep)| (repo_name.clone(), self.select(dep)))
            .collect()
    }

    /// The selected modules that the root module depends on, in the order of a breadth-first
    /// search. Dependencies without a repository name helped to select the versions, but a
    /// module isn't kept for them.
    fn reachable(
        &self,
        discovered: &DiscoveredGraph,
        overrides: &IndexMap<String, Override>,
    ) -> anyhow::Result<Vec<ModuleKey>> {
        // Like Bazel, check the modules that would be kept with those dependencies too.
        self.walk(discovered, overrides, true)?;
        self.walk(discovered, overrides, false)
    }

    fn walk(
        &self,
        discovered: &DiscoveredGraph,
        overrides: &IndexMap<String, Override>,
        with_nodep_deps: bool,
    ) -> anyhow::Result<Vec<ModuleKey>> {
        let mut visited = IndexSet::from([ModuleKey::ROOT]);
        let mut queue = VecDeque::from([ModuleKey::ROOT]);
        while let Some(key) = queue.pop_front() {
            let module = &discovered[&key];
            let mut repo_names = HashMap::<ModuleKey, &str>::new();
            for (repo_name, dep) in &module.deps {
                let dep = self.select(dep);
                if let Some(earlier) = repo_names.insert(dep.clone(), repo_name) {
                    anyhow::bail!(
                        "{key} depends on {dep} at least twice (with repo names {repo_name} and \
                         {earlier}). Consider adding a multiple_version_override if you want to \
                         depend on multiple versions of {} simultaneously",
                        dep.name
                    );
                }
            }
            let nodep_deps = module.nodep_deps.iter().filter(|_| with_nodep_deps);
            for dep in module.deps.values().chain(nodep_deps) {
                let dep = self.select(dep);
                if visited.contains(&dep) {
                    continue;
                }
                // A version above all those that an override allows is in a group of its own.
                let (_, limit) = self.group(&dep);
                if let (Some(allowed), true) = (self.allowed.get(&dep.name), limit.is_empty()) {
                    let allowed = allowed
                        .iter()
                        .map(Version::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    anyhow::bail!(
                        "{key} depends on {dep} which is not allowed by the \
                         multiple_version_override on {}, which allows only [{allowed}]",
                        dep.name
                    );
                }
                debug_assert!(overrides.is_empty() || discovered.contains_key(&dep));
                visited.insert(dep.clone());
                queue.push_back(dep);
            }
        }
        Ok(visited.into_iter().collect())
    }
}

/// Warns, or fails, if a module that the root module depends on was selected at another version
/// than the root module asks for.
fn check_direct_dependencies(
    discovered: &DiscoveredGraph,
    selection: &Selection,
    options: &ResolutionOptions,
    warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    if options.check_direct_dependencies == CheckMode::Off {
        return Ok(());
    }
    let mut mismatches = Vec::new();
    for (repo_name, dep) in &discovered[&ModuleKey::ROOT].deps {
        let selected = selection.select(dep);
        if selected != *dep {
            mismatches.push(format!(
                "For repository '{repo_name}', the root module requires module version {dep}, but \
                 got {selected} in the resolved dependency graph. Please update the version in \
                 your MODULE.bazel or set --check_direct_dependencies=off"
            ));
        }
    }
    if options.check_direct_dependencies == CheckMode::Error && !mismatches.is_empty() {
        anyhow::bail!("{}\nDirect dependency check failed.", mismatches.join("\n"));
    }
    warnings.extend(mismatches);
    Ok(())
}

/// Whether the version of Bazel that razel is compatible with meets a constraint of a module's
/// `bazel_compatibility`, such as `>=7.0.0`.
fn bazel_is_compatible(constraint: &str) -> bool {
    let numbers = |version: &str| {
        version
            .split('.')
            .map(|number| number.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let operator_length = if constraint.contains('=') { 2 } else { 1 };
    let (operator, version) = constraint.split_at(operator_length.min(constraint.len()));
    let ordering = numbers(BAZEL_VERSION).cmp(&numbers(version));
    match operator {
        ">=" => ordering.is_ge(),
        ">" => ordering.is_gt(),
        "<=" => ordering.is_le(),
        "<" => ordering.is_lt(),
        // `-` excludes a version.
        _ => ordering.is_ne(),
    }
}

fn check_bazel_compatibility(
    discovered: &DiscoveredGraph,
    selected: &[ModuleKey],
    options: &ResolutionOptions,
    warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    if options.check_bazel_compatibility == CheckMode::Off {
        return Ok(());
    }
    for key in selected {
        let constraints = &discovered[key].module.file.bazel_compatibility;
        if constraints
            .iter()
            .all(|constraint| bazel_is_compatible(constraint))
        {
            continue;
        }
        let message = format!(
            "Bazel version {BAZEL_VERSION} is not compatible with module \"{key}\" \
             (bazel_compatibility: [{}])",
            constraints.join(", ")
        );
        if options.check_bazel_compatibility == CheckMode::Error {
            anyhow::bail!("{message}\nBazel compatibility check failed");
        }
        warnings.push(message);
    }
    Ok(())
}

/// The yanked versions that the user allows, or `None` if the user allows them all.
fn allowed_yanked_versions(
    options: &ResolutionOptions,
) -> anyhow::Result<Option<HashSet<ModuleKey>>> {
    let from_env = options.allow_yanked_versions_env.iter().map(|value| {
        (
            value,
            format!("environment variable BZLMOD_ALLOW_YANKED_VERSIONS={value}"),
        )
    });
    let from_flags = options.allow_yanked_versions.iter().map(|value| {
        (
            value,
            format!("command line flag --allow_yanked_versions={value}"),
        )
    });
    let mut allowed = HashSet::new();
    for (value, context) in from_env.chain(from_flags) {
        for item in value.split(',').filter(|item| !item.is_empty()) {
            if item == "all" {
                return Ok(None);
            }
            let invalid = |reason: String| anyhow::anyhow!("Parsing {context} failed, {reason}");
            let (name, version) = item.split_once('@').ok_or_else(|| {
                invalid("module versions must be of the form '<module name>@<version>'".to_owned())
            })?;
            super::module_file::validate_module_name(name).map_err(&invalid)?;
            let version = Version::parse(version)
                .map_err(|_| invalid(format!("invalid version specified for module: {version}")))?;
            allowed.insert(ModuleKey::new(name, version));
        }
    }
    Ok(Some(allowed))
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::bazel::bzlmod::module_file::testing::{bazel_tools, eval_root};
    use crate::http_cache::testing::FakeHttp;

    pub(crate) const REGISTRY: &str = "https://registry.example";

    /// The `bazel_tools` that every module depends on, which Bazel has built in.
    pub(crate) const TOOLS: &str = "bazel_tools@_";

    /// Files of a registry at [`REGISTRY`]: the `MODULE.bazel` file of each `NAME@VERSION`.
    pub(crate) fn registry_files<'a>(
        modules: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Vec<(String, String)> {
        modules
            .into_iter()
            .map(|(module, content)| {
                let (name, version) = module.split_once('@').unwrap();
                let url = format!("{REGISTRY}/modules/{name}/{version}/MODULE.bazel");
                // Each module declares itself, unless the test says what it declares.
                let content = if content.contains("module(") {
                    content.to_owned()
                } else {
                    format!("module(name = '{name}', version = '{version}')\n{content}")
                };
                (url, content)
            })
            .collect()
    }

    pub(crate) fn options() -> ResolutionOptions {
        ResolutionOptions {
            registries: vec![REGISTRY.to_owned()],
            ..ResolutionOptions::default()
        }
    }

    /// Resolves the root module `root`, in the workspace `workspace`, with the files `files`
    /// on HTTP servers, and a `bazel_tools` that depends on nothing.
    pub(crate) async fn resolve_files(
        root: &str,
        files: &[(String, String)],
        workspace: &Path,
        options: &ResolutionOptions,
    ) -> (anyhow::Result<ModuleGraph>, Arc<FakeHttp>) {
        resolve_files_with_tools(root, "", files, workspace, options).await
    }

    /// Like [`resolve_files`], with a `bazel_tools` whose `MODULE.bazel` file has `tools`
    /// after it declares the module.
    pub(crate) async fn resolve_files_with_tools(
        root: &str,
        tools: &str,
        files: &[(String, String)],
        workspace: &Path,
        options: &ResolutionOptions,
    ) -> (anyhow::Result<ModuleGraph>, Arc<FakeHttp>) {
        let http = Arc::new(FakeHttp::new(
            files
                .iter()
                .map(|(url, content)| (url.as_str(), content.as_str())),
        ));
        let root = Arc::new(eval_root(root).await.unwrap());
        let tools = bazel_tools(tools).await;
        let graph = resolve(&root, &tools, workspace, http.clone(), options).await;
        (graph, http)
    }

    /// Resolves the root module `root` with a registry of `modules`, and a `bazel_tools` that
    /// depends on nothing.
    pub(crate) async fn resolve_with<'a>(
        root: &str,
        modules: impl IntoIterator<Item = (&'a str, &'a str)>,
        options: &ResolutionOptions,
    ) -> (anyhow::Result<ModuleGraph>, Arc<FakeHttp>) {
        let files = registry_files(modules);
        resolve_files(root, &files, Path::new("/ws"), options).await
    }

    pub(crate) async fn resolve_ok<'a>(
        root: &str,
        modules: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> ModuleGraph {
        resolve_with(root, modules, &options()).await.0.unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use assert_fs::prelude::*;

    fn dep(name: &str, version: &str) -> String {
        format!("bazel_dep(name = '{name}', version = '{version}')\n")
    }

    fn keys(graph: &ModuleGraph) -> Vec<String> {
        graph
            .modules()
            .map(|module| module.key.to_string())
            .collect()
    }

    fn deps(graph: &ModuleGraph, key: &str) -> Vec<String> {
        let module = graph
            .modules()
            .find(|module| module.key.to_string() == key)
            .unwrap();
        module
            .deps
            .iter()
            .map(|(repo_name, dep)| format!("{repo_name}={dep}"))
            .collect()
    }

    async fn error<'a>(
        root: &str,
        modules: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> String {
        let (graph, _) = resolve_with(root, modules, &options()).await;
        format!("{:#}", graph.unwrap_err())
    }

    #[tokio::test]
    async fn selects_the_highest_version_that_is_asked_for() {
        // The diamond of Bazel's documentation: B and C ask for different versions of D.
        let graph = resolve_ok(
            &(dep("b", "1.0") + &dep("c", "1.1")),
            [
                ("b@1.0", dep("d", "1.0").as_str()),
                ("c@1.1", &dep("d", "1.1")),
                ("d@1.0", &dep("e", "1.0")),
                ("d@1.1", ""),
                ("e@1.0", ""),
            ],
        )
        .await;
        // The modules are in breadth-first order, and E is gone with the D that asked for it.
        assert_eq!(keys(&graph), ["<root>", "b@1.0", "c@1.1", TOOLS, "d@1.1"]);
        assert_eq!(
            deps(&graph, "b@1.0"),
            ["d=d@1.1", &format!("bazel_tools={TOOLS}")]
        );
        assert_eq!(graph.root().file.deps["b"].version.as_str(), "1.0");

        // What was discovered is kept to explain the selection.
        let discovered = graph.discovered();
        assert_eq!(
            discovered
                .keys()
                .map(ModuleKey::to_string)
                .collect::<Vec<_>>(),
            ["<root>", "b@1.0", "c@1.1", TOOLS, "d@1.0", "d@1.1", "e@1.0"]
        );
        let b = &discovered[&graph.root().deps["b"]];
        assert_eq!(b.deps["d"].to_string(), "d@1.1");
        assert_eq!(b.original_deps["d"].to_string(), "d@1.0");
        assert!(graph.warnings().is_empty());
    }

    #[tokio::test]
    async fn every_module_depends_on_bazel_tools() {
        let files = registry_files([("a@1.0", ""), ("platforms@1.0.0", "")]);
        let tools = dep("platforms", "1.0.0");
        let (graph, http) = resolve_files_with_tools(
            &dep("a", "1.0"),
            &tools,
            &files,
            Path::new("/ws"),
            &options(),
        )
        .await;
        let graph = graph.unwrap();
        assert_eq!(keys(&graph), ["<root>", "a@1.0", TOOLS, "platforms@1.0.0"]);
        assert_eq!(
            deps(&graph, "<root>"),
            ["a=a@1.0", &format!("bazel_tools={TOOLS}")]
        );
        assert_eq!(deps(&graph, "a@1.0"), [format!("bazel_tools={TOOLS}")]);
        // But `bazel_tools` doesn't depend on itself.
        assert_eq!(deps(&graph, TOOLS), ["platforms=platforms@1.0.0"]);

        // Like Bazel's, it has no version, and its repository has its name.
        let tools = graph.module(&ModuleKey::bazel_tools()).unwrap();
        assert!(tools.file.version.is_empty());
        assert_eq!(graph.canonical_repo_name(&tools.key), Some("bazel_tools"));
        // Razel has its files, so that no repository rule defines its repository.
        assert!(matches!(tools.source, ModuleSource::Builtin));
        assert_eq!(graph.repo_spec(&tools.key).await.unwrap(), None);

        // No registry is asked for it, or whether it was yanked, and each `MODULE.bazel` file
        // is read once.
        let requests = http.requests();
        assert!(
            requests.iter().all(|url| !url.contains("bazel_tools")),
            "{requests:?}"
        );
        let module_files = requests
            .iter()
            .filter(|url| url.ends_with("MODULE.bazel"))
            .count();
        assert_eq!(module_files, 2, "{requests:?}");
    }

    #[tokio::test]
    async fn bazel_tools_is_built_in_unless_an_override_names_a_version() {
        let resolve = |root: &'static str, options: ResolutionOptions| async move {
            let (graph, _) = resolve_files(root, &[], Path::new("/ws"), &options).await;
            graph.map(|graph| {
                let tools = graph.module(&ModuleKey::bazel_tools()).unwrap();
                assert!(matches!(tools.source, ModuleSource::Builtin));
                keys(&graph)
            })
        };

        // Like Bazel, the built-in module is the one that an override with a repository gets:
        // there is no directory `elsewhere`.
        let local = "local_path_override(module_name = 'bazel_tools', path = 'elsewhere')";
        assert_eq!(resolve(local, options()).await.unwrap(), ["<root>", TOOLS]);
        let flag = ResolutionOptions {
            module_overrides: vec![("bazel_tools".to_owned(), "elsewhere".into())],
            ..options()
        };
        assert_eq!(resolve("", flag).await.unwrap(), ["<root>", TOOLS]);

        // An override with a version looks for that version in a registry, as in Bazel.
        let pinned = "single_version_override(module_name = 'bazel_tools', version = '1.0')";
        assert_eq!(
            format!("{:#}", resolve(pinned, options()).await.unwrap_err()),
            "in module dependency chain <root> -> bazel_tools@1.0: module bazel_tools@1.0 not \
             found in registries:\n* \
             https://registry.example/modules/bazel_tools/1.0/MODULE.bazel: not found"
        );
        let unpinned = "single_version_override(module_name = 'bazel_tools')";
        assert_eq!(
            format!("{:#}", resolve(unpinned, options()).await.unwrap_err()),
            "in module dependency chain <root> -> bazel_tools@_: bad bazel_dep on module \
             'bazel_tools' with no version. Did you forget to specify a version, or a \
             non-registry override?"
        );

        // A module can't depend on it under another name. Bazel crashes on this.
        let renamed = "bazel_dep(name = 'bazel_tools', version = '1.0', repo_name = 'tools')";
        assert_eq!(
            format!("{:#}", resolve(renamed, options()).await.unwrap_err()),
            "<root> depends on bazel_tools@_ at least twice (with repo names bazel_tools and \
             tools). Consider adding a multiple_version_override if you want to depend on \
             multiple versions of bazel_tools simultaneously"
        );
    }

    #[tokio::test]
    async fn bazel_tools_must_declare_its_name() {
        let http = Arc::new(crate::http_cache::testing::FakeHttp::default());
        let root = Arc::new(
            crate::bazel::bzlmod::module_file::testing::eval_root("")
                .await
                .unwrap(),
        );
        let key = ModuleKey::bazel_tools();
        let tools = crate::bazel::bzlmod::module_file::testing::eval_with_files(
            &key,
            "module(name = 'other_tools')",
            [],
            true,
        )
        .await
        .unwrap();
        let error = resolve(&root, &Arc::new(tools), Path::new("/ws"), http, &options())
            .await
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "in module dependency chain <root> -> bazel_tools@_: the MODULE.bazel file of \
             bazel_tools@_ declares a different name (other_tools)"
        );
    }

    #[tokio::test]
    async fn reports_modules_that_no_registry_has() {
        let (graph, _) = resolve_with(
            &dep("a", "1.0"),
            [("a@1.0", dep("missing", "2.0").as_str())],
            &ResolutionOptions {
                registries: vec![REGISTRY.to_owned(), "https://second.example/".to_owned()],
                ..ResolutionOptions::default()
            },
        )
        .await;
        assert_eq!(
            format!("{:#}", graph.unwrap_err()),
            "in module dependency chain <root> -> a@1.0 -> missing@2.0: module missing@2.0 not \
             found in registries:\n\
             * https://registry.example/modules/missing/2.0/MODULE.bazel: not found\n\
             * https://second.example/modules/missing/2.0/MODULE.bazel: not found"
        );

        let message = error(&dep("a", ""), []).await;
        assert!(
            message.contains(
                "bad bazel_dep on module 'a' with no version. Did you forget to specify a \
                 version, or a non-registry override?"
            ),
            "{message}"
        );
    }

    #[tokio::test]
    async fn registry_urls_are_checked_first() {
        // No module is looked for in the second registry, or at all.
        let options = ResolutionOptions {
            registries: vec![REGISTRY.to_owned(), "file:///my registry".to_owned()],
            ..ResolutionOptions::default()
        };
        let (graph, http) = resolve_files("", &[], Path::new("/ws"), &options).await;
        assert_eq!(
            format!("{:#}", graph.unwrap_err()),
            "Invalid registry URL: file:///my registry: Illegal character in path at index 10: \
             file:///my registry"
        );
        assert_eq!(http.requests(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn registries_are_tried_in_order() {
        let mut files = registry_files([("a@1.0", "")]);
        files.push((
            "https://second.example/modules/b/1.0/MODULE.bazel".to_owned(),
            "module(name = 'b', version = '1.0')".to_owned(),
        ));
        files.push((
            "https://second.example/modules/a/1.0/MODULE.bazel".to_owned(),
            "module(name = 'a', version = '1.0')\nfail('the first registry has it')".to_owned(),
        ));
        let options = ResolutionOptions {
            registries: vec![REGISTRY.to_owned(), "https://second.example".to_owned()],
            ..ResolutionOptions::default()
        };
        let root = dep("a", "1.0") + &dep("b", "1.0");
        let (graph, _) = resolve_files(&root, &files, Path::new("/ws"), &options).await;
        let graph = graph.unwrap();
        let source = |name: &str| match &graph.module(&graph.root().deps[name]).unwrap().source {
            ModuleSource::Registry { registry, .. } => registry.url().to_owned(),
            source => panic!("{source:?}"),
        };
        assert_eq!(source("a"), REGISTRY);
        assert_eq!(source("b"), "https://second.example");
    }

    #[tokio::test]
    async fn module_files_must_declare_their_module() {
        for (file, message) in [
            (
                "module(name = 'b', version = '1.0')",
                "the MODULE.bazel file of a@1.0 declares a different name (b)",
            ),
            (
                "module(name = 'a', version = '1.1')",
                "the MODULE.bazel file of a@1.0 declares a different version (1.1)",
            ),
            (
                "module(name = 'a', version = '1.0')\nfail('boom')",
                "in module dependency chain <root> -> a@1.0: error executing MODULE.bazel file \
                 for a@1.0",
            ),
        ] {
            let error = error(&dep("a", "1.0"), [("a@1.0", file)]).await;
            assert!(error.contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn dev_dependencies_of_other_modules_are_ignored() {
        let root =
            dep("a", "1.0") + "bazel_dep(name = 'dev', version = '1.0', dev_dependency = True)";
        // No registry has the module that A needs for its own development.
        let a = "bazel_dep(name = 'a_dev', version = '1.0', dev_dependency = True)";
        let graph = resolve_ok(&root, [("a@1.0", a), ("dev@1.0", "")]).await;
        assert_eq!(keys(&graph), ["<root>", "a@1.0", "dev@1.0", TOOLS]);

        // With --ignore_dev_dependency, the root module has none either.
        let files = registry_files([("a@1.0", a)]);
        let http = Arc::new(crate::http_cache::testing::FakeHttp::new(
            files
                .iter()
                .map(|(url, content)| (url.as_str(), content.as_str())),
        ));
        let root = crate::bazel::bzlmod::module_file::testing::eval_with_files(
            &ModuleKey::ROOT,
            &root,
            [],
            true,
        )
        .await
        .unwrap();
        let tools = crate::bazel::bzlmod::module_file::testing::bazel_tools("").await;
        let graph = resolve(&Arc::new(root), &tools, Path::new("/ws"), http, &options())
            .await
            .unwrap();
        assert_eq!(keys(&graph), ["<root>", "a@1.0", TOOLS]);
    }

    #[tokio::test]
    async fn dependencies_without_a_repo_name_only_raise_versions() {
        // A asks for at least 2.0 of B and of C, if something depends on them at all.
        let a = "bazel_dep(name = 'b', version = '2.0', repo_name = None)\n\
                 bazel_dep(name = 'c', version = '2.0', repo_name = None)";
        let graph = resolve_ok(
            &(dep("a", "1.0") + &dep("b", "1.0")),
            [
                ("a@1.0", a),
                ("b@1.0", ""),
                ("b@2.0", dep("d", "1.0").as_str()),
                ("d@1.0", ""),
            ],
        )
        .await;
        // B is raised, and nothing reads C, which no registry has.
        assert_eq!(keys(&graph), ["<root>", "a@1.0", "b@2.0", TOOLS, "d@1.0"]);
        assert_eq!(deps(&graph, "a@1.0"), [format!("bazel_tools={TOOLS}")]);
        assert_eq!(
            graph.warnings(),
            [
                "For repository 'b', the root module requires module version b@1.0, but got \
                 b@2.0 in the resolved dependency graph. Please update the version in your \
                 MODULE.bazel or set --check_direct_dependencies=off"
            ]
        );

        // A module isn't kept for such a dependency alone: here B is found through D@1.0,
        // which is gone once D is selected at 2.0.
        let graph = resolve_ok(
            &(dep("a", "1.0") + &dep("d", "2.0") + &dep("e", "1.0")),
            [
                (
                    "a@1.0",
                    "bazel_dep(name = 'b', version = '2.0', repo_name = None)",
                ),
                ("d@1.0", dep("b", "1.0").as_str()),
                ("d@2.0", ""),
                ("e@1.0", &dep("d", "1.0")),
                ("b@1.0", ""),
                ("b@2.0", ""),
            ],
        )
        .await;
        assert_eq!(keys(&graph), ["<root>", "a@1.0", "d@2.0", "e@1.0", TOOLS]);
        assert!(
            graph
                .discovered()
                .keys()
                .any(|key| key.to_string() == "b@2.0")
        );
    }

    #[tokio::test]
    async fn single_version_overrides_pin_versions_and_registries() {
        let mut files = registry_files([
            ("a@1.0", dep("b", "1.0").as_str()),
            ("b@1.5", &dep("c", "1.0")),
        ]);
        files.push((
            "https://pinned.example/modules/c/3.0/MODULE.bazel".to_owned(),
            "module(name = 'c', version = '3.0')".to_owned(),
        ));
        let root = dep("a", "1.0")
            + &dep("b", "1.0")
            + "single_version_override(module_name = 'b', version = '1.5')\n\
               single_version_override(module_name = 'c', version = '3.0', registry = \
               'https://pinned.example', patch_strip = 1)";
        let (graph, http) = resolve_files(&root, &files, Path::new("/ws"), &options()).await;
        let graph = graph.unwrap();
        assert_eq!(keys(&graph), ["<root>", "a@1.0", "b@1.5", TOOLS, "c@3.0"]);
        // The root module knows of the versions that it overrides.
        assert!(graph.warnings().is_empty(), "{:?}", graph.warnings());
        assert_eq!(
            graph.discovered()[&ModuleKey::ROOT].original_deps["b"].to_string(),
            "b@1.0"
        );
        // Only the override's registry is asked for the module.
        assert!(
            !http
                .requests()
                .iter()
                .any(|url| url.starts_with(REGISTRY) && url.contains("/c/"))
        );
        assert_eq!(graph.overrides().len(), 2);
    }

    #[tokio::test]
    async fn overrides_must_make_sense() {
        let message = error(
            &(dep("b", "2.0") + "single_version_override(module_name = 'b', version = '1.0')"),
            [],
        )
        .await;
        assert_eq!(
            message,
            "module 'b' is overridden to use version '1.0', which is lower than the version \
             '2.0' requested by the root module"
        );

        let message = error(
            "module(name = 'root')\n\
             single_version_override(module_name = 'root', version = '1.0')",
            [],
        )
        .await;
        assert!(
            message.starts_with("invalid override for the root module found"),
            "{message}"
        );

        let message = error(
            &(dep("a", "1.0")
                + "single_version_override(module_name = 'ghost', version = '1.0')\n\
                   single_version_override(module_name = 'spirit')"),
            [("a@1.0", "")],
        )
        .await;
        assert_eq!(
            message,
            "the root module specifies overrides on nonexistent module(s): ghost, spirit"
        );
    }

    #[tokio::test]
    async fn multiple_version_overrides_keep_several_versions() {
        let root = "bazel_dep(name = 'a', version = '1.0', repo_name = 'a1')\n\
                    bazel_dep(name = 'a', version = '2.0', repo_name = 'a2')\n\
                    bazel_dep(name = 'b', version = '1.0')\n\
                    multiple_version_override(module_name = 'a', versions = ['1.3', '2.0'])";
        let modules = [
            ("a@1.0", ""),
            ("a@1.3", ""),
            ("a@2.0", ""),
            ("b@1.0", "bazel_dep(name = 'a', version = '1.3')"),
        ];
        let graph = resolve_ok(root, modules).await;
        // 1.0 is raised to 1.3, the lowest allowed version that isn't lower.
        assert_eq!(keys(&graph), ["<root>", "a@1.3", "a@2.0", "b@1.0", TOOLS]);
        assert_eq!(deps(&graph, "<root>")[..2], ["a1=a@1.3", "a2=a@2.0"]);
        // With several versions of a module, their repositories have the versions.
        let mapping = graph.repo_mapping(&ModuleKey::ROOT).unwrap();
        assert_eq!(mapping["a1"], "a+1.3");
        assert_eq!(mapping["a2"], "a+2.0");
        assert_eq!(mapping["b"], "b+");
        assert_eq!(
            graph.module_of_repo("a+2.0").unwrap().key.to_string(),
            "a@2.0"
        );
        assert!(graph.module_of_repo("a+").is_none());

        let message = error(
            "bazel_dep(name = 'a', version = '1.0')\n\
             multiple_version_override(module_name = 'a', versions = ['1.0', '9.0'])",
            modules,
        )
        .await;
        assert_eq!(
            message,
            "multiple_version_override for module a contains version 9.0, but it doesn't exist \
             in the dependency graph"
        );

        let message = error(
            "bazel_dep(name = 'a', version = '1.0', repo_name = 'a1')\n\
             bazel_dep(name = 'a', version = '1.3', repo_name = 'a2')\n\
             bazel_dep(name = 'a', version = '2.0', repo_name = 'a3')\n\
             multiple_version_override(module_name = 'a', versions = ['1.0', '1.3'])",
            modules,
        )
        .await;
        assert_eq!(
            message,
            "<root> depends on a@2.0 which is not allowed by the multiple_version_override on a, \
             which allows only [1.0, 1.3]"
        );
    }

    #[tokio::test]
    async fn a_module_may_not_depend_on_a_module_twice() {
        let message = error(
            "bazel_dep(name = 'a', version = '1.0', repo_name = 'a1')\n\
             bazel_dep(name = 'a', version = '2.0', repo_name = 'a2')",
            [("a@1.0", ""), ("a@2.0", "")],
        )
        .await;
        assert_eq!(
            message,
            "<root> depends on a@2.0 at least twice (with repo names a2 and a1). Consider adding \
             a multiple_version_override if you want to depend on multiple versions of a \
             simultaneously"
        );
    }

    #[tokio::test]
    async fn local_path_overrides_read_local_modules() {
        let temp = assert_fs::TempDir::new().unwrap();
        temp.child("local/MODULE.bazel")
            .write_str(
                "module(name = 'local', version = '0.0.1')\n\
                 bazel_dep(name = 'a', version = '1.0')\n\
                 bazel_dep(name = 'dev', version = '1.0', dev_dependency = True)\n\
                 include('//:extra.MODULE.bazel')",
            )
            .unwrap();
        temp.child("local/extra.MODULE.bazel")
            .write_str("bazel_dep(name = 'b', version = '1.0')")
            .unwrap();
        temp.child("flag/MODULE.bazel")
            .write_str("module(name = 'flagged')")
            .unwrap();
        let files = registry_files([("a@1.0", ""), ("b@1.0", "")]);
        let flagged = |name: &str| ResolutionOptions {
            module_overrides: vec![(name.to_owned(), temp.path().join("flag"))],
            ..options()
        };

        let root = "bazel_dep(name = 'local', version = '5.0')\n\
                    bazel_dep(name = 'flagged', version = '1.0')\n\
                    local_path_override(module_name = 'local', path = 'local')";
        let (graph, _) = resolve_files(root, &files, temp.path(), &flagged("flagged")).await;
        let graph = graph.unwrap();
        // An overridden module has no version, whatever it declares or is asked for.
        assert_eq!(
            keys(&graph),
            ["<root>", "local@_", "flagged@_", TOOLS, "a@1.0", "b@1.0"]
        );
        assert!(graph.warnings().is_empty(), "{:?}", graph.warnings());
        let local = graph.module(&graph.root().deps["local"]).unwrap();
        assert_eq!(local.file.version.as_str(), "0.0.1");
        assert_eq!(graph.canonical_repo_name(&local.key), Some("local+"));
        let spec = graph.repo_spec(&local.key).await.unwrap().unwrap();
        assert_eq!(spec.rule, "local_repository");
        assert_eq!(spec.attribute("path"), Some(&AttrValue::string("local")));

        // The flag wins over the root module's override.
        let root = "bazel_dep(name = 'local', version = '5.0')\n\
                    local_path_override(module_name = 'local', path = 'local')";
        let (graph, _) = resolve_files(root, &files, temp.path(), &flagged("local")).await;
        let error = format!("{:#}", graph.unwrap_err());
        assert!(
            error.contains("the MODULE.bazel file of local@_ declares a different name (flagged)"),
            "{error}"
        );

        // Other repositories would have to be fetched.
        let root = "bazel_dep(name = 'remote', version = '1.0')\n\
                    git_override(module_name = 'remote', remote = 'https://example.com/r.git')";
        let (graph, _) = resolve_files(root, &files, temp.path(), &options()).await;
        assert_eq!(
            format!("{:#}", graph.unwrap_err()),
            "in module dependency chain <root> -> remote@_: razel can't fetch repositories \
             yet, so it can't read the MODULE.bazel file of module 'remote', which the root \
             module overrides with git_repository"
        );

        let root = "bazel_dep(name = 'gone')\n\
                    local_path_override(module_name = 'gone', path = 'gone')";
        let (graph, _) = resolve_files(root, &files, temp.path(), &options()).await;
        let error = format!("{:#}", graph.unwrap_err());
        let expected = format!(
            "MODULE.bazel expected but not found at {}",
            temp.path().join("gone/MODULE.bazel").display()
        );
        assert!(error.contains(&expected), "{error}");
    }

    #[tokio::test]
    async fn a_dependency_on_the_root_module_is_on_the_workspace() {
        let graph = resolve_ok(
            &("module(name = 'root', version = '1.0')\n".to_owned() + &dep("a", "1.0")),
            [("a@1.0", dep("root", "0.5").as_str())],
        )
        .await;
        assert_eq!(keys(&graph), ["<root>", "a@1.0", TOOLS]);
        assert_eq!(deps(&graph, "a@1.0")[0], "root=<root>");
        let a = graph.root().deps["a"].clone();
        assert_eq!(graph.repo_mapping(&a).unwrap()["root"], "");
    }

    #[tokio::test]
    async fn checks_direct_dependencies() {
        let root = dep("a", "1.0") + &dep("b", "1.0");
        let modules = [
            ("a@1.0", ""),
            ("a@1.1", ""),
            ("b@1.0", "bazel_dep(name = 'a', version = '1.1')"),
        ];
        let mismatch = "For repository 'a', the root module requires module version a@1.0, but \
                        got a@1.1 in the resolved dependency graph. Please update the version in \
                        your MODULE.bazel or set --check_direct_dependencies=off";
        for (mode, warnings) in [
            (CheckMode::Warning, vec![mismatch]),
            (CheckMode::Off, vec![]),
        ] {
            let options = ResolutionOptions {
                check_direct_dependencies: mode,
                ..options()
            };
            let (graph, _) = resolve_with(&root, modules, &options).await;
            assert_eq!(graph.unwrap().warnings(), warnings, "{mode:?}");
        }
        let options = ResolutionOptions {
            check_direct_dependencies: CheckMode::Error,
            ..options()
        };
        let (graph, _) = resolve_with(&root, modules, &options).await;
        assert_eq!(
            graph.unwrap_err().to_string(),
            format!("{mismatch}\nDirect dependency check failed.")
        );
    }

    #[tokio::test]
    async fn checks_bazel_compatibility() {
        let root = dep("old", "1.0");
        let old = "module(name = 'old', version = '1.0', bazel_compatibility = ['>=6.0.0', \
                   '<9.0.0'])";
        let modules = [("old@1.0", old)];
        let message = "Bazel version 9.3.3 is not compatible with module \"old@1.0\" \
                       (bazel_compatibility: [>=6.0.0, <9.0.0])";
        let (graph, _) = resolve_with(&root, modules, &options()).await;
        assert_eq!(
            graph.unwrap_err().to_string(),
            format!("{message}\nBazel compatibility check failed")
        );
        for (mode, warnings) in [
            (CheckMode::Warning, vec![message]),
            (CheckMode::Off, vec![]),
        ] {
            let options = ResolutionOptions {
                check_bazel_compatibility: mode,
                ..options()
            };
            let (graph, _) = resolve_with(&root, modules, &options).await;
            assert_eq!(graph.unwrap().warnings(), warnings, "{mode:?}");
        }

        // A version that wasn't selected doesn't matter.
        let graph = resolve_ok(
            &(dep("old", "1.0") + &dep("new", "1.0")),
            [
                ("old@1.0", old),
                ("old@2.0", ""),
                ("new@1.0", dep("old", "2.0").as_str()),
            ],
        )
        .await;
        assert_eq!(graph.warnings().len(), 1);
        assert!(graph.warnings()[0].starts_with("For repository 'old'"));
    }

    #[test]
    fn compares_bazel_versions() {
        for (constraint, compatible) in [
            (">=9.3.3", true),
            (">=9.3.4", false),
            (">=10.0.0", false),
            (">9.3.3", false),
            (">9.3.2", true),
            ("<=9.3.3", true),
            ("<=9.3.2", false),
            ("<9.3.3", false),
            ("<9.10.0", true),
            ("-9.3.3", false),
            ("-9.3.2", true),
        ] {
            assert_eq!(bazel_is_compatible(constraint), compatible, "{constraint}");
        }
    }

    #[tokio::test]
    async fn rejects_yanked_versions() {
        let root = dep("a", "1.0") + &dep("b", "1.0");
        let metadata = format!("{REGISTRY}/modules/a/metadata.json");
        let mut files = registry_files([("a@1.0", ""), ("b@1.0", "")]);
        files.push((
            metadata.clone(),
            r#"{"yanked_versions": {"1.0": "it eats data", "0.9": "old"}}"#.to_owned(),
        ));
        files.push((
            format!("{REGISTRY}/modules/b/metadata.json"),
            "not json".to_owned(),
        ));
        let allowing = |allow: &[&str]| ResolutionOptions {
            allow_yanked_versions: allow.iter().map(|allow| (*allow).to_owned()).collect(),
            ..options()
        };

        let (graph, _) = resolve_files(&root, &files, Path::new("/ws"), &allowing(&[])).await;
        assert_eq!(
            graph.unwrap_err().to_string(),
            "Yanked version detected in your resolved dependency graph: a@1.0, for the reason: \
             it eats data.\nYanked versions may contain serious vulnerabilities and should not \
             be used. To fix this, use a bazel_dep on a newer version of this module. To \
             continue using this version, allow it using the --allow_yanked_versions flag or \
             the BZLMOD_ALLOW_YANKED_VERSIONS env variable."
        );

        // A registry that can't say what was yanked is only warned about.
        let options = allowing(&["c@1.0,a@1.0"]);
        let (graph, _) = resolve_files(&root, &files, Path::new("/ws"), &options).await;
        let graph = graph.unwrap();
        assert_eq!(graph.warnings().len(), 1);
        assert!(
            graph.warnings()[0].starts_with(
                "Could not read metadata file for module b from registry \
                 https://registry.example: Unable to parse json at url \
                 https://registry.example/modules/b/metadata.json"
            ),
            "{:?}",
            graph.warnings()
        );

        // With `all`, the registries aren't asked.
        let options = allowing(&["x@1.0", "all"]);
        let (graph, http) = resolve_files(&root, &files, Path::new("/ws"), &options).await;
        assert!(graph.unwrap().warnings().is_empty());
        assert!(!http.requests().contains(&metadata));

        for (allow, message) in [
            (
                "a",
                "module versions must be of the form '<module name>@<version>'",
            ),
            ("A@1.0", "invalid module name 'A'"),
            ("a@1_0", "invalid version specified for module: 1_0"),
        ] {
            let options = allowing(&[allow]);
            let (graph, _) = resolve_files(&root, &files, Path::new("/ws"), &options).await;
            let error = graph.unwrap_err().to_string();
            assert!(
                error.starts_with(&format!(
                    "Parsing command line flag --allow_yanked_versions={allow} failed, "
                )) && error.contains(message),
                "{error}"
            );
        }

        // The environment allows versions too.
        let from_env = |value: &str| ResolutionOptions {
            allow_yanked_versions_env: Some(value.to_owned()),
            ..self::options()
        };
        let (graph, _) = resolve_files(&root, &files, Path::new("/ws"), &from_env("a@1.0")).await;
        assert!(graph.is_ok());
        let (graph, _) = resolve_files(&root, &files, Path::new("/ws"), &from_env("a")).await;
        let error = graph.unwrap_err().to_string();
        assert!(
            error.starts_with(
                "Parsing environment variable BZLMOD_ALLOW_YANKED_VERSIONS=a failed, "
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn repo_specs_are_read_on_demand() {
        let source = format!("{REGISTRY}/modules/a/1.0/source.json");
        let mut files = registry_files([("a@1.0", ""), ("b@1.0", "")]);
        files.push((
            source.clone(),
            r#"{"url": "https://example.com/a.zip", "integrity": "sha256-a"}"#.to_owned(),
        ));
        let root = dep("a", "1.0")
            + &dep("b", "1.0")
            + "single_version_override(module_name = 'a', patches = ['//:a.patch'], \
               patch_cmds = ['true'], patch_strip = 2)";
        let (graph, http) = resolve_files(&root, &files, Path::new("/ws"), &options()).await;
        let graph = graph.unwrap();
        // Resolution doesn't read where the sources are.
        assert!(
            !http
                .requests()
                .iter()
                .any(|url| url.ends_with("source.json"))
        );
        assert_eq!(graph.warnings().len(), 1);
        assert!(graph.warnings()[0].contains("razel doesn't apply patches yet"));

        let a = graph.root().deps["a"].clone();
        let spec = graph.repo_spec(&a).await.unwrap().unwrap();
        assert_eq!(spec.rule, "http_archive");
        assert_eq!(
            spec.attribute("urls"),
            Some(&AttrValue::strings(["https://example.com/a.zip"]))
        );
        // The root module's override patches the module.
        assert_eq!(
            spec.attribute("patches"),
            Some(&AttrValue::strings(["//:a.patch"]))
        );
        assert_eq!(
            spec.attribute("patch_cmds"),
            Some(&AttrValue::strings(["true"]))
        );
        assert_eq!(
            spec.attribute("patch_args"),
            Some(&AttrValue::strings(["-p2"]))
        );

        // What was read is kept.
        graph.repo_spec(&a).await.unwrap();
        let requests = http.requests();
        assert_eq!(requests.iter().filter(|url| **url == source).count(), 1);

        assert_eq!(graph.repo_spec(&ModuleKey::ROOT).await.unwrap(), None);
        let b = graph.root().deps["b"].clone();
        let error = graph.repo_spec(&b).await.unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "Unable to get module repo spec for b@1.0 from registry: Module b@1.0's source.json \
             not found in registry https://registry.example"
        );
    }
}
