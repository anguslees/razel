//! The `mod` command: questions about the modules that the workspace depends on.
//!
//! The subcommands, their options and their output are Bazel's. Like Bazel, the command first
//! resolves the modules, then draws the part of the dependency graph that was asked for.
//!
//! Razel doesn't evaluate module extensions or fetch repositories yet, so what takes those is
//! refused: `show_extension`, `tidy`, `--extension_info=all`, and the repositories that
//! extensions generate.
//!
//! See <https://bazel.build/external/mod-command>.

use crate::bazel::InvocationOptions;
use crate::bazel::bzlmod::graph::{ExtensionId, ModuleGraph, ModuleSource};
use crate::bazel::bzlmod::module_file::{Override, validate_user_repo_name};
use crate::bazel::bzlmod::{BAZEL_TOOLS, BAZEL_VERSION, ModuleKey, Version};
use crate::bazel::label::{ApparentRepo, CanonicalRepo};
use crate::workspace::Workspace;
use clap::{ArgAction, Args, ValueEnum};
use indexmap::{IndexMap, IndexSet};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::Arc;
use tokio::io::{AsyncWrite, AsyncWriteExt};

const SUBCOMMANDS: &str = "(deps, graph, all_paths, path, explain, show_repo, show_extension, \
                           dump_repo_mapping, tidy)";

/// The options and the arguments of `mod`, like Bazel's.
#[derive(Args, Debug)]
pub struct ModArgs {
    /// The modules to start the graph from, separated by commas
    #[arg(long, value_name = "MODULES", default_value = "<root>")]
    from: String,

    /// Explain why modules were resolved to other versions than were asked for
    #[arg(
        long,
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL"
    )]
    verbose: bool,

    /// Include the versions of modules that resolution replaced
    #[arg(
        long = "include_unused",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL"
    )]
    include_unused: bool,

    /// Include the modules that Bazel has built in, which every module depends on
    #[arg(
        long = "include_builtin",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL"
    )]
    include_builtin: bool,

    /// Show the dependencies that make a cycle
    #[arg(
        long,
        require_equals = true,
        default_missing_value = "true",
        default_value_t = true,
        num_args(0..=1),
        action = ArgAction::Set,
        value_name = "BOOL",
        value_parser = crate::bazel::config::parse_bool
    )]
    cycles: bool,
    // Like Bazel, a negated boolean takes no value.
    #[arg(long, hide = true)]
    nocycles: bool,

    /// How much to show of the module extensions that modules use
    #[arg(long = "extension_info", value_enum, default_value_t = ExtensionInfo::Hidden)]
    extension_info: ExtensionInfo,

    /// How deep the graph goes. `explain` shows 1 level and `deps` 2, unless this is given
    #[arg(long, default_value_t = -1, allow_negative_numbers = true)]
    depth: i64,

    /// The characters that draw the graph
    #[arg(long, value_enum, default_value_t = Charset::Utf8)]
    charset: Charset,

    /// The format of the output
    #[arg(long, value_enum, default_value_t = ModOutput::Text)]
    output: ModOutput,

    /// The module in which `@NAME` arguments name repositories
    #[arg(long = "base_module", value_name = "MODULE", default_value = "<root>")]
    base_module: String,

    /// The subcommand, and its arguments
    #[arg(value_name = "SUBCOMMAND [ARGS]")]
    args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ExtensionInfo {
    Hidden,
    Usages,
    Repos,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Charset {
    Utf8,
    Ascii,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ModOutput {
    Text,
    Json,
    Graph,
    #[value(name = "streamed_proto")]
    StreamedProto,
    #[value(name = "streamed_jsonproto")]
    StreamedJsonproto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subcommand {
    Deps,
    Graph,
    AllPaths,
    Path,
    Explain,
    ShowRepo,
    ShowExtension,
    DumpRepoMapping,
    Tidy,
}

impl Subcommand {
    fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "deps" => Self::Deps,
            "graph" => Self::Graph,
            "all_paths" => Self::AllPaths,
            "path" => Self::Path,
            "explain" => Self::Explain,
            "show_repo" => Self::ShowRepo,
            "show_extension" => Self::ShowExtension,
            "dump_repo_mapping" => Self::DumpRepoMapping,
            "tidy" => Self::Tidy,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Deps => "deps",
            Self::Graph => "graph",
            Self::AllPaths => "all_paths",
            Self::Path => "path",
            Self::Explain => "explain",
            Self::ShowRepo => "show_repo",
            Self::ShowExtension => "show_extension",
            Self::DumpRepoMapping => "dump_repo_mapping",
            Self::Tidy => "tidy",
        }
    }
}

/// Why `mod` failed.
#[derive(Debug)]
pub enum ModError {
    /// No subcommand, or one that doesn't exist.
    Subcommand(String),
    /// An argument or an option that makes no sense.
    Argument(String),
    /// Something that razel can't do yet.
    Unsupported(String),
    NotInWorkspace(std::io::Error),
    Environment(std::io::Error),
    /// The modules couldn't be resolved.
    Resolution(anyhow::Error),
    Output(std::io::Error),
}

impl fmt::Display for ModError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Subcommand(message) | Self::Unsupported(message) => formatter.write_str(message),
            Self::Argument(message) => {
                let period = if message.ends_with('.') { "" } else { "." };
                write!(
                    formatter,
                    "{message}{period} Type 'razel help mod' for syntax and help."
                )
            }
            Self::NotInWorkspace(error) | Self::Environment(error) | Self::Output(error) => {
                error.fmt(formatter)
            }
            Self::Resolution(error) => write!(formatter, "{error:#}"),
        }
    }
}

impl std::error::Error for ModError {}

/// Why resolution selected another module than the one that a module asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    /// The module that was asked for is the one that was selected.
    Original,
    MinimalVersionSelection,
    SingleVersionOverride,
    MultipleVersionOverride,
    NonRegistryOverride,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::MinimalVersionSelection => "minimal_version_selection",
            Self::SingleVersionOverride => "single_version_override",
            Self::MultipleVersionOverride => "multiple_version_override",
            Self::NonRegistryOverride => "non_registry_override",
        }
    }

    /// The label of the reason on an edge of a Graphviz graph.
    fn label(self) -> &'static str {
        match self {
            Self::Original => "",
            Self::MinimalVersionSelection => "MVS",
            Self::SingleVersionOverride => "SVO",
            Self::MultipleVersionOverride => "MVO",
            Self::NonRegistryOverride => "NRO",
        }
    }
}

/// A module as `mod` shows it: one that was discovered, or one that a module asks for but an
/// override replaced before it was read.
#[derive(Debug, Default)]
struct Inspected {
    /// The name and the version that the module declares, or those of its key if its
    /// `MODULE.bazel` file wasn't read.
    name: String,
    version: Version,
    /// The selected modules that the module depends on, by repository name.
    deps: IndexMap<String, ModuleKey>,
    /// The modules that the module asks for and that weren't selected, by repository name.
    unused_deps: IndexMap<String, ModuleKey>,
    reasons: HashMap<String, Reason>,
    /// A selected module depends on the module.
    has_dependants: bool,
    /// The modules whose `MODULE.bazel` files ask for exactly this module.
    original_dependants: IndexSet<ModuleKey>,
}

/// How a module of the result depends on another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Edge {
    /// The dependency's own dependencies are shown under it here, not elsewhere.
    expanded: bool,
    /// The module depends on the dependency through modules that aren't shown.
    indirect: bool,
    /// The dependency is one of the modules that lead to this one.
    cycle: bool,
}

impl Edge {
    /// A dependency whose own dependencies are shown under it.
    const EXPANDED: Edge = Edge {
        expanded: true,
        indirect: false,
        cycle: false,
    };
}

/// A module that a search of the graph found, with the dependencies that it found from it.
#[derive(Clone, Debug, Default)]
struct ResultNode {
    /// The module is one that the user asked for the paths to.
    target: bool,
    children: IndexSet<(ModuleKey, Edge)>,
}

impl ResultNode {
    fn add(&mut self, key: ModuleKey, expanded: bool, indirect: bool) {
        let edge = Edge {
            expanded,
            indirect,
            cycle: false,
        };
        self.children.insert((key, edge));
    }

    /// The children in the order of their keys, each one once.
    fn by_key(&self) -> Vec<(&ModuleKey, Edge)> {
        let mut children = self.children.iter().collect::<Vec<_>>();
        children.sort_by_key(|(key, _)| key);
        children.dedup_by_key(|(key, _)| key);
        children
            .into_iter()
            .map(|(key, edge)| (key, *edge))
            .collect()
    }
}

/// A module where the result shows it: under a module that depends on it, or at the top for
/// the root module.
///
/// The result shows a module under each module that depends on it, so that it is a tree of
/// these. What is under a module depends on where the module is: a dependency is a cycle only
/// under the modules that lead to it. The tree has no cycle, as each occurrence owns those
/// under it.
#[derive(Clone, Debug)]
struct Occurrence<'k> {
    key: &'k ModuleKey,
    /// How the module above depends on this one.
    edge: Edge,
    /// The module is one that the user asked for the paths to.
    target: bool,
    children: Vec<Occurrence<'k>>,
}

impl<'k> Occurrence<'k> {
    fn new(key: &'k ModuleKey, edge: Edge, target: bool) -> Self {
        Self {
            key,
            edge,
            target,
            children: Vec::new(),
        }
    }

    /// Shows `child` under this module, unless the module of `child` is under it already by
    /// the same kind of dependency.
    fn add(&mut self, child: Occurrence<'k>) {
        let shown = |shown: &Occurrence<'_>| shown.key == child.key && shown.edge == child.edge;
        if !self.children.iter().any(shown) {
            self.children.push(child);
        }
    }

    /// The children in the order that Bazel shows them: cycles, then modules that are expanded
    /// elsewhere, then direct before indirect dependencies.
    fn children_by_edge_type(&self) -> Vec<&Occurrence<'k>> {
        let mut children = self.children.iter().collect::<Vec<_>>();
        children.sort_by_key(|&child| {
            let edge = child.edge;
            (Reverse(edge.cycle), edge.expanded, edge.indirect, child.key)
        });
        children
    }

    /// Calls `visit` with this occurrence, and with each one under it.
    fn for_each<'t>(&'t self, visit: &mut impl FnMut(&'t Occurrence<'k>)) {
        visit(self);
        for child in &self.children {
            child.for_each(visit);
        }
    }

    /// The modules that the tree shows.
    fn modules(&self) -> BTreeSet<&'k ModuleKey> {
        let mut modules = BTreeSet::new();
        self.for_each(&mut |occurrence| {
            modules.insert(occurrence.key);
        });
        modules
    }
}

/// The repositories that the modules of a result import from each extension, with the modules
/// that import each one.
type ExtensionImports = BTreeMap<ExtensionId, BTreeMap<String, BTreeSet<ModuleKey>>>;

/// A module argument, such as `rules_cc@0.2.17`.
#[derive(Debug, PartialEq, Eq)]
enum ModuleArg {
    Specific(ModuleKey),
    AllVersions(String),
    /// `@NAME`: the module whose repository the base module calls `NAME`.
    Apparent(ApparentRepo<'static>),
    /// `@@NAME`: the module whose repository has the canonical name `NAME`.
    Canonical(CanonicalRepo<'static>),
}

fn valid_canonical_repo_name(name: &str) -> Result<(), String> {
    let valid = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid repository name '{name}': repo names may contain only A-Z, a-z, 0-9, '-', \
             '_', '.' and '+'"
        ))
    }
}

impl ModuleArg {
    fn parse(arg: &str) -> Result<Self, String> {
        let invalid = |reason: String| format!("invalid argument '{arg}': {reason}");
        if arg.eq_ignore_ascii_case("<root>") {
            return Ok(Self::Specific(ModuleKey::ROOT));
        }
        if let Some(name) = arg.strip_prefix("@@") {
            valid_canonical_repo_name(name).map_err(invalid)?;
            return Ok(Self::Canonical(CanonicalRepo::new(name.to_owned())));
        }
        if let Some(name) = arg.strip_prefix('@') {
            validate_user_repo_name(name).map_err(invalid)?;
            return Ok(Self::Apparent(ApparentRepo::new(name.to_owned())));
        }
        let Some((name, version)) = arg.split_once('@') else {
            return Ok(Self::AllVersions(arg.to_owned()));
        };
        let version = match version {
            "" => return Err(invalid("use _ for the empty version".to_owned())),
            "_" => Version::EMPTY,
            version => Version::parse(version).map_err(|error| invalid(error.to_string()))?,
        };
        Ok(Self::Specific(ModuleKey::new(name, version)))
    }
}

impl fmt::Display for ModuleArg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Specific(key) => key.fmt(formatter),
            Self::AllVersions(name) => formatter.write_str(name),
            Self::Apparent(repo) => repo.fmt(formatter),
            Self::Canonical(repo) => repo.fmt(formatter),
        }
    }
}

fn list(keys: impl IntoIterator<Item = impl fmt::Display>) -> String {
    let keys = keys.into_iter().map(|key| key.to_string());
    format!("[{}]", keys.collect::<Vec<_>>().join(", "))
}

struct Executor<'a> {
    graph: &'a ModuleGraph,
    args: &'a ModArgs,
    nodes: IndexMap<ModuleKey, Inspected>,
    /// The modules by the names that they declare.
    index: HashMap<String, BTreeSet<ModuleKey>>,
    depth: i64,
}

impl<'a> Executor<'a> {
    fn new(graph: &'a ModuleGraph, args: &'a ModArgs, subcommand: Subcommand) -> Self {
        let mut nodes = IndexMap::<ModuleKey, Inspected>::new();
        let discovered = graph.discovered();
        // A module that wasn't read is known by its key alone.
        fn node<'n>(
            nodes: &'n mut IndexMap<ModuleKey, Inspected>,
            key: &ModuleKey,
        ) -> &'n mut Inspected {
            nodes.entry(key.clone()).or_insert_with(|| Inspected {
                name: key.name.clone(),
                version: key.version.clone(),
                ..Inspected::default()
            })
        }
        for (parent_key, parent) in discovered {
            let used = graph.module(parent_key).is_some();
            for key in [parent_key]
                .into_iter()
                .chain(parent.deps.values())
                .chain(parent.original_deps.values())
            {
                let inspected = node(&mut nodes, key);
                if let Some(module) = discovered.get(key) {
                    inspected.name = module.name.clone();
                    inspected.version = module.version.clone();
                }
            }
            for (repo_name, selected) in &parent.deps {
                let original = &parent.original_deps[repo_name];
                node(&mut nodes, original)
                    .original_dependants
                    .insert(parent_key.clone());
                if used {
                    node(&mut nodes, selected).has_dependants = true;
                }
                let reason = if selected.version == original.version {
                    Reason::Original
                } else {
                    match graph.overrides().get(&selected.name) {
                        Some(Override::SingleVersion { .. }) => Reason::SingleVersionOverride,
                        Some(Override::MultipleVersion { .. }) => Reason::MultipleVersionOverride,
                        Some(Override::NonRegistry(_)) => Reason::NonRegistryOverride,
                        None => Reason::MinimalVersionSelection,
                    }
                };
                let parent = node(&mut nodes, parent_key);
                if reason != Reason::Original {
                    parent
                        .unused_deps
                        .insert(repo_name.clone(), original.clone());
                }
                parent.deps.insert(repo_name.clone(), selected.clone());
                parent.reasons.insert(repo_name.clone(), reason);
            }
        }

        let mut index = HashMap::<String, BTreeSet<ModuleKey>>::new();
        for (key, inspected) in &nodes {
            index
                .entry(inspected.name.clone())
                .or_default()
                .insert(key.clone());
        }
        let depth = match (args.depth, subcommand) {
            (depth, _) if depth >= 1 => depth,
            (_, Subcommand::Explain) => 1,
            (_, Subcommand::Deps) => 2,
            _ => i64::MAX,
        };
        Self {
            graph,
            args,
            nodes,
            index,
            depth,
        }
    }

    fn cycles(&self) -> bool {
        self.args.cycles && !self.args.nocycles
    }

    fn is_used(&self, key: &ModuleKey) -> bool {
        key.is_root() || self.nodes.get(key).is_some_and(|node| node.has_dependants)
    }

    /// Whether the module is shown: Bazel's built-in module is only on request.
    fn shown(&self, key: &ModuleKey) -> bool {
        self.args.include_builtin || key.name != BAZEL_TOOLS
    }

    /// The modules that a module depends on, with the repository name of each. With
    /// `--include_unused`, they include the modules that resolution replaced.
    fn all_deps(&self, key: &ModuleKey) -> BTreeMap<ModuleKey, &str> {
        let Some(node) = self.nodes.get(key) else {
            return BTreeMap::new();
        };
        let unused = node.unused_deps.iter().filter(|_| self.args.include_unused);
        node.deps
            .iter()
            .chain(unused)
            .map(|(repo_name, dep)| (dep.clone(), repo_name.as_str()))
            .collect()
    }

    fn shown_deps(&self, key: &ModuleKey) -> Vec<ModuleKey> {
        self.all_deps(key)
            .into_keys()
            .filter(|dep| self.shown(dep))
            .collect()
    }

    /// The canonical name of the repository of a module, which has the module's version if the
    /// module wasn't selected.
    fn canonical_repo_name(&self, key: &ModuleKey) -> String {
        match self.graph.canonical_repo_name(key) {
            Some(name) => name.to_owned(),
            None => key.canonical_repo_name(true),
        }
    }

    /// The modules that an argument names. Unless `include_unused`, they are among the selected
    /// modules.
    fn resolve(
        &self,
        arg: &ModuleArg,
        base: &ModuleKey,
        include_unused: bool,
        warn_unused: bool,
    ) -> Result<Vec<ModuleKey>, String> {
        let unused = |key: &dyn fmt::Display, version: &str| {
            format!(
                "Module{version} {key} is unused as a result of module resolution. Use the \
                 --include_unused flag to include it."
            )
        };
        let nonexistent =
            |name: &str| format!("Module {name} does not exist in the dependency graph.");
        let visible = |key: &&ModuleKey| include_unused || self.is_used(key);
        match arg {
            ModuleArg::Specific(key) => {
                let exists = self.nodes.contains_key(key);
                if exists && !include_unused && warn_unused && !self.is_used(key) {
                    return Err(unused(key, " version"));
                }
                if exists && visible(&key) {
                    return Ok(vec![key.clone()]);
                }
                let versions = self.index.get(&key.name).ok_or(nonexistent(&key.name))?;
                Err(format!(
                    "Module version {key} does not exist, available versions: {}.",
                    list(versions.iter().filter(visible))
                ))
            }
            ModuleArg::AllVersions(name) => {
                let versions = self.index.get(name).ok_or(nonexistent(name))?;
                let versions = versions.iter().filter(visible).cloned().collect::<Vec<_>>();
                match (versions.is_empty(), warn_unused) {
                    (false, _) => Ok(versions),
                    (true, true) => Err(unused(name, "")),
                    (true, false) => Err(nonexistent(name)),
                }
            }
            ModuleArg::Apparent(repo) => {
                let name = repo.as_str();
                // The base module has a name for its own repository too. Bazel 9.3.3 looks
                // for the name only among the modules that the base module depends on.
                let own_name = self.graph.module(base).map(|module| &module.file.repo_name);
                if own_name.is_some_and(|own_name| own_name == name) {
                    return Ok(vec![base.clone()]);
                }
                let base = &self.nodes[base];
                let unused = base.unused_deps.get(name).filter(|_| include_unused);
                let keys = base.deps.get(name).into_iter().chain(unused);
                let keys = keys.cloned().collect::<Vec<_>>();
                if keys.is_empty() {
                    return Err(format!(
                        "No module with the apparent repo name {repo} exists in the dependency \
                         graph"
                    ));
                }
                Ok(keys)
            }
            ModuleArg::Canonical(repo) => {
                let key = self
                    .nodes
                    .keys()
                    .find(|key| self.canonical_repo_name(key) == repo.as_str());
                match key {
                    Some(key) if !include_unused && warn_unused && !self.is_used(key) => {
                        Err(unused(key, " version"))
                    }
                    Some(key) if visible(&key) => Ok(vec![key.clone()]),
                    _ => Err(format!(
                        "No module with the canonical repo name {repo} exists in the \
                         dependency graph"
                    )),
                }
            }
        }
    }

    /// The modules that a list of arguments, separated by commas, names.
    fn resolve_list(
        &self,
        option: &str,
        value: &str,
        base: &ModuleKey,
    ) -> Result<Vec<ModuleKey>, ModError> {
        let items = value.split(',').filter(|item| !item.is_empty());
        let mut args = Vec::new();
        for item in items {
            let arg = ModuleArg::parse(item).map_err(|error| {
                ModError::Argument(format!("While parsing option {option}={value}: {error}"))
            })?;
            args.push(arg);
        }
        let mut keys = IndexSet::new();
        for arg in &args {
            let resolved = self
                .resolve(arg, base, self.args.include_unused, true)
                .map_err(|error| {
                    ModError::Argument(format!("In {option} {} option: {error}", list(&args)))
                })?;
            keys.extend(resolved);
        }
        Ok(keys.into_iter().collect())
    }

    /// The graph from `from`, with each module's dependencies under its first occurrence in a
    /// breadth-first search.
    fn expand_and_prune(&self, from: &[ModuleKey]) -> Option<Occurrence<'_>> {
        let root_deps = self.all_deps(&ModuleKey::ROOT);
        // Starting from the root module is starting from each module it depends on.
        let mut pinned = from
            .iter()
            .filter(|key| !key.is_root())
            .cloned()
            .collect::<BTreeSet<_>>();
        if from.iter().any(ModuleKey::is_root) {
            pinned.extend(root_deps.keys().cloned());
        }
        pinned.retain(|key| self.shown(key));

        let mut full = HashMap::new();
        let mut root = ResultNode::default();
        for key in &pinned {
            root.add(key.clone(), true, !root_deps.contains_key(key));
        }
        full.insert(ModuleKey::ROOT, root);

        let mut visited = pinned.iter().cloned().collect::<HashSet<_>>();
        visited.insert(ModuleKey::ROOT);
        let mut queue = pinned.into_iter().collect::<VecDeque<_>>();
        while let Some(key) = queue.pop_front() {
            let mut node = ResultNode::default();
            for dep in self.shown_deps(&key) {
                let first = visited.insert(dep.clone());
                node.add(dep.clone(), first, false);
                if first {
                    queue.push_back(dep);
                }
            }
            full.insert(key, node);
        }
        Pruner::new(self, &full, None).prune()
    }

    /// The paths from `from` to `targets`: the shortest one to each target with `single_path`,
    /// otherwise the shortest one through each module that depends on a target.
    fn expand_paths(
        &self,
        from: &[ModuleKey],
        targets: &BTreeSet<ModuleKey>,
        single_path: bool,
    ) -> Option<Occurrence<'_>> {
        let mut parents = HashMap::<ModuleKey, Option<ModuleKey>>::new();
        for key in from.iter().filter(|key| self.shown(key)) {
            parents.insert(key.clone(), Some(ModuleKey::ROOT));
        }
        parents.insert(ModuleKey::ROOT, None);

        let mut result = HashMap::new();
        let mut found = HashSet::new();
        let mut queue = from.iter().cloned().collect::<VecDeque<_>>();
        let all_found = |found: &HashSet<ModuleKey>| targets.iter().all(|key| found.contains(key));
        while let Some(key) = queue.pop_front() {
            if single_path && all_found(&found) {
                break;
            }
            if targets.contains(&key) && !(single_path && found.contains(&key)) {
                let parent = parents.get(&key).cloned().flatten();
                self.add_path(&mut result, &parents, parent, &key);
                found.insert(key.clone());
                if single_path && all_found(&found) {
                    break;
                }
            }
            for dep in self.shown_deps(&key) {
                if targets.contains(&dep) && !(single_path && found.contains(&dep)) {
                    self.add_path(&mut result, &parents, Some(key.clone()), &dep);
                    found.insert(dep.clone());
                }
                if !parents.contains_key(&dep) {
                    parents.insert(dep.clone(), Some(key.clone()));
                    queue.push_back(dep);
                }
            }
        }
        Pruner::new(self, &result, Some(targets)).prune()
    }

    /// Adds, to `result`, the path from the root module to `child` through `parent`.
    fn add_path(
        &self,
        result: &mut HashMap<ModuleKey, ResultNode>,
        parents: &HashMap<ModuleKey, Option<ModuleKey>>,
        parent: Option<ModuleKey>,
        child: &ModuleKey,
    ) {
        result.entry(child.clone()).or_default().target = true;
        let root_deps = self.all_deps(&ModuleKey::ROOT);
        let mut child = child.clone();
        let mut parent = parent;
        while let Some(key) = parent {
            // A module that the search started from may not be one the root module depends on.
            let indirect = key.is_root() && !root_deps.contains_key(&child);
            result
                .entry(key.clone())
                .or_default()
                .add(child, true, indirect);
            parent = parents.get(&key).cloned().flatten();
            child = key;
        }
    }

    /// The repositories that the modules `present` import from extensions.
    fn extension_imports<'k>(
        &self,
        present: impl IntoIterator<Item = &'k ModuleKey>,
    ) -> ExtensionImports {
        let mut imports = ExtensionImports::new();
        for key in present {
            let Some(module) = self.graph.module(key) else {
                continue;
            };
            let ids = self.graph.extension_ids(key);
            for (usage, id) in module.file.extension_usages.iter().zip(ids) {
                let repos = imports.entry(id.clone()).or_default();
                for exported in usage.imports.values() {
                    repos
                        .entry(exported.clone())
                        .or_default()
                        .insert(key.clone());
                }
            }
        }
        imports
    }

    /// Why the module `key` is under `parent` instead of the module that `parent` asks for, or
    /// instead of which module it would be.
    fn explanation(&self, key: &ModuleKey, parent: &ModuleKey) -> Option<Explanation> {
        if key.is_root() {
            return None;
        }
        let parent_node = self.nodes.get(parent)?;
        let repo_name = *self.all_deps(parent).get(key)?;
        let reason = *parent_node.reasons.get(repo_name)?;
        if reason == Reason::Original {
            return None;
        }
        let used = self.is_used(key);
        let replacement = if used {
            key
        } else {
            parent_node.deps.get(repo_name)?
        };
        let changed = if used {
            parent_node.unused_deps.get(repo_name)?
        } else {
            replacement
        };
        let requested_by = (reason == Reason::MinimalVersionSelection).then(|| {
            let dependants = &self.nodes[replacement].original_dependants;
            dependants.iter().cloned().collect()
        });
        Some(Explanation {
            changed_version: self.nodes.get(changed)?.version.clone(),
            reason,
            requested_by,
            unused: !used,
        })
    }
}

/// Why resolution replaced a dependency.
struct Explanation {
    /// The version that the dependency was replaced with, or that it replaced.
    changed_version: Version,
    reason: Reason,
    /// The modules that ask for the version that was selected, if that is why it was.
    requested_by: Option<Vec<ModuleKey>>,
    /// The dependency is the one that was replaced.
    unused: bool,
}

impl fmt::Display for Explanation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let direction = if self.unused { "to" } else { "was" };
        let cause = match &self.requested_by {
            Some(keys) => keys
                .iter()
                .map(ModuleKey::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            None => self.reason.name().to_owned(),
        };
        write!(
            formatter,
            "({direction} {}, cause {cause})",
            self.changed_version.or_underscore()
        )
    }
}

/// Makes the tree to show of what a search of the graph found: cuts it at the depth that was
/// asked for, and marks its cycles.
///
/// A module that the search found from several modules is under each of them in the tree, and
/// what is under it is worked out in each place: which of its dependencies are cycles depends
/// on the modules that lead to it. Bazel 9.3.3 keeps one answer for all of the places, mixed
/// from its visits to each. That shows a dependency twice, and as a cycle where it isn't one,
/// and it has no end as JSON, which overflows Bazel's stack.
struct Pruner<'a, 'f> {
    executor: &'a Executor<'a>,
    found: &'f HashMap<ModuleKey, ResultNode>,
    /// The modules to keep the paths to, however deep they are.
    targets: Option<&'f BTreeSet<ModuleKey>>,
    /// The modules from the root module to the one being visited.
    stack: HashSet<&'f ModuleKey>,
}

impl<'a, 'f> Pruner<'a, 'f> {
    fn new(
        executor: &'a Executor<'a>,
        found: &'f HashMap<ModuleKey, ResultNode>,
        targets: Option<&'f BTreeSet<ModuleKey>>,
    ) -> Self {
        Self {
            executor,
            found,
            targets,
            stack: HashSet::new(),
        }
    }

    /// The tree, or `None` if the search found nothing.
    fn prune(mut self) -> Option<Occurrence<'a>> {
        let (root, node) = self.found.get_key_value(&ModuleKey::ROOT)?;
        self.stack.insert(root);
        // Like Bazel, the root module isn't marked as a target.
        let mut tree = Occurrence::new(self.key(root), Edge::EXPANDED, false);
        for (child, edge) in node.by_key() {
            let edge = Edge {
                indirect: edge.indirect,
                ..Edge::EXPANDED
            };
            tree.add(self.visible(child, 1, edge));
        }
        Some(tree)
    }

    /// The key `key` for as long as the modules are known, which is longer than what the
    /// search found.
    fn key(&self, key: &ModuleKey) -> &'a ModuleKey {
        let (key, _) = self
            .executor
            .nodes
            .get_key_value(key)
            .expect("a search finds modules of the graph");
        key
    }

    fn is_target(&self, key: &ModuleKey) -> bool {
        self.found.get(key).is_some_and(|node| node.target)
    }

    /// The module `key` under a module that depends on it, and that it leads to.
    fn cycle(&self, key: &ModuleKey) -> Occurrence<'a> {
        let edge = Edge {
            expanded: false,
            indirect: false,
            cycle: true,
        };
        Occurrence::new(self.key(key), edge, self.is_target(key))
    }

    /// The module `key` where it is shown at the depth `depth`, with what is shown under it
    /// there.
    fn visible(&mut self, key: &'f ModuleKey, depth: i64, edge: Edge) -> Occurrence<'a> {
        let mut occurrence = Occurrence::new(self.key(key), edge, self.is_target(key));
        let Some(node) = self.found.get(key).filter(|_| edge.expanded) else {
            return occurrence;
        };
        self.stack.insert(key);
        for (child, child_edge) in node.by_key() {
            if self.stack.contains(child) {
                if self.executor.cycles() {
                    occurrence.add(self.cycle(child));
                }
            } else if depth < self.executor.depth {
                let edge = Edge {
                    expanded: child_edge.expanded,
                    ..Edge::EXPANDED
                };
                occurrence.add(self.visible(child, depth + 1, edge));
            } else if let Some(targets) = self.targets {
                self.detached(child, child_edge.expanded, false, targets, &mut occurrence);
            }
        }
        self.stack.remove(key);
        occurrence
    }

    /// Visits a module that is too deep to show. It is shown anyway if it is a target or
    /// depends on one, under `shown`: the last module that is shown of those that lead to it.
    /// `skipped` is whether a module between the two isn't shown.
    fn detached(
        &mut self,
        key: &'f ModuleKey,
        expanded: bool,
        skipped: bool,
        targets: &BTreeSet<ModuleKey>,
        shown: &mut Occurrence<'a>,
    ) {
        let Some(node) = self.found.get(key) else {
            return;
        };
        self.stack.insert(key);
        let target_parent = node
            .children
            .iter()
            .any(|(child, _)| !self.stack.contains(child) && targets.contains(child));
        if node.target || target_parent {
            let edge = Edge {
                expanded,
                indirect: skipped,
                cycle: false,
            };
            let mut occurrence = Occurrence::new(self.key(key), edge, node.target);
            for (child, child_edge) in node.by_key().into_iter().filter(|_| expanded) {
                if !self.stack.contains(child) {
                    self.detached(child, child_edge.expanded, false, targets, &mut occurrence);
                } else if self.executor.cycles() {
                    occurrence.add(self.cycle(child));
                }
            }
            shown.add(occurrence);
        } else if expanded {
            for (child, child_edge) in node.by_key() {
                if !self.stack.contains(child) {
                    self.detached(child, child_edge.expanded, true, targets, shown);
                }
            }
        }
        self.stack.remove(key);
    }
}

/// The characters that draw a tree. Each is four columns wide.
struct Drawing {
    empty: &'static str,
    previous_child: &'static str,
    child: &'static str,
    indirect_child: &'static str,
    last_child: &'static str,
    last_indirect_child: &'static str,
}

const ASCII: Drawing = Drawing {
    empty: "    ",
    previous_child: "|   ",
    child: "|___",
    indirect_child: "|...",
    last_child: "|___",
    last_indirect_child: "|...",
};

const UTF8: Drawing = Drawing {
    empty: "    ",
    previous_child: "│   ",
    child: "├───",
    indirect_child: "├╌╌╌",
    last_child: "└───",
    last_indirect_child: "└╌╌╌",
};

/// Draws a result as a tree, like Bazel's `--output=text`.
struct TextFormatter<'a> {
    executor: &'a Executor<'a>,
    imports: ExtensionImports,
    drawing: &'static Drawing,
    out: String,
    /// Whether each of the modules from the root module to the one being printed is the last
    /// child of its parent.
    last_child: Vec<bool>,
    seen_extensions: HashSet<ExtensionId>,
}

/// The extensions from which the module `key` imports repositories, with the repositories.
fn extensions_used<'i>(
    imports: &'i ExtensionImports,
    key: &ModuleKey,
) -> Vec<(&'i ExtensionId, Vec<&'i str>)> {
    imports
        .iter()
        .filter_map(|(id, repos)| {
            let repos = repos
                .iter()
                .filter(|(_, importers)| importers.contains(key))
                .map(|(repo, _)| repo.as_str())
                .collect::<Vec<_>>();
            (!repos.is_empty()).then_some((id, repos))
        })
        .collect()
}

impl<'a> TextFormatter<'a> {
    fn format(executor: &'a Executor<'a>, tree: &Occurrence<'_>) -> String {
        let mut formatter = Self {
            executor,
            imports: executor.extension_imports(tree.modules()),
            drawing: match executor.args.charset {
                Charset::Utf8 => &UTF8,
                Charset::Ascii => &ASCII,
            },
            out: String::new(),
            last_child: Vec::new(),
            seen_extensions: HashSet::new(),
        };
        formatter.module(tree, None);
        formatter.out.push('\n');
        formatter.out
    }

    fn tree(&mut self, indirect: bool) {
        let Some((last, ancestors)) = self.last_child.split_last() else {
            return;
        };
        for ancestor_is_last in ancestors {
            self.out.push_str(if *ancestor_is_last {
                self.drawing.empty
            } else {
                self.drawing.previous_child
            });
        }
        self.out.push_str(match (indirect, last) {
            (false, false) => self.drawing.child,
            (false, true) => self.drawing.last_child,
            (true, false) => self.drawing.indirect_child,
            (true, true) => self.drawing.last_indirect_child,
        });
    }

    fn extension(&mut self, id: &ExtensionId, repos: &[&str]) {
        self.tree(false);
        let _ = writeln!(self.out, "${id} ");
        self.seen_extensions.insert(id.clone());
        if self.executor.args.extension_info == ExtensionInfo::Usages {
            return;
        }
        for (index, repo) in repos.iter().enumerate() {
            self.last_child.push(index + 1 == repos.len());
            self.tree(false);
            let _ = writeln!(self.out, "{repo}");
            self.last_child.pop();
        }
    }

    fn module(&mut self, occurrence: &Occurrence<'_>, parent: Option<&ModuleKey>) {
        let (key, edge) = (occurrence.key, occurrence.edge);
        self.tree(edge.indirect);
        let executor = self.executor;
        if key.is_root() {
            let root = &executor.nodes[key];
            let _ = write!(
                self.out,
                "<root> ({}@{})",
                root.name,
                root.version.or_underscore()
            );
        } else {
            let _ = write!(self.out, "{key} ");
        }

        if edge.cycle {
            self.out.push_str("(cycle) ");
        } else if !edge.expanded {
            self.out.push_str("(*) ");
        } else if occurrence.target {
            self.out.push_str("# ");
        }
        if !executor.args.verbose && !executor.is_used(key) {
            self.out.push_str("(unused) ");
        }
        if let (false, true, Some(parent)) = (edge.indirect, executor.args.verbose, parent)
            && let Some(explanation) = executor.explanation(key, parent)
        {
            let _ = write!(self.out, "{explanation}");
        }
        self.out.push('\n');

        if edge.expanded && !edge.cycle {
            let extensions = match executor.args.extension_info {
                ExtensionInfo::Hidden => Vec::new(),
                _ => extensions_used(&self.imports, key)
                    .into_iter()
                    .map(|(id, repos)| {
                        let repos = repos.into_iter().map(str::to_owned).collect::<Vec<_>>();
                        (id.clone(), repos)
                    })
                    .collect(),
            };
            let children = occurrence.children_by_edge_type();
            let total = extensions.len() + children.len();
            let mut index = 0;
            for (id, repos) in &extensions {
                index += 1;
                self.last_child.push(index == total);
                let repos = repos.iter().map(String::as_str).collect::<Vec<_>>();
                self.extension(id, &repos);
                self.last_child.pop();
            }
            for child in children {
                index += 1;
                self.last_child.push(index == total);
                self.module(child, Some(key));
                self.last_child.pop();
            }
        }
    }
}

/// A JSON value whose objects keep the order of their members.
enum Json {
    Bool(bool),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(&'static str, Json)>),
}

impl Json {
    fn string(value: impl fmt::Display) -> Self {
        Self::String(value.to_string())
    }

    /// Writes the value like Gson's pretty printing, which Bazel uses.
    fn write(&self, out: &mut String, indent: usize) {
        let quote = |value: &str| serde_json::to_string(value).expect("a string");
        let pad = |out: &mut String, indent: usize| out.push_str(&"  ".repeat(indent));
        match self {
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::String(value) => out.push_str(&quote(value)),
            Self::Array(values) if values.is_empty() => out.push_str("[]"),
            Self::Array(values) => {
                out.push_str("[\n");
                for (index, value) in values.iter().enumerate() {
                    pad(out, indent + 1);
                    value.write(out, indent + 1);
                    out.push_str(if index + 1 < values.len() {
                        ",\n"
                    } else {
                        "\n"
                    });
                }
                pad(out, indent);
                out.push(']');
            }
            Self::Object(members) if members.is_empty() => out.push_str("{}"),
            Self::Object(members) => {
                out.push_str("{\n");
                for (index, (name, value)) in members.iter().enumerate() {
                    pad(out, indent + 1);
                    out.push_str(&quote(name));
                    out.push_str(": ");
                    value.write(out, indent + 1);
                    out.push_str(if index + 1 < members.len() {
                        ",\n"
                    } else {
                        "\n"
                    });
                }
                pad(out, indent);
                out.push('}');
            }
        }
    }
}

/// Writes a result like Bazel's `--output=json`.
struct JsonFormatter<'a> {
    executor: &'a Executor<'a>,
    imports: ExtensionImports,
    seen_extensions: HashSet<ExtensionId>,
}

impl<'a> JsonFormatter<'a> {
    fn format(executor: &'a Executor<'a>, tree: &Occurrence<'_>) -> String {
        let mut formatter = Self {
            executor,
            imports: executor.extension_imports(tree.modules()),
            seen_extensions: HashSet::new(),
        };
        let mut root = formatter.module(tree, None);
        root.push(("root", Json::Bool(true)));
        let mut out = String::new();
        Json::Object(root).write(&mut out, 0);
        out.push('\n');
        out
    }

    fn module(
        &mut self,
        occurrence: &Occurrence<'_>,
        parent: Option<&ModuleKey>,
    ) -> Vec<(&'static str, Json)> {
        let (key, edge) = (occurrence.key, occurrence.edge);
        let executor = self.executor;
        let inspected = &executor.nodes[key];
        let mut json = vec![
            ("key", Json::string(key)),
            ("name", Json::string(&inspected.name)),
            ("version", Json::string(&inspected.version)),
        ];
        // The name that the parent gives the module's repository, if the parent depends on it.
        let apparent_name = match parent {
            None => Some(executor.graph.root().file.repo_name.as_str()),
            Some(parent) => executor.nodes[parent]
                .deps
                .iter()
                .find(|(_, dep)| *dep == key)
                .map(|(repo_name, _)| repo_name.as_str()),
        };
        if let Some(apparent_name) = apparent_name {
            json.push(("apparentName", Json::string(apparent_name)));
        }

        if let (false, true, Some(parent)) = (edge.indirect, executor.args.verbose, parent)
            && let Some(explanation) = executor.explanation(key, parent)
        {
            let changed = Json::string(&explanation.changed_version);
            if explanation.unused {
                json.push(("unused", Json::Bool(true)));
                json.push(("resolvedVersion", changed));
            } else {
                json.push(("originalVersion", changed));
            }
            // Like Bazel, this is the version that changed, whatever the name says.
            json.push((
                "resolutionReason",
                Json::string(&explanation.changed_version),
            ));
            if let Some(requested_by) = &explanation.requested_by {
                let requested_by = requested_by.iter().map(Json::string).collect();
                json.push(("resolvedRequestedBy", Json::Array(requested_by)));
            }
        }
        if !edge.expanded {
            json.push(("unexpanded", Json::Bool(true)));
            return json;
        }

        let (mut deps, mut indirect_deps, mut cycles) = (Vec::new(), Vec::new(), Vec::new());
        for child in occurrence.children_by_edge_type() {
            let module = Json::Object(self.module(child, Some(key)));
            if child.edge.cycle {
                cycles.push(module);
            } else if child.edge.indirect {
                indirect_deps.push(module);
            } else {
                deps.push(module);
            }
        }
        json.push(("dependencies", Json::Array(deps)));
        json.push(("indirectDependencies", Json::Array(indirect_deps)));
        json.push(("cycles", Json::Array(cycles)));

        let info = executor.args.extension_info;
        if info != ExtensionInfo::Hidden {
            let mut usages = Vec::new();
            for (id, repos) in extensions_used(&self.imports, key) {
                let unexpanded = !self.seen_extensions.insert(id.clone());
                let mut usage = vec![
                    ("key", Json::string(id)),
                    ("unexpanded", Json::Bool(unexpanded)),
                ];
                if info != ExtensionInfo::Usages {
                    let repos = repos.into_iter().map(Json::string).collect();
                    usage.push(("used_repos", Json::Array(repos)));
                }
                usages.push(Json::Object(usage));
            }
            json.push(("extensionUsages", Json::Array(usages)));
        }
        json
    }
}

/// Writes a result as a Graphviz graph, like Bazel's `--output=graph`.
fn format_graphviz(executor: &Executor<'_>, tree: &Occurrence<'_>) -> String {
    let id = |key: &ModuleKey| format!("\"{key}\"");
    // The graph that the tree is of: the modules that are under each module, wherever it is
    // shown, with whether each is an indirect dependency in every such place.
    let mut dependencies = BTreeMap::<&ModuleKey, BTreeMap<&ModuleKey, bool>>::new();
    let mut targets = HashSet::new();
    tree.for_each(&mut |occurrence| {
        if occurrence.target {
            targets.insert(occurrence.key);
        }
        let children = dependencies.entry(occurrence.key).or_default();
        for child in &occurrence.children {
            let indirect = children.entry(child.key).or_insert(true);
            *indirect &= child.edge.indirect;
        }
    });

    let imports = executor.extension_imports(dependencies.keys().copied());
    let info = executor.args.extension_info;
    let mut out = String::from("digraph mygraph {\n  node [ shape=box ]\n  edge [ fontsize=8 ]\n");
    let mut seen = HashSet::from([tree.key]);
    let mut seen_extensions = HashSet::new();
    let mut queue = VecDeque::from([tree.key]);
    while let Some(key) = queue.pop_front() {
        let inspected = &executor.nodes[key];
        let used = executor.is_used(key);
        let target = targets.contains(key);
        if key.is_root() {
            let _ = writeln!(
                out,
                "  \"<root>\" [ label=\"<root> ({}@{})\" ]",
                inspected.name, inspected.version
            );
        } else if target || !used {
            let shape = if target { "diamond" } else { "box" };
            let style = if used { "solid" } else { "dotted" };
            let _ = writeln!(out, "  {} [ shape={shape} style={style} ]", id(key));
        }

        if info != ExtensionInfo::Hidden {
            for (extension, repos) in extensions_used(&imports, key) {
                if info == ExtensionInfo::Usages {
                    let _ = writeln!(out, "  {} -> \"{extension}\"", id(key));
                    continue;
                }
                if seen_extensions.insert(extension.clone()) {
                    let _ = writeln!(out, "  subgraph \"cluster_{extension}\" {{");
                    let _ = writeln!(out, "    label=\"{extension}\"");
                    for repo in imports[extension].keys() {
                        let _ = writeln!(out, "    \"{extension}%{repo}\" [ label=\"{repo}\" ]");
                    }
                    // Bazel leaves this subgraph open with `--extension_info=repos`, which
                    // Graphviz can't read.
                    out.push_str("  }\n");
                }
                for repo in repos {
                    let _ = writeln!(out, "  {} -> \"{extension}%{repo}\"", id(key));
                }
            }
        }
        for (&child, &indirect) in &dependencies[key] {
            let attributes = if indirect {
                "style=dashed".to_owned()
            } else {
                let explanation = executor
                    .explanation(child, key)
                    .filter(|_| executor.args.verbose);
                explanation.map_or(String::new(), |explanation| {
                    format!("label={}", explanation.reason.label())
                })
            };
            let _ = writeln!(out, "  {} -> {} [ {attributes} ]", id(key), id(child));
            if seen.insert(child) {
                queue.push_back(child);
            }
        }
    }
    out.push_str("}\n");
    out
}

fn format(executor: &Executor<'_>, tree: &Occurrence<'_>) -> String {
    match executor.args.output {
        ModOutput::Json => JsonFormatter::format(executor, tree),
        ModOutput::Graph => format_graphviz(executor, tree),
        _ => TextFormatter::format(executor, tree),
    }
}

/// The definitions of the repositories that `args` name, like Bazel's `show_repo`.
async fn show_repo(
    executor: &Executor<'_>,
    base: &ModuleKey,
    args: &[String],
) -> Result<String, ModError> {
    let graph = executor.graph;
    let mut out = String::new();
    for arg in args {
        let in_argument = |error: String| {
            ModError::Argument(format!(
                "In repo argument {arg}: {error} (Note that unused modules cannot be used here)"
            ))
        };
        let parsed = ModuleArg::parse(arg).map_err(in_argument)?;
        // The repositories by the keys that Bazel shows them under.
        let repos = match &parsed {
            ModuleArg::Apparent(apparent) => {
                let name = apparent.as_str();
                let mapping = graph.repo_mapping(base).unwrap_or_default();
                let repo = mapping.get(name).ok_or_else(|| {
                    let context = match graph.canonical_repo_name(base) {
                        Some("") | None => "main repository",
                        Some(repo) => repo,
                    };
                    in_argument(format!("No repo visible as {name} from @{context}"))
                })?;
                vec![(parsed.to_string(), repo.clone())]
            }
            ModuleArg::Canonical(repo) => vec![(parsed.to_string(), repo.as_str().to_owned())],
            _ => executor
                .resolve(&parsed, base, false, false)
                .map_err(in_argument)?
                .into_iter()
                .map(|key| (key.to_string(), executor.canonical_repo_name(&key)))
                .collect(),
        };
        for (shown_key, repo) in repos {
            let module = graph
                .module_of_repo(&repo)
                .filter(|module| !module.key.is_root());
            let Some(module) = module else {
                if graph.is_extension_repo(&repo) {
                    return Err(ModError::Unsupported(format!(
                        "razel can't evaluate module extensions yet, so it can't show the \
                         repository {}, which a module extension generates",
                        CanonicalRepo::new(repo.as_str())
                    )));
                }
                return Err(ModError::Argument(format!(
                    "In repo argument {arg}: no such repo"
                )));
            };
            let _ = writeln!(out, "## {shown_key}:");
            let spec = graph
                .repo_spec(&module.key)
                .await
                .map_err(ModError::Resolution)?;
            match (spec, &module.source) {
                (Some(spec), _) => {
                    let _ = writeln!(out, "load(\"{}\", \"{}\")", spec.bzl_file, spec.rule);
                    let _ = writeln!(out, "{}(", spec.rule);
                    let _ = writeln!(out, "  name = \"{repo}\",");
                    for (name, value) in &spec.attributes {
                        let _ = writeln!(out, "  {name} = {value},");
                    }
                    out.push_str(")\n\n");
                }
                // Bazel says where on disk the repository is: the `embedded_tools` of its
                // install base. Razel's is in razel itself.
                (None, ModuleSource::Builtin) => {
                    let _ = writeln!(
                        out,
                        "Builtin repo embedded in razel, from Bazel {BAZEL_VERSION}\n"
                    );
                }
                (None, _) => out.push_str("Builtin or overridden repo\n\n"),
            }
        }
    }
    Ok(out)
}

/// The repository mapping of each of the repositories `repos`, like Bazel's
/// `dump_repo_mapping`: a line of JSON for each.
fn dump_repo_mapping(graph: &ModuleGraph, repos: &[String]) -> Result<String, ModError> {
    let mut out = String::new();
    let mut missing = Vec::new();
    for repo in repos {
        let Some(module) = graph.module_of_repo(repo) else {
            if graph.is_extension_repo(repo) {
                return Err(ModError::Unsupported(format!(
                    "razel can't evaluate module extensions yet, so it can't tell the repository \
                     mapping of {}, which a module extension generates",
                    CanonicalRepo::new(repo.as_str())
                )));
            }
            missing.push(repo.as_str());
            continue;
        };
        let mapping = graph.repo_mapping(&module.key).unwrap_or_default();
        let quote = |value: &str| serde_json::to_string(value).expect("a string");
        let entries = mapping
            .iter()
            .map(|(apparent, canonical)| format!("{}:{}", quote(apparent), quote(canonical)))
            .collect::<Vec<_>>();
        let _ = writeln!(out, "{{{}}}", entries.join(","));
    }
    if !missing.is_empty() {
        return Err(ModError::Argument(format!(
            "Repositories not found: {}",
            missing.join(", ")
        )));
    }
    Ok(out)
}

/// The subcommand that `args` asks for and its arguments, once the checks that Bazel makes
/// before it resolves the modules have passed.
fn subcommand(args: &ModArgs) -> Result<(Subcommand, &[String]), ModError> {
    let Some((name, rest)) = args.args.split_first() else {
        return Err(ModError::Subcommand(format!(
            "No subcommand specified, choose one of : {SUBCOMMANDS}."
        )));
    };
    let Some(subcommand) = Subcommand::parse(name) else {
        return Err(ModError::Subcommand(format!(
            "Invalid subcommand, choose one from : {SUBCOMMANDS}."
        )));
    };

    let output = args.output.to_possible_value().expect("a value");
    let output = output.get_name();
    let streamed = matches!(
        args.output,
        ModOutput::StreamedProto | ModOutput::StreamedJsonproto
    );
    let invalid_output = |supported: &str| {
        ModError::Argument(format!(
            "Invalid --output '{output}' for the '{}' subcommand. Only {supported} supported.",
            subcommand.name()
        ))
    };
    match subcommand {
        Subcommand::ShowRepo if matches!(args.output, ModOutput::Json | ModOutput::Graph) => {
            return Err(invalid_output(
                "'text', 'streamed_jsonproto', and 'streamed_proto' are",
            ));
        }
        Subcommand::ShowRepo if streamed => {
            return Err(ModError::Unsupported(format!(
                "razel doesn't support --output={output} for the 'show_repo' subcommand yet"
            )));
        }
        Subcommand::ShowExtension if args.output != ModOutput::Text => {
            return Err(invalid_output("'text' is"));
        }
        Subcommand::ShowRepo | Subcommand::ShowExtension => {}
        _ if streamed => return Err(invalid_output("'text', 'json', and 'graph' are")),
        _ => {}
    }
    match subcommand {
        Subcommand::ShowExtension | Subcommand::Tidy => {
            return Err(ModError::Unsupported(format!(
                "razel can't evaluate module extensions yet, so it doesn't support the '{}' \
                 subcommand",
                subcommand.name()
            )));
        }
        Subcommand::DumpRepoMapping => {
            if rest.is_empty() {
                return Err(ModError::Argument(
                    "No repository name(s) specified".to_owned(),
                ));
            }
            for repo in rest {
                valid_canonical_repo_name(repo).map_err(ModError::Argument)?;
            }
        }
        _ => {}
    }
    if args.extension_info == ExtensionInfo::All {
        return Err(ModError::Unsupported(
            "razel can't evaluate module extensions yet, so it doesn't support \
             --extension_info=all, which shows every repository that an extension generates"
                .to_owned(),
        ));
    }
    Ok((subcommand, rest))
}

/// What the subcommand writes about the modules `graph`.
async fn execute(graph: &ModuleGraph, args: &ModArgs) -> Result<String, ModError> {
    let (subcommand, rest) = subcommand(args)?;
    if subcommand == Subcommand::DumpRepoMapping {
        return dump_repo_mapping(graph, rest);
    }
    let executor = Executor::new(graph, args, subcommand);

    let base_arg = ModuleArg::parse(&args.base_module).map_err(|error| {
        ModError::Argument(format!(
            "While parsing option --base_module={}: {error}",
            args.base_module
        ))
    })?;
    let base = executor
        .resolve(&base_arg, &ModuleKey::ROOT, false, false)
        .map_err(|error| {
            ModError::Argument(format!(
                "In --base_module {base_arg} option: {error} (Note that unused modules cannot \
                 be used here)"
            ))
        })?;
    let [base] = base.as_slice() else {
        let versions = base.iter().map(ModuleKey::to_string).collect::<Vec<_>>();
        return Err(ModError::Argument(format!(
            "The --base_module option can only specify exactly one module version, choose one \
             of: {}.",
            versions.join(", ")
        )));
    };

    let mut targets = IndexSet::new();
    match subcommand {
        Subcommand::Graph if !rest.is_empty() => {
            return Err(ModError::Argument(
                "the 'graph' command doesn't take extra arguments".to_owned(),
            ));
        }
        Subcommand::Graph | Subcommand::ShowRepo => {}
        _ => {
            for arg in rest {
                let in_argument =
                    |error| ModError::Argument(format!("In module argument {arg}: {error}"));
                let parsed = ModuleArg::parse(arg).map_err(in_argument)?;
                let keys = executor
                    .resolve(&parsed, base, args.include_unused, true)
                    .map_err(in_argument)?;
                targets.extend(keys);
            }
        }
    }
    let from = executor.resolve_list("--from", &args.from, base)?;

    let tree = match subcommand {
        Subcommand::ShowRepo => return show_repo(&executor, base, rest).await,
        Subcommand::Graph => executor.expand_and_prune(&from),
        Subcommand::Deps => {
            let targets = targets.into_iter().collect::<Vec<_>>();
            executor.expand_and_prune(&targets)
        }
        _ => {
            if targets.is_empty() {
                return Ok("No target modules specified.\n".to_owned());
            }
            let targets = targets.into_iter().collect::<BTreeSet<_>>();
            let single_path = subcommand == Subcommand::Path;
            executor.expand_paths(&from, &targets, single_path)
        }
    };
    match tree {
        Some(tree) => Ok(format(&executor, &tree)),
        None => Ok("No path found to the specified target modules.\n".to_owned()),
    }
}

/// Runs `mod` in the workspace of the current directory, and writes what it finds to `out`.
pub async fn run<W>(
    out: &mut W,
    options: Arc<InvocationOptions>,
    args: &ModArgs,
) -> Result<(), ModError>
where
    W: AsyncWrite + Unpin,
{
    // Like Bazel, these don't take the modules to know.
    subcommand(args)?;
    let workspace = Workspace::new(".", options).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ModError::NotInWorkspace(error)
        } else {
            ModError::Environment(error)
        }
    })?;
    let graph = workspace
        .module_graph()
        .await
        .map_err(ModError::Resolution)?;
    for warning in graph.warnings() {
        eprintln!("WARNING: {warning}");
    }
    let mut output = execute(&graph, args).await?;
    if args.charset == Charset::Ascii {
        // Like Bazel, what ASCII doesn't have is a question mark.
        output = output
            .chars()
            .map(|c| if c.is_ascii() { c } else { '?' })
            .collect();
    }
    out.write_all(output.as_bytes())
        .await
        .map_err(ModError::Output)?;
    out.flush().await.map_err(ModError::Output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bazel::bzlmod::resolution::testing::{
        REGISTRY, TOOLS, options, registry_files, resolve_files, resolve_files_with_tools,
        resolve_ok,
    };
    use crate::bazel::label::MAIN_REPO;
    use assert_fs::prelude::*;
    use clap::Parser;
    use std::path::Path;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: ModArgs,
    }

    fn parse(args: &[&str]) -> ModArgs {
        TestCli::try_parse_from(["mod"].iter().chain(args))
            .unwrap()
            .args
    }

    async fn output(graph: &ModuleGraph, args: &[&str]) -> String {
        execute(graph, &parse(args)).await.unwrap()
    }

    async fn error(graph: &ModuleGraph, args: &[&str]) -> String {
        execute(graph, &parse(args)).await.unwrap_err().to_string()
    }

    fn dep(name: &str, version: &str) -> String {
        format!("bazel_dep(name = '{name}', version = '{version}')\n")
    }

    /// A graph with a diamond, a cycle, and a version that resolution replaces:
    ///
    /// ```text
    /// root -> a -> c@1.0 (selected: c@2.0)
    ///      -> b -> c@2.0 -> d -> b
    /// ```
    async fn diamond() -> ModuleGraph {
        resolve_ok(
            &("module(name = 'root', version = '1.0')\n".to_owned()
                + &dep("a", "1.0")
                + &dep("b", "1.0")),
            [
                ("a@1.0", dep("c", "1.0").as_str()),
                ("b@1.0", &dep("c", "2.0")),
                ("c@1.0", ""),
                ("c@2.0", &dep("d", "1.0")),
                ("d@1.0", &dep("b", "1.0")),
            ],
        )
        .await
    }

    #[tokio::test]
    async fn graph_draws_the_modules_as_a_tree() {
        let graph = diamond().await;
        // Each module is expanded where a breadth-first search first finds it. Like Bazel, the
        // line of a module ends with a space.
        assert_eq!(
            output(&graph, &["graph"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 \n\
             │   └───c@2.0 \n\
             │       └───d@1.0 \n\
             │           └───b@1.0 (*) \n\
             └───b@1.0 \n\
             \u{20}   └───c@2.0 (*) \n\
             \n"
        );
        assert_eq!(
            output(&graph, &["graph", "--charset=ascii", "--depth=1"]).await,
            "<root> (root@1.0)\n|___a@1.0 \n|___b@1.0 \n\n"
        );
        assert_eq!(
            output(&graph, &["GRAPH", "--from=c", "--depth", "2"]).await,
            "<root> (root@1.0)\n\
             └╌╌╌c@2.0 \n\
             \u{20}   └───d@1.0 \n\
             \n"
        );
    }

    #[tokio::test]
    async fn graph_marks_cycles() {
        let graph = diamond().await;
        let from_b = "<root> (root@1.0)\n\
                      └───b@1.0 \n\
                      \u{20}   └───c@2.0 \n\
                      \u{20}       └───d@1.0 \n";
        assert_eq!(
            output(&graph, &["graph", "--from=b"]).await,
            format!("{from_b}\u{20}           └───b@1.0 (cycle) \n\n")
        );
        for flag in ["--nocycles", "--cycles=false", "--cycles=0"] {
            let output = output(&graph, &["graph", "--from=b", flag]).await;
            assert_eq!(output, format!("{from_b}\n"), "{flag}");
        }
    }

    #[tokio::test]
    async fn graph_shows_the_builtin_module_on_request() {
        let graph = resolve_ok(&dep("a", "1.0"), [("a@1.0", "")]).await;
        assert_eq!(
            output(&graph, &["graph"]).await,
            "<root> (@_)\n└───a@1.0 \n\n"
        );
        assert_eq!(
            output(&graph, &["graph", "--include_builtin"]).await,
            format!(
                "<root> (@_)\n\
                 ├───a@1.0 \n\
                 │   └───{TOOLS} (*) \n\
                 └───{TOOLS} \n\
                 \n"
            )
        );
    }

    #[tokio::test]
    async fn graph_explains_what_resolution_replaced() {
        let graph = diamond().await;
        assert_eq!(
            output(&graph, &["graph", "--verbose", "--depth=2"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 \n\
             │   └───c@2.0 (was 1.0, cause b@1.0)\n\
             └───b@1.0 \n\
             \u{20}   └───c@2.0 (*) \n\
             \n"
        );
        assert_eq!(
            output(&graph, &["graph", "--include_unused", "--depth=2"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 \n\
             │   ├───c@1.0 (unused) \n\
             │   └───c@2.0 \n\
             └───b@1.0 \n\
             \u{20}   └───c@2.0 (*) \n\
             \n"
        );
        assert_eq!(
            output(
                &graph,
                &["graph", "--include_unused", "--verbose", "--depth=2"]
            )
            .await,
            "<root> (root@1.0)\n\
             ├───a@1.0 \n\
             │   ├───c@1.0 (to 2.0, cause b@1.0)\n\
             │   └───c@2.0 (was 1.0, cause b@1.0)\n\
             └───b@1.0 \n\
             \u{20}   └───c@2.0 (*) \n\
             \n"
        );
    }

    /// The workspace that Bazel 9.3.3 was run in to get the outputs of the next test, but for
    /// `bazel_tools`, which here depends on `platforms` alone, when Bazel's depends on more.
    async fn overridden() -> (ModuleGraph, assert_fs::TempDir) {
        let temp = assert_fs::TempDir::new().unwrap();
        temp.child("local_mod/MODULE.bazel")
            .write_str(
                &("module(name = 'local_mod', version = '0.1')\n".to_owned()
                    + &dep("platforms", "1.0.0")),
            )
            .unwrap();
        let root = "module(name = 'over', version = '1.0')\n".to_owned()
            + &dep("platforms", "0.0.10")
            + &dep("local_mod", "3.0")
            + &dep("rules_license", "0.0.7")
            + "local_path_override(module_name = 'local_mod', path = 'local_mod')\n\
               single_version_override(module_name = 'rules_license', version = '1.0.0')";
        let mut files = registry_files([
            ("platforms@0.0.10", dep("rules_license", "0.0.7").as_str()),
            ("platforms@1.0.0", &dep("rules_license", "0.0.7")),
            ("rules_license@1.0.0", ""),
        ]);
        files.push((
            format!("{REGISTRY}/modules/platforms/1.0.0/source.json"),
            r#"{"url": "https://example.com/platforms.tar.gz", "integrity": "sha256-p"}"#
                .to_owned(),
        ));
        let tools = dep("platforms", "1.0.0");
        let (graph, _) =
            resolve_files_with_tools(&root, &tools, &files, temp.path(), &options()).await;
        (graph.unwrap(), temp)
    }

    #[tokio::test]
    async fn graph_matches_bazel_with_overrides() {
        let (graph, _temp) = overridden().await;
        assert_eq!(
            graph.warnings(),
            [
                "For repository 'platforms', the root module requires module version \
              platforms@0.0.10, but got platforms@1.0.0 in the resolved dependency graph. Please \
              update the version in your MODULE.bazel or set --check_direct_dependencies=off"
            ]
        );
        assert_eq!(
            output(&graph, &["graph"]).await,
            "<root> (over@1.0)\n\
             ├───local_mod@_ \n\
             │   └───platforms@1.0.0 (*) \n\
             ├───platforms@1.0.0 \n\
             │   └───rules_license@1.0.0 (*) \n\
             └───rules_license@1.0.0 \n\
             \n"
        );
        assert_eq!(
            output(&graph, &["graph", "--verbose", "--include_unused"]).await,
            "<root> (over@1.0)\n\
             ├───local_mod@3.0 (to 0.1, cause non_registry_override)\n\
             ├───local_mod@_ (was 3.0, cause non_registry_override)\n\
             │   └───platforms@1.0.0 (*) \n\
             ├───platforms@0.0.10 (to 1.0.0, cause local_mod@_, bazel_tools@_)\n\
             │   ├───rules_license@0.0.7 (*) (to 1.0.0, cause single_version_override)\n\
             │   └───rules_license@1.0.0 (*) (was 0.0.7, cause single_version_override)\n\
             ├───platforms@1.0.0 (was 0.0.10, cause local_mod@_, bazel_tools@_)\n\
             │   ├───rules_license@0.0.7 (*) (to 1.0.0, cause single_version_override)\n\
             │   └───rules_license@1.0.0 (*) (was 0.0.7, cause single_version_override)\n\
             ├───rules_license@0.0.7 (to 1.0.0, cause single_version_override)\n\
             └───rules_license@1.0.0 (was 0.0.7, cause single_version_override)\n\
             \n"
        );
        assert_eq!(
            output(
                &graph,
                &["graph", "--output=graph", "--verbose", "--include_unused"]
            )
            .await,
            r#"digraph mygraph {
  node [ shape=box ]
  edge [ fontsize=8 ]
  "<root>" [ label="<root> (over@1.0)" ]
  "<root>" -> "local_mod@3.0" [ label=NRO ]
  "<root>" -> "local_mod@_" [ label=NRO ]
  "<root>" -> "platforms@0.0.10" [ label=MVS ]
  "<root>" -> "platforms@1.0.0" [ label=MVS ]
  "<root>" -> "rules_license@0.0.7" [ label=SVO ]
  "<root>" -> "rules_license@1.0.0" [ label=SVO ]
  "local_mod@3.0" [ shape=box style=dotted ]
  "local_mod@_" -> "platforms@1.0.0" [  ]
  "platforms@0.0.10" [ shape=box style=dotted ]
  "platforms@0.0.10" -> "rules_license@0.0.7" [ label=SVO ]
  "platforms@0.0.10" -> "rules_license@1.0.0" [ label=SVO ]
  "platforms@1.0.0" -> "rules_license@0.0.7" [ label=SVO ]
  "platforms@1.0.0" -> "rules_license@1.0.0" [ label=SVO ]
  "rules_license@0.0.7" [ shape=box style=dotted ]
}
"#
        );

        let json = output(
            &graph,
            &["graph", "--output=json", "--verbose", "--include_unused"],
        )
        .await;
        assert!(
            json.starts_with(
                r#"{
  "key": "<root>",
  "name": "over",
  "version": "1.0",
  "apparentName": "over",
  "dependencies": [
    {
      "key": "local_mod@3.0",
      "name": "local_mod",
      "version": "3.0",
      "unused": true,
      "resolvedVersion": "0.1",
      "resolutionReason": "0.1",
      "dependencies": [],
      "indirectDependencies": [],
      "cycles": []
    },
    {
      "key": "local_mod@_",
      "name": "local_mod",
      "version": "0.1",
      "apparentName": "local_mod",
      "originalVersion": "3.0",
      "resolutionReason": "3.0",
      "dependencies": [
        {
          "key": "platforms@1.0.0",
          "name": "platforms",
          "version": "1.0.0",
          "apparentName": "platforms",
          "unexpanded": true
        }
      ],
      "indirectDependencies": [],
      "cycles": []
    },
    {
      "key": "platforms@0.0.10",
      "name": "platforms",
      "version": "0.0.10",
"#
            ),
            "{json}"
        );
        assert!(json.contains(r#""resolvedRequestedBy": ["#), "{json}");
        assert!(
            json.ends_with("  \"cycles\": [],\n  \"root\": true\n}\n"),
            "{json}"
        );
        serde_json::from_str::<serde_json::Value>(&json).unwrap();
    }

    #[tokio::test]
    async fn shows_repos_and_repo_mappings_like_bazel() {
        let (graph, _temp) = overridden().await;
        assert_eq!(
            output(&graph, &["dump_repo_mapping", "", "local_mod+"]).await,
            "{\"\":\"\",\"over\":\"\",\"platforms\":\"platforms\",\"local_mod\":\"local_mod+\",\
             \"rules_license\":\"rules_license+\",\"bazel_tools\":\"bazel_tools\"}\n\
             {\"local_mod\":\"local_mod+\",\"platforms\":\"platforms\",\
             \"bazel_tools\":\"bazel_tools\"}\n"
        );

        let local = "load(\"@@bazel_tools//tools/build_defs/repo:local.bzl\", \
                     \"local_repository\")\n\
                     local_repository(\n\
                     \u{20} name = \"local_mod+\",\n\
                     \u{20} path = \"local_mod\",\n\
                     )\n\n";
        assert_eq!(
            output(
                &graph,
                &[
                    "show_repo",
                    "platforms",
                    "local_mod",
                    "@local_mod",
                    "@@local_mod+"
                ]
            )
            .await,
            format!(
                r#"## platforms@1.0.0:
load("@@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
http_archive(
  name = "platforms",
  urls = ["https://example.com/platforms.tar.gz"],
  integrity = "sha256-p",
  strip_prefix = "",
  remote_patches = {{}},
  remote_file_urls = {{}},
  remote_file_integrity = {{}},
  remote_module_file_urls = ["https://registry.example/modules/platforms/1.0.0/MODULE.bazel"],
  remote_module_file_integrity = "sha256-LueeIms+lVLdq8Fqi/ZaplbKRXQVsK6x7zvVdHWhwT4=",
  remote_patch_strip = 0,
)

## local_mod@_:
{local}## @local_mod:
{local}## @@local_mod+:
{local}"#
            )
        );

        for (args, message) in [
            (
                &["show_repo", "over"][..],
                "In repo argument over: no such repo. Type 'razel help mod' for syntax and help.",
            ),
            (
                &["show_repo", "nonexistent"],
                "In repo argument nonexistent: Module nonexistent does not exist in the \
                 dependency graph. (Note that unused modules cannot be used here). Type 'razel \
                 help mod' for syntax and help.",
            ),
            (
                &["show_repo", "@nope"],
                "In repo argument @nope: No repo visible as nope from @main repository (Note \
                 that unused modules cannot be used here). Type 'razel help mod' for syntax and \
                 help.",
            ),
            (
                &["show_repo", "@@nope"],
                "In repo argument @@nope: no such repo. Type 'razel help mod' for syntax and \
                 help.",
            ),
            (
                &["show_repo", "--output=json", "platforms"],
                "Invalid --output 'json' for the 'show_repo' subcommand. Only 'text', \
                 'streamed_jsonproto', and 'streamed_proto' are supported. Type 'razel help \
                 mod' for syntax and help.",
            ),
            (
                &["dump_repo_mapping", "nope+", "gone"],
                "Repositories not found: nope+, gone. Type 'razel help mod' for syntax and help.",
            ),
            (
                &["dump_repo_mapping"],
                "No repository name(s) specified. Type 'razel help mod' for syntax and help.",
            ),
            (
                &["dump_repo_mapping", "bad name"],
                "invalid repository name 'bad name': repo names may contain only A-Z, a-z, 0-9, \
                 '-', '_', '.' and '+'. Type 'razel help mod' for syntax and help.",
            ),
        ] {
            assert_eq!(error(&graph, args).await, message, "{args:?}");
        }
    }

    #[tokio::test]
    async fn shows_the_builtin_module_like_bazel() {
        let files = registry_files([("platforms@1.0.0", "")]);
        let tools = dep("platforms", "1.0.0")
            + "ext = use_extension('//:ext.bzl', 'ext')\nuse_repo(ext, 'made')";
        let (graph, _) =
            resolve_files_with_tools("", &tools, &files, Path::new("/ws"), &options()).await;
        let graph = graph.unwrap();
        // Like Bazel's, the module has no version, and every other module depends on it.
        assert_eq!(
            output(&graph, &["graph", "--include_builtin"]).await,
            "<root> (@_)\n\
             └───bazel_tools@_ \n\
             \u{20}   └───platforms@1.0.0 \n\
             \u{20}       └───bazel_tools@_ (cycle) \n\
             \n"
        );
        let json = output(&graph, &["graph", "--include_builtin", "--output=json"]).await;
        assert!(
            json.contains(
                r#"      "key": "bazel_tools@_",
      "name": "bazel_tools",
      "version": "",
      "apparentName": "bazel_tools","#
            ),
            "{json}"
        );
        // Bazel says where on disk its `bazel_tools` is. Razel's is in razel.
        let builtin = format!("Builtin repo embedded in razel, from Bazel {BAZEL_VERSION}\n\n");
        assert_eq!(
            output(&graph, &["show_repo", "bazel_tools", "@bazel_tools"]).await,
            format!("## bazel_tools@_:\n{builtin}## @bazel_tools:\n{builtin}")
        );
        assert_eq!(
            output(&graph, &["dump_repo_mapping", "bazel_tools"]).await,
            "{\"made\":\"bazel_tools+ext+made\",\"bazel_tools\":\"bazel_tools\",\
             \"platforms\":\"platforms\"}\n"
        );
    }

    #[tokio::test]
    async fn deps_shows_the_dependencies_of_modules() {
        let graph = diamond().await;
        assert_eq!(
            output(&graph, &["deps", "c", "a"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 \n\
             │   └───c@2.0 (*) \n\
             └╌╌╌c@2.0 \n\
             \u{20}   └───d@1.0 \n\
             \n"
        );
        assert_eq!(output(&graph, &["deps"]).await, "<root> (root@1.0)\n\n");
        // The module that the root module calls `a`.
        assert_eq!(
            output(&graph, &["deps", "@a", "--depth=1"]).await,
            "<root> (root@1.0)\n└───a@1.0 \n\n"
        );
        assert_eq!(
            output(&graph, &["deps", "@@d+", "--depth=1"]).await,
            "<root> (root@1.0)\n└╌╌╌d@1.0 \n\n"
        );
        // The module that `b` calls `c`.
        assert_eq!(
            output(&graph, &["deps", "@c", "--base_module=b", "--depth=1"]).await,
            "<root> (root@1.0)\n└╌╌╌c@2.0 \n\n"
        );
    }

    /// Two modules that depend on each other, and that the root module depends on.
    async fn mutual() -> ModuleGraph {
        resolve_ok(
            &("module(name = 'root', version = '1.0')\n".to_owned()
                + &dep("a", "1.0")
                + &dep("b", "1.0")),
            [
                ("a@1.0", dep("b", "1.0").as_str()),
                ("b@1.0", &dep("a", "1.0")),
            ],
        )
        .await
    }

    /// Like [`mutual`], but the root module depends on `b` through `m` alone.
    async fn mutual_below() -> ModuleGraph {
        resolve_ok(
            &("module(name = 'root', version = '1.0')\n".to_owned()
                + &dep("a", "1.0")
                + &dep("m", "1.0")),
            [
                ("a@1.0", dep("b", "1.0").as_str()),
                ("b@1.0", &dep("a", "1.0")),
                ("m@1.0", &dep("b", "1.0")),
            ],
        )
        .await
    }

    #[tokio::test]
    async fn cycles_are_worked_out_where_a_module_is_shown() {
        let graph = mutual().await;
        // Each of the two modules is under the other, where the other is a cycle. Bazel 9.3.3
        // also has `b (cycle)` under the first `a`, and each of the cycles twice.
        let paths = "<root> (root@1.0)\n\
                     ├───a@1.0 # \n\
                     │   └───b@1.0 # \n\
                     │       └───a@1.0 (cycle) \n\
                     └───b@1.0 # \n\
                     \u{20}   └───a@1.0 # \n\
                     \u{20}       └───b@1.0 (cycle) \n\
                     \n";
        assert_eq!(output(&graph, &["all_paths", "a", "b"]).await, paths);
        // A module that is too deep is shown if it is a target, as these are.
        assert_eq!(output(&graph, &["explain", "a", "b"]).await, paths);
        assert_eq!(
            output(&graph, &["all_paths", "a", "b", "--nocycles"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 # \n\
             │   └───b@1.0 # \n\
             └───b@1.0 # \n\
             \u{20}   └───a@1.0 # \n\
             \n"
        );
        // A graph has each dependency once, wherever the modules are shown.
        assert_eq!(
            output(&graph, &["all_paths", "a", "b", "--output=graph"]).await,
            r#"digraph mygraph {
  node [ shape=box ]
  edge [ fontsize=8 ]
  "<root>" [ label="<root> (root@1.0)" ]
  "<root>" -> "a@1.0" [  ]
  "<root>" -> "b@1.0" [  ]
  "a@1.0" [ shape=diamond style=solid ]
  "a@1.0" -> "b@1.0" [  ]
  "b@1.0" [ shape=diamond style=solid ]
  "b@1.0" -> "a@1.0" [  ]
}
"#
        );

        // `b` leads to nothing above the first `a`, under which Bazel 9.3.3 has only
        // `b (cycle)`: what it found under the `a` that is below `b`.
        let graph = mutual_below().await;
        assert_eq!(
            output(&graph, &["explain", "a", "b"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 # \n\
             │   └───b@1.0 # \n\
             │       └───a@1.0 (cycle) \n\
             └───m@1.0 \n\
             \u{20}   └───b@1.0 # \n\
             \u{20}       └───a@1.0 # \n\
             \u{20}           └───b@1.0 (cycle) \n\
             \n"
        );
    }

    #[tokio::test]
    async fn cyclic_paths_end_as_json() {
        // Bazel 9.3.3 overflows its stack on this.
        let graph = mutual().await;
        let module = |key: &str, rest: &str| {
            let name = key.split('@').next().unwrap();
            format!(
                r#"{{"key": "{key}", "name": "{name}", "version": "1.0", "apparentName": "{name}", {rest}}}"#
            )
        };
        let cycle = |key: &str| module(key, r#""unexpanded": true"#);
        let expanded = |key: &str, dependencies: &str, cycles: &str| {
            module(
                key,
                &format!(
                    r#""dependencies": [{dependencies}], "indirectDependencies": [], "cycles": [{cycles}]"#
                ),
            )
        };
        let a = expanded("a@1.0", &expanded("b@1.0", "", &cycle("a@1.0")), "");
        let b = expanded("b@1.0", &expanded("a@1.0", "", &cycle("b@1.0")), "");
        let expected = format!(
            r#"{{"key": "<root>", "name": "root", "version": "1.0", "apparentName": "root",
                "dependencies": [{a}, {b}], "indirectDependencies": [], "cycles": [],
                "root": true}}"#
        );
        let expected: serde_json::Value = serde_json::from_str(&expected).unwrap();
        for subcommand in ["all_paths", "explain"] {
            let json = output(&graph, &[subcommand, "a", "b", "--output=json"]).await;
            let json: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(json, expected, "{subcommand}");
        }
    }

    /// Checks that, in the JSON of a result, a module is a cycle exactly where it is under
    /// itself, and that nothing is under a cycle. `above` are the modules that lead to `module`.
    fn check_cycles(module: &serde_json::Value, above: &mut Vec<String>, cycles: bool) {
        let key = module["key"].as_str().unwrap().to_owned();
        if module["unexpanded"] == true {
            assert_eq!(module.get("dependencies"), None, "{module}");
            return;
        }
        above.push(key);
        for kind in ["dependencies", "indirectDependencies"] {
            for dependency in module[kind].as_array().unwrap() {
                let key = dependency["key"].as_str().unwrap();
                assert!(
                    !above.iter().any(|above| above == key),
                    "{above:?} -> {key}"
                );
                check_cycles(dependency, above, cycles);
            }
        }
        let cyclic = module["cycles"].as_array().unwrap();
        assert!(cycles || cyclic.is_empty(), "{above:?}: {cyclic:?}");
        for cycle in cyclic {
            let key = cycle["key"].as_str().unwrap();
            assert!(above.iter().any(|above| above == key), "{above:?} -> {key}");
            assert_eq!(cycle["unexpanded"], true, "{cycle}");
            assert_eq!(cycle.get("dependencies"), None, "{cycle}");
        }
        // A module is under a module once for each kind of dependency.
        let children = ["dependencies", "indirectDependencies", "cycles"]
            .into_iter()
            .flat_map(|kind| {
                let children = module[kind].as_array().unwrap().iter();
                children.map(move |child| (kind, child["key"].as_str().unwrap()))
            })
            .collect::<Vec<_>>();
        let distinct = children.iter().collect::<HashSet<_>>();
        assert_eq!(children.len(), distinct.len(), "{above:?}: {children:?}");
        above.pop();
    }

    #[tokio::test]
    async fn a_module_is_a_cycle_only_under_itself() {
        // Every module depends on the built-in module, which depends on `tools_dep`.
        let files = registry_files([
            ("a@1.0", dep("b", "1.0").as_str()),
            ("b@1.0", &(dep("a", "1.0") + &dep("c", "1.0"))),
            ("c@1.0", &dep("a", "1.0")),
            ("m@1.0", &dep("b", "1.0")),
            ("tools_dep@1.0", &dep("c", "1.0")),
        ]);
        let root = "module(name = 'root', version = '1.0')\n".to_owned()
            + &dep("a", "1.0")
            + &dep("m", "1.0");
        let tools = dep("tools_dep", "1.0");
        let (graph, _) =
            resolve_files_with_tools(&root, &tools, &files, Path::new("/ws"), &options()).await;
        let graph = graph.unwrap();
        for targets in [
            &["a"][..],
            &["a", "b"],
            &["a", "b", "c"],
            &["c", "m"],
            &["bazel_tools", "c"],
            &["bazel_tools", "tools_dep", "a"],
        ] {
            for subcommand in ["all_paths", "explain", "path", "deps"] {
                for options in [
                    &[][..],
                    &["--nocycles"],
                    &["--depth=2"],
                    &["--include_builtin"],
                    &["--include_builtin", "--depth=1"],
                    &["--from=b,m"],
                ] {
                    let builtin = options.contains(&"--include_builtin");
                    if !builtin && targets.contains(&"bazel_tools") {
                        continue;
                    }
                    let args = [&[subcommand, "--output=json"], targets, options].concat();
                    let json = output(&graph, &args).await;
                    let Ok(json) = serde_json::from_str::<serde_json::Value>(&json) else {
                        assert_eq!(json, "No path found to the specified target modules.\n");
                        continue;
                    };
                    let cycles = !options.contains(&"--nocycles");
                    check_cycles(&json, &mut Vec::new(), cycles);
                    // The text has a line for each module of the JSON.
                    let text = output(&graph, &[&args[..1], &args[2..]].concat()).await;
                    let modules = json.to_string().matches("\"key\":").count();
                    assert_eq!(text.lines().count(), modules + 1, "{args:?}\n{text}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_module_names_its_own_repository() {
        // Bazel 9.3.3 rejects these arguments, with "No module with the apparent repo name".
        let graph = diamond().await;
        let from_root = "<root> (root@1.0)\n├───a@1.0 \n└───b@1.0 \n\n";
        for args in [
            &["deps", "<root>", "--depth=1"][..],
            &["deps", "@root", "--depth=1"],
            &["graph", "--from=@root", "--depth=1"],
            &["graph", "--base_module=@root", "--depth=1"],
        ] {
            assert_eq!(output(&graph, args).await, from_root, "{args:?}");
        }
        // `b` is the module that `b` calls `b`, and that `d` depends on by that name.
        for base in ["b", "d"] {
            let base = format!("--base_module={base}");
            assert_eq!(
                output(&graph, &["deps", "@b", &base, "--depth=1"]).await,
                "<root> (root@1.0)\n└───b@1.0 \n\n",
                "{base}"
            );
        }
        // `a` has no name for `b`, nor for the root module.
        for name in ["@b", "@root"] {
            assert_eq!(
                error(&graph, &["deps", name, "--base_module=a"]).await,
                format!(
                    "In module argument {name}: No module with the apparent repo name {name} \
                     exists in the dependency graph. Type 'razel help mod' for syntax and help."
                )
            );
        }

        // The name is the one that the module gives its repository, which isn't the module's
        // name here.
        let root = "module(name = 'root', version = '1.0', repo_name = 'me')\n".to_owned()
            + &dep("a", "1.0");
        let graph = resolve_ok(&root, [("a@1.0", "")]).await;
        assert_eq!(
            output(&graph, &["deps", "@me"]).await,
            "<root> (root@1.0)\n└───a@1.0 \n\n"
        );
        assert_eq!(
            error(&graph, &["deps", "@root"]).await,
            "In module argument @root: No module with the apparent repo name @root exists in \
             the dependency graph. Type 'razel help mod' for syntax and help."
        );
        // The main repository has no definition to show, as in Bazel.
        assert_eq!(
            error(&graph, &["show_repo", "@me"]).await,
            "In repo argument @me: no such repo. Type 'razel help mod' for syntax and help."
        );
    }

    #[tokio::test]
    async fn path_commands_show_how_modules_are_reached() {
        let graph = diamond().await;
        // Every module that depends on a target, by its shortest path.
        assert_eq!(
            output(&graph, &["all_paths", "c"]).await,
            "<root> (root@1.0)\n\
             ├───a@1.0 \n\
             │   └───c@2.0 # \n\
             └───b@1.0 \n\
             \u{20}   └───c@2.0 # \n\
             \n"
        );
        // The shortest path to each target.
        assert_eq!(
            output(&graph, &["path", "c", "d"]).await,
            "<root> (root@1.0)\n\
             └───a@1.0 \n\
             \u{20}   └───c@2.0 # \n\
             \u{20}       └───d@1.0 # \n\
             \n"
        );
        // `explain` shows one level, then the modules that depend on the target.
        assert_eq!(
            output(&graph, &["explain", "d", "--verbose"]).await,
            "<root> (root@1.0)\n\
             └───a@1.0 \n\
             \u{20}   └───c@2.0 (was 1.0, cause b@1.0)\n\
             \u{20}       └───d@1.0 # \n\
             \n"
        );
        assert_eq!(
            output(&graph, &["explain", "d"]).await,
            output(&graph, &["all_paths", "d", "--depth=1"]).await
        );
        assert_eq!(
            output(&graph, &["explain", "c@1.0", "--include_unused"]).await,
            "<root> (root@1.0)\n\
             └───a@1.0 \n\
             \u{20}   └───c@1.0 # (unused) \n\
             \n"
        );

        assert_eq!(
            output(&graph, &["path"]).await,
            "No target modules specified.\n"
        );
        assert_eq!(
            output(&graph, &["path", "a", "--from=d"]).await,
            "No path found to the specified target modules.\n"
        );
    }

    #[tokio::test]
    async fn shows_extension_usages() {
        let root = "module(name = 'root', version = '1.0')\n".to_owned()
            + &dep("a", "1.0")
            + "ext = use_extension('@a//:ext.bzl', 'ext')\n\
               use_repo(ext, 'zeta', local = 'alpha')\n\
               rule = use_repo_rule('//:rule.bzl', 'rule')\n\
               rule(name = 'made')";
        let a = "ext = use_extension('//:ext.bzl', 'ext')\nuse_repo(ext, 'alpha')";
        let graph = resolve_ok(&root, [("a@1.0", a)]).await;
        assert_eq!(
            output(&graph, &["graph", "--extension_info=usages"]).await,
            "<root> (root@1.0)\n\
             ├───$@@//:MODULE.bazel%//:rule.bzl rule \n\
             ├───$@@a+//:ext.bzl%ext \n\
             └───a@1.0 \n\
             \u{20}   └───$@@a+//:ext.bzl%ext \n\
             \n"
        );
        assert_eq!(
            output(&graph, &["graph", "--extension_info=repos"]).await,
            "<root> (root@1.0)\n\
             ├───$@@//:MODULE.bazel%//:rule.bzl rule \n\
             │   └───made\n\
             ├───$@@a+//:ext.bzl%ext \n\
             │   ├───alpha\n\
             │   └───zeta\n\
             └───a@1.0 \n\
             \u{20}   └───$@@a+//:ext.bzl%ext \n\
             \u{20}       └───alpha\n\
             \n"
        );
        let json = output(
            &graph,
            &["graph", "--extension_info=repos", "--output=json"],
        )
        .await;
        // Like Bazel, a module's dependencies come before its extensions, so that an extension
        // counts as seen under the dependency.
        assert!(
            json.contains(
                r#"      "cycles": [],
      "extensionUsages": [
        {
          "key": "@@a+//:ext.bzl%ext",
          "unexpanded": false,
          "used_repos": [
            "alpha"
          ]
        }
      ]
    }
  ],"#
            ),
            "{json}"
        );
        assert!(
            json.ends_with(
                r#"    {
      "key": "@@a+//:ext.bzl%ext",
      "unexpanded": true,
      "used_repos": [
        "alpha",
        "zeta"
      ]
    }
  ],
  "root": true
}
"#
            ),
            "{json}"
        );
        let dot = output(
            &graph,
            &["graph", "--extension_info=repos", "--output=graph"],
        )
        .await;
        assert!(
            dot.contains(
                "  subgraph \"cluster_@@a+//:ext.bzl%ext\" {\n\
                 \u{20}   label=\"@@a+//:ext.bzl%ext\"\n\
                 \u{20}   \"@@a+//:ext.bzl%ext%alpha\" [ label=\"alpha\" ]\n\
                 \u{20}   \"@@a+//:ext.bzl%ext%zeta\" [ label=\"zeta\" ]\n\
                 \u{20} }\n\
                 \u{20} \"<root>\" -> \"@@a+//:ext.bzl%ext%alpha\"\n"
            ),
            "{dot}"
        );

        // What takes evaluating an extension isn't supported yet.
        for args in [
            &["graph", "--extension_info=all"][..],
            &["show_extension", "a//:ext.bzl%ext"],
            &["tidy"],
            &["show_repo", "@made"],
            &["dump_repo_mapping", "a++ext+alpha"],
        ] {
            let error = error(&graph, args).await;
            assert!(
                error.contains("razel can't evaluate module extensions yet"),
                "{args:?}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_bad_arguments_like_bazel() {
        let graph = diamond().await;
        let help = "Type 'razel help mod' for syntax and help.";
        for (args, message) in [
            (
                &[][..],
                format!("No subcommand specified, choose one of : {SUBCOMMANDS}."),
            ),
            (
                &["bogus"],
                format!("Invalid subcommand, choose one from : {SUBCOMMANDS}."),
            ),
            (
                &["graph", "a"],
                format!("the 'graph' command doesn't take extra arguments. {help}"),
            ),
            (
                &["deps", "nonexistent"],
                format!(
                    "In module argument nonexistent: Module nonexistent does not exist in the \
                     dependency graph. {help}"
                ),
            ),
            (
                &["deps", "c@9.9"],
                format!(
                    "In module argument c@9.9: Module version c@9.9 does not exist, available \
                     versions: [c@2.0]. {help}"
                ),
            ),
            (
                &["deps", "c@1.0"],
                format!(
                    "In module argument c@1.0: Module version c@1.0 is unused as a result of \
                     module resolution. Use the --include_unused flag to include it. {help}"
                ),
            ),
            (
                &["deps", "c@"],
                format!(
                    "In module argument c@: invalid argument 'c@': use _ for the empty version. \
                     {help}"
                ),
            ),
            (
                &["deps", "@nope"],
                format!(
                    "In module argument @nope: No module with the apparent repo name @nope \
                     exists in the dependency graph. {help}"
                ),
            ),
            (
                &["deps", "@@nope+"],
                format!(
                    "In module argument @@nope+: No module with the canonical repo name @@nope+ \
                     exists in the dependency graph. {help}"
                ),
            ),
            (
                &["graph", "--from=a,nonexistent"],
                format!(
                    "In --from [a, nonexistent] option: Module nonexistent does not exist in \
                     the dependency graph. {help}"
                ),
            ),
            (
                &["graph", "--base_module=nonexistent"],
                format!(
                    "In --base_module nonexistent option: Module nonexistent does not exist in \
                     the dependency graph. (Note that unused modules cannot be used here). {help}"
                ),
            ),
            (
                &["graph", "--output=streamed_proto"],
                format!(
                    "Invalid --output 'streamed_proto' for the 'graph' subcommand. Only 'text', \
                     'json', and 'graph' are supported. {help}"
                ),
            ),
        ] {
            assert_eq!(error(&graph, args).await, message, "{args:?}");
        }

        // The root module is the module of its name, and of no version.
        assert_eq!(
            output(&graph, &["deps", "root", "<ROOT>", "--depth=1"]).await,
            output(&graph, &["graph", "--depth=1"]).await
        );
        assert!(TestCli::try_parse_from(["mod", "graph", "--charset=latin1"]).is_err());
    }

    #[test]
    fn parses_module_arguments() {
        let key =
            |name: &str, version: &str| ModuleKey::new(name, Version::parse(version).unwrap());
        for (arg, expected) in [
            ("<root>", ModuleArg::Specific(ModuleKey::ROOT)),
            ("a", ModuleArg::AllVersions("a".to_owned())),
            ("a@1.0", ModuleArg::Specific(key("a", "1.0"))),
            ("a@_", ModuleArg::Specific(key("a", ""))),
            ("@a", ModuleArg::Apparent(ApparentRepo::new("a"))),
            ("@@a+", ModuleArg::Canonical(CanonicalRepo::new("a+"))),
            ("@@", ModuleArg::Canonical(MAIN_REPO)),
        ] {
            let parsed = ModuleArg::parse(arg).unwrap();
            assert_eq!(parsed, expected, "{arg}");
            assert_eq!(parsed.to_string(), arg);
        }
        for arg in ["a@", "a@1_0", "@a+b", "@@a b", "@"] {
            let error = ModuleArg::parse(arg).unwrap_err();
            assert!(
                error.starts_with(&format!("invalid argument '{arg}': ")),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn graph_of_a_module_without_dependencies_is_the_root_module() {
        let (graph, _) = resolve_files("", &[], Path::new("/ws"), &options()).await;
        assert_eq!(output(&graph.unwrap(), &["graph"]).await, "<root> (@_)\n\n");
    }
}
