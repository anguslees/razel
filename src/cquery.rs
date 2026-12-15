use crate::bazel::config::{
    BuildConfiguration, ConfigurationKey, ConfigurationKind, ConfigurationRequirements,
    ConfigurationValue,
};
use crate::bazel::label::{
    CanonicalLabel, CanonicalRepo, MAIN_REPO_ROOT, Repo, TargetPattern, TargetPatternKind,
};
use crate::bazel::rule::{
    AttributeDependency, AttributeSchema, AttributeTransition, AttributeValue, AttributeValuePart,
    ConditionMatch, DirectAttributeValue, Rule,
};
use crate::bazel::target::Target;
use crate::query::{QueryError, QueryOutput};
use crate::query_engine::{
    Dependencies, Order, QueryEnvironment, QueryResults, QueryTarget, Scope, failure,
};
use crate::query_syntax::Expr;
use crate::stream_dispatch::Dispatch;
use crate::workspace::{ExpandedTarget, ExpandedTargetKind, LoadedTarget, Workspace};
use futures::FutureExt;
use futures::future::join_all;
use futures::stream::{BoxStream, StreamExt};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use tokio::io::{AsyncWrite, AsyncWriteExt};

#[derive(Debug)]
pub(crate) struct Configurations {
    target: Arc<BuildConfiguration>,
    exec: BuildConfiguration,
    target_constraints: BTreeSet<CanonicalLabel<'static>>,
    target_platform_explicit: bool,
    /// The CPU of the target platform, as Bazel's `$(TARGET_CPU)`.
    target_platform_cpu: String,
}

impl Configurations {
    pub(crate) async fn new(
        workspace: &Arc<Workspace>,
        options: &crate::BuildOptions,
    ) -> anyhow::Result<Self> {
        let target_platform_explicit = options.platform.is_some();
        let mut values = BTreeMap::from([
            (
                ConfigurationKey::Native("cpu".into()),
                ConfigurationValue::String(options.cpu.clone()),
            ),
            (
                ConfigurationKey::Native("compilation_mode".into()),
                ConfigurationValue::String(options.compilation_mode.clone()),
            ),
            (
                ConfigurationKey::Native("force_pic".into()),
                ConfigurationValue::String(
                    options
                        .no_force_pic
                        .map_or(options.force_pic.unwrap_or(false), |disabled| !disabled)
                        .to_string(),
                ),
            ),
        ]);
        for (key, value) in &options.defines {
            values.insert(
                ConfigurationKey::Define(key.clone().into()),
                ConfigurationValue::String(value.clone()),
            );
        }
        let mut target_constraints = BTreeSet::new();
        let mut target_platform_cpu = host_platform_cpu().to_owned();

        if let Some(platform) = &options.platform {
            let label =
                crate::bazel::label::parse_label(platform, &MAIN_REPO_ROOT).map_err(|error| {
                    anyhow::anyhow!("invalid target platform `{platform}`: {error}")
                })?;
            let repository = workspace.main_repo().await?;
            let platform_label = repository
                .resolve_label(label)
                .ok_or_else(|| {
                    anyhow::anyhow!("unknown repository in target platform `{platform}`")
                })?
                .into_owned();
            let actual = resolve_direct_alias(workspace, &platform_label).await?;
            let loaded = workspace
                .load_target(&actual)
                .await?
                .ok_or_else(|| anyhow::anyhow!("target platform `{platform}` does not exist"))?;
            let Some(rule) = loaded.target.as_rule() else {
                anyhow::bail!("target platform `{platform}` is not a platform rule");
            };
            if rule.rule_class().native_name() != Some("platform") {
                anyhow::bail!("target platform `{platform}` is not a platform rule");
            }
            reject_explicit_attribute(rule, "parents", "platform inheritance")?;
            reject_explicit_attribute(rule, "flags", "platform flags")?;
            let constraints = resolve_constraint_values(
                workspace,
                crate::bazel::config::label_list(rule, "constraint_values")?,
                || format!("target platform `{platform}`"),
            )
            .await?;
            target_platform_cpu = platform_cpu(&repository, &constraints);
            target_constraints = constraints.into_keys().collect();
            values.insert(
                ConfigurationKey::Native("platforms".into()),
                ConfigurationValue::List(vec![ConfigurationValue::Label(platform_label)]),
            );
        }

        let target = Arc::new(BuildConfiguration::new(values));
        let exec = target.transition([
            (
                ConfigurationKey::Native("cpu".into()),
                Some(ConfigurationValue::String(options.host_cpu.clone())),
            ),
            (
                ConfigurationKey::Native("compilation_mode".into()),
                Some(ConfigurationValue::String(
                    options.host_compilation_mode.clone(),
                )),
            ),
            (
                ConfigurationKey::Native("force_pic".into()),
                Some(ConfigurationValue::String("false".into())),
            ),
            (
                ConfigurationKey::Native("is_exec_configuration".into()),
                Some(ConfigurationValue::String("true".into())),
            ),
            (ConfigurationKey::Native("platforms".into()), None),
        ]);

        Ok(Self {
            target,
            exec,
            target_constraints,
            target_platform_explicit,
            target_platform_cpu,
        })
    }

    pub(crate) fn get(&self, kind: ConfigurationKind) -> Option<&BuildConfiguration> {
        match kind {
            ConfigurationKind::Target => Some(&self.target),
            ConfigurationKind::Exec => Some(&self.exec),
            ConfigurationKind::Null => None,
        }
    }

    /// The target platform, if one was given.
    pub(crate) fn target_platform(&self) -> Option<&CanonicalLabel<'static>> {
        match self
            .target
            .get(&ConfigurationKey::Native("platforms".into()))?
        {
            ConfigurationValue::List(platforms) => match platforms.first()? {
                ConfigurationValue::Label(platform) => Some(platform),
                _ => None,
            },
            _ => None,
        }
    }

    /// The CPU of the platform that configuration `kind` builds for, as Bazel's `$(TARGET_CPU)`.
    /// Razel runs actions on the host, so the execution platform is the host's.
    pub(crate) fn platform_cpu(&self, kind: ConfigurationKind) -> &str {
        match kind {
            ConfigurationKind::Target => &self.target_platform_cpu,
            ConfigurationKind::Exec | ConfigurationKind::Null => host_platform_cpu(),
        }
    }

    pub(crate) fn display(&self, kind: ConfigurationKind) -> &str {
        match kind {
            ConfigurationKind::Target => self.target.checksum(),
            ConfigurationKind::Exec => self.exec.checksum(),
            ConfigurationKind::Null => "null",
        }
    }

    fn matches(
        &self,
        kind: ConfigurationKind,
        requirements: &ConfigurationRequirements<'_>,
    ) -> bool {
        self.get(kind).is_some_and(|configuration| {
            configuration.matches_options(requirements)
                && requirements.constraints.iter().all(|constraint| {
                    kind == ConfigurationKind::Target
                        && self.target_constraints.contains(constraint)
                })
        })
    }

    /// Matches `conditions` against configuration `kind`. The matches borrow the conditions.
    pub(crate) fn match_conditions<'c>(
        &self,
        kind: ConfigurationKind,
        conditions: &'c BTreeMap<CanonicalLabel<'_>, Condition>,
    ) -> anyhow::Result<BTreeMap<CanonicalLabel<'c>, Option<ConditionMatch<'c>>>> {
        conditions
            .iter()
            .map(|(label, condition)| {
                let requirements = condition.requirements()?;
                let matched = self.matches(kind, &requirements);
                Ok((
                    label.as_borrowed(),
                    matched.then_some(ConditionMatch { requirements }),
                ))
            })
            .collect()
    }
}

/// Why a rule is incompatible with the target platform.
pub(crate) struct Incompatibility<'r> {
    /// The constraints of its `target_compatible_with`, as written.
    pub(crate) constraints: Vec<CanonicalLabel<'r>>,
    /// The constraint values that the target platform lacks, after following aliases.
    pub(crate) unsatisfied: Vec<CanonicalLabel<'static>>,
}

/// The CPU of the host platform: its value for `@platforms//cpu:cpu`, as Bazel detects it.
fn host_platform_cpu() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "x86_32",
        "powerpc64" if cfg!(target_endian = "little") => "ppc64le",
        "powerpc" | "powerpc64" => "ppc",
        architecture => architecture,
    }
}

/// The CPU of a platform with `constraints`, mapping values to their settings: the name of its
/// value for `@platforms//cpu:cpu`, or nothing.
fn platform_cpu(
    main: &crate::bazel::repo::Repository<'_>,
    constraints: &BTreeMap<CanonicalLabel<'static>, CanonicalLabel<'static>>,
) -> String {
    let platforms = main
        .resolve_repo(&crate::bazel::label::ApparentRepo::new("platforms"))
        .unwrap_or(crate::bazel::label::CanonicalRepo::new("platforms"));
    constraints
        .iter()
        .find(|(_, setting)| {
            setting.repo == platforms && setting.package() == "cpu" && setting.name() == "cpu"
        })
        .map(|(value, _)| value.name().to_owned())
        .unwrap_or_default()
}

/// The target of a select() key after following aliases: a `config_setting` or
/// `constraint_value`. Its requirements borrow from it, so it stays loaded while they are used.
pub(crate) struct Condition {
    target: LoadedTarget,
    /// The `values` entry for `platforms`, as the platform's canonical label.
    platform: Option<String>,
    /// The constraint values, resolved through aliases.
    constraints: BTreeSet<CanonicalLabel<'static>>,
}

impl Condition {
    fn requirements(&self) -> anyhow::Result<ConfigurationRequirements<'_>> {
        let mut requirements = match self.target.target.as_rule() {
            Some(rule) if rule.rule_class().native_name() == Some("config_setting") => {
                ConfigurationRequirements::from_rule(rule)?
            }
            _ => ConfigurationRequirements::default(),
        };
        if let Some(platform) = &self.platform {
            requirements.values.insert("platforms", platform);
        }
        requirements.constraints = self
            .constraints
            .iter()
            .map(CanonicalLabel::as_borrowed)
            .collect();
        Ok(requirements)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ConfiguredTarget {
    pub(crate) target: ExpandedTarget,
    pub(crate) configuration: ConfigurationKind,
}

impl ConfiguredTarget {
    pub(crate) fn new(loaded: LoadedTarget, requested: ConfigurationKind) -> Self {
        let configuration = match &loaded.target {
            Target::SourceFile(_) => ConfigurationKind::Null,
            Target::Rule(rule)
                if matches!(
                    rule.rule_class().native_name(),
                    Some("constraint_setting" | "constraint_value")
                ) =>
            {
                ConfigurationKind::Exec
            }
            Target::Rule(_) | Target::GeneratedFile(_) => requested,
        };
        Self {
            target: loaded.expanded,
            configuration,
        }
    }
}

impl QueryTarget for ConfiguredTarget {
    type Key = (CanonicalLabel<'static>, ConfigurationKind);

    fn key(&self) -> Self::Key {
        (self.target.label.clone(), self.configuration)
    }

    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        (&self.target.label, self.configuration).cmp(&(&other.target.label, other.configuration))
    }
}

type CqueryStream<'a> = QueryResults<'a, ConfiguredTarget>;
/// The configured targets of the universe, shared rather than copied between its readers.
type UniverseStream<'a> = BoxStream<'a, Result<Arc<ConfiguredTarget>, String>>;

#[cfg(test)]
thread_local! {
    /// How many configured targets have been analyzed on this thread, so tests can check that
    /// analysis is not repeated.
    static ANALYZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Borrowed state for configured analysis. It holds no readers of shared streams, so long-lived
/// traversal streams can copy it without holding back buffers.
#[derive(Clone, Copy)]
pub(crate) struct Analysis<'a> {
    pub(crate) workspace: &'a Arc<Workspace>,
    pub(crate) configurations: &'a Configurations,
    pub(crate) universe: &'a [&'a str],
}

/// The environment of `cquery`, whose targets are those of the universe: the configured closure
/// of the expression's target patterns. `aquery` extends it.
///
/// Configured queries are evaluated in [`Order::Any`]: like Bazel's, they yield patterns in the
/// order the universe is traversed.
#[derive(Clone)]
pub(crate) struct ConfiguredEnvironment<'a> {
    analysis: Analysis<'a>,
    /// The universe, traversed and analyzed once however many patterns read it. Each target goes
    /// only to the readers that want it, such as the patterns that match it, so a pattern that
    /// isn't being read, like the right operand of a union while its left one is, holds only its
    /// own matches.
    universe: Dispatch<'a, UniverseStream<'a>>,
    /// The repository of each universe pattern that names an apparent one, resolved in advance
    /// so that patterns can match targets as the universe is traversed. Each pattern reports its
    /// error when it is read.
    repositories: Arc<HashMap<&'a str, Result<CanonicalRepo<'static>, String>>>,
}

impl<'a> ConfiguredEnvironment<'a> {
    /// An environment whose universe is not traversed until a pattern reads it. Every reader must
    /// be created before reading starts, as a reader only gets the targets traversed after it is
    /// created; evaluation creates them all before reading any.
    pub(crate) async fn new(analysis: Analysis<'a>) -> Self {
        Self::with_universe(analysis, analysis.walk_universe()).await
    }

    /// An environment whose universe is `universe`: `analysis`'s traversal of its universe, which
    /// a command may check as it is traversed. Patterns read errors in it as they do traversal
    /// errors.
    pub(crate) async fn with_universe(analysis: Analysis<'a>, universe: CqueryStream<'a>) -> Self {
        let apparent = analysis
            .universe
            .iter()
            .filter_map(|&text| {
                match crate::bazel::label::parse_target_pattern(text, &MAIN_REPO_ROOT) {
                    Ok(TargetPattern {
                        repo: Repo::Apparent(apparent),
                        ..
                    }) => Some((text, apparent)),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        let mut repositories = HashMap::new();
        if !apparent.is_empty() {
            let main = analysis
                .workspace
                .main_repo()
                .await
                .map_err(|error| error.to_string());
            for (text, apparent) in apparent {
                let repository = match &main {
                    Ok(main) => main
                        .resolve_repo(&apparent)
                        .map(CanonicalRepo::into_owned)
                        .ok_or_else(|| format!("Unknown apparent repository `{apparent}`")),
                    Err(error) => Err(error.clone()),
                };
                repositories.insert(text, repository);
            }
        }
        Self {
            analysis,
            universe: Dispatch::new(universe.map(|result| result.map(Arc::new)).boxed()),
            repositories: Arc::new(repositories),
        }
    }

    /// A reader of the universe's targets that `accepts` accepts, and every error.
    fn read_universe(
        &self,
        accepts: impl Fn(&ConfiguredTarget) -> bool + Send + 'a,
    ) -> CqueryStream<'a> {
        self.universe
            .reader(move |result| result.as_ref().map_or(true, |target| accepts(target)))
            // Copy only the targets that the reader takes.
            .map(|result| result.map(Arc::unwrap_or_clone))
            .boxed()
    }

    fn eval_config(
        &self,
        scope: &Scope<'a, Self>,
        args: &'a [chumsky::span::Spanned<Expr<'a>>],
    ) -> CqueryStream<'a> {
        if args.len() != 2 {
            return failure("config() expects two arguments");
        }
        let selector = match &args[1].inner {
            Expr::String(selector) => *selector,
            _ => return failure("config() configuration must be target, null, or a checksum"),
        };
        let configurations = self.analysis.configurations;
        let mut values = scope.eval(&args[0].inner, Order::Any);
        // While the values are read, only the targets in the configuration wait to be read.
        let mut universe = self.read_universe(move |target| match selector {
            "target" => target.configuration == ConfigurationKind::Target,
            "null" => target.configuration == ConfigurationKind::Null,
            prefix => {
                target.configuration != ConfigurationKind::Null
                    && configurations
                        .display(target.configuration)
                        .starts_with(prefix)
            }
        });
        async_stream::stream! {
            let mut requested = match selector {
                "target" => Some(ConfigurationKind::Target),
                "null" => Some(ConfigurationKind::Null),
                _ => None,
            };
            let mut labels = HashSet::new();
            while let Some(result) = values.next().await {
                match result {
                    Ok(target) => { labels.insert(target.target.label); }
                    Err(error) => yield Err(error),
                }
            }
            let mut found = false;
            while let Some(result) = universe.next().await {
                match result {
                    // Every target here is in a configuration that the selector matches.
                    Ok(target) => {
                        if requested.is_some_and(|kind| kind != target.configuration) {
                            yield Err(format!("configuration prefix `{selector}` is ambiguous"));
                            return;
                        }
                        requested = Some(target.configuration);
                        if labels.remove(&target.target.label) {
                            found = true;
                            yield Ok(target);
                        }
                    }
                    Err(error) => yield Err(error),
                }
            }
            if requested.is_none() {
                yield Err(format!("unknown configuration `{selector}`"));
            } else if !found {
                yield Err(format!("no targets found in configuration `{selector}`"));
            }
        }
        .boxed()
    }
}

impl<'a> QueryEnvironment<'a> for ConfiguredEnvironment<'a> {
    type Target = ConfiguredTarget;

    fn command(&self) -> &'static str {
        "cquery"
    }

    fn pattern(&self, text: &'a str, _order: Order) -> CqueryStream<'a> {
        let pattern = match crate::bazel::label::parse_target_pattern(text, &MAIN_REPO_ROOT) {
            Ok(pattern) => pattern,
            Err(error) => return failure(error.to_string()),
        };
        let repository = match &pattern.repo {
            Repo::Canonical(repo) => repo.clone().into_owned(),
            Repo::Apparent(_) => match self.repositories.get(text) {
                Some(Ok(repo)) => repo.clone(),
                Some(Err(error)) => return failure(error.clone()),
                None => return failure(format!("pattern `{text}` is not in the universe")),
            },
        };
        self.read_universe(move |target| {
            let label = &target.target.label;
            let package_matches = label.package() == pattern.package
                || (pattern.include_subpackages
                    && (pattern.package.is_empty()
                        || label
                            .package()
                            .strip_prefix(pattern.package.as_ref())
                            .is_some_and(|suffix| suffix.starts_with('/'))));
            let kind_matches = match &pattern.target_kind {
                TargetPatternKind::Exact(name) => label.name() == name,
                TargetPatternKind::AllRules => {
                    matches!(target.target.kind, ExpandedTargetKind::Rule(_))
                }
                TargetPatternKind::AllTargets => true,
            };
            label.repo == repository && package_matches && kind_matches
        })
    }

    fn dependencies(&self) -> Dependencies<'a, ConfiguredTarget> {
        // Bazel's cquery also yields deps() breadth first. Analysis errors and cycles in the
        // closure surface first, from the universe traversal behind the roots' patterns.
        let analysis = self.analysis;
        Box::new(move |target| async move { analysis.dependencies(&target).await }.boxed())
    }

    fn function(
        &self,
        scope: &Scope<'a, Self>,
        name: &'a str,
        args: &'a [chumsky::span::Spanned<Expr<'a>>],
        _order: Order,
    ) -> Option<CqueryStream<'a>> {
        match name {
            "config" => Some(self.eval_config(scope, args)),
            _ => None,
        }
    }
}

impl<'a> Analysis<'a> {
    /// Traverses and analyzes the configured closure of the universe's patterns.
    pub(crate) fn walk_universe(&self) -> CqueryStream<'a> {
        let analysis = *self;
        let roots = async_stream::stream! {
            for pattern in analysis.universe {
                let pattern = match crate::bazel::label::parse_target_pattern(pattern, &MAIN_REPO_ROOT) {
                    Ok(pattern) => pattern,
                    Err(error) => {
                        yield Err(error.to_string());
                        return;
                    }
                };
                // The expander fails for an exact pattern whose target does not exist.
                let mut expanded = analysis.workspace.clone().expand_pattern(pattern);
                while let Some(target) = expanded.next().await {
                    yield match target {
                        // The expander still holds this package, so the lookup reuses it.
                        Ok(target) => analysis
                            .required_target(&target.label)
                            .await
                            .map(|loaded| ConfiguredTarget::new(loaded, ConfigurationKind::Target))
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(error.to_string()),
                    };
                }
            }
        }.boxed();
        self.walk(roots)
    }

    /// Walks the configured closure of `roots` depth first, failing on cycles. Each target is
    /// resolved before it is yielded; only traversal keys and the active frontier are retained.
    fn walk(&self, mut roots: CqueryStream<'a>) -> CqueryStream<'a> {
        let analysis = *self;
        async_stream::stream! {
            let mut visited = HashSet::new();
            let mut active = HashSet::new();
            while let Some(root) = roots.next().await {
                let root = match root {
                    Ok(root) => root,
                    Err(error) => { yield Err(error); return; }
                };
                let mut pending = vec![(root, false)];
                while let Some((target, exiting)) = pending.pop() {
                    let key = target.key();
                    if exiting {
                        active.remove(&key);
                        continue;
                    }
                    if active.contains(&key) {
                        yield Err(format!("configured dependency cycle detected at `{}`", key.0));
                        return;
                    }
                    if !visited.insert(key.clone()) {
                        continue;
                    }
                    let dependencies = match analysis.dependencies(&target).await {
                        Ok(dependencies) => dependencies,
                        Err(error) => { yield Err(error.to_string()); return; }
                    };
                    yield Ok(target.clone());
                    active.insert(key);
                    pending.push((target, true));
                    pending.extend(dependencies.into_iter().rev().map(|dependency| (dependency, false)));
                }
            }
        }.boxed()
    }

    /// The configured targets that `target` depends on, sorted by label.
    pub(crate) async fn dependencies(
        &self,
        target: &ConfiguredTarget,
    ) -> anyhow::Result<Vec<ConfiguredTarget>> {
        #[cfg(test)]
        ANALYZED.set(ANALYZED.get() + 1);
        let loaded = self.required_target(&target.target.label).await?;
        let configuration = target.configuration;
        // The dependencies to load and their configurations. Labels borrow from the target where
        // possible.
        let mut requests = Vec::new();
        let mut validated_rule = None;
        match &loaded.target {
            Target::Rule(rule) => {
                for (schema, attribute) in rule.attribute_values() {
                    if schema.selector_conditions_are_dependencies {
                        for selector in attribute.value.selectors() {
                            requests.extend(
                                selector
                                    .entries
                                    .keys()
                                    .map(|condition| (condition.as_borrowed(), configuration)),
                            );
                        }
                    }
                }
                let conditions = self.load_rule_conditions(rule, configuration).await?;
                let matches = self
                    .configurations
                    .match_conditions(configuration, &conditions)?;
                if let Some(Incompatibility { constraints, .. }) = self
                    .incompatible_constraints(rule, configuration, &matches)
                    .await?
                {
                    // Bazel skips a directly incompatible target without resolving its other
                    // attributes, so only its select() keys and compatibility constraints remain
                    // dependencies. cquery reports the target instead of failing.
                    requests.extend(
                        constraints
                            .into_iter()
                            .map(|constraint| (constraint, configuration)),
                    );
                } else {
                    validated_rule = Some(rule);
                    for (schema, attribute) in rule.attribute_values() {
                        let resolved = resolve_attribute(schema, &attribute.value, &matches)?;
                        if schema.dependency == AttributeDependency::Dependency {
                            let dependency_configuration =
                                dependency_configuration(schema, configuration);
                            visit_resolved_labels(resolved, |label| {
                                requests.push((label, dependency_configuration));
                            });
                        }
                    }
                }
            }
            Target::GeneratedFile(generated) => requests.push((
                target
                    .target
                    .label
                    .as_borrowed()
                    .same_package_label(generated.generating_rule.as_str()),
                configuration,
            )),
            Target::SourceFile(_) => {}
        }

        requests.sort_unstable();
        requests.dedup();
        // Validate the rule while its dependencies load, and load them concurrently.
        let validation = async {
            match validated_rule {
                Some(rule) => self.validate_rule(rule, &target.target.label).await,
                None => Ok(()),
            }
        };
        let loading = join_all(
            requests
                .iter()
                .map(|(label, _)| self.required_target(label)),
        );
        let (validation, loaded) = futures::join!(validation, loading);
        validation?;
        let mut dependencies = requests
            .iter()
            .zip(loaded)
            .map(|((_, configuration), loaded)| Ok(ConfiguredTarget::new(loaded?, *configuration)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        // Source files and constraints ignore the requested configuration, so different requests
        // can give the same configured target. Requests are sorted by label, so these are adjacent.
        dependencies.dedup_by(|left, right| {
            left.target.label == right.target.label && left.configuration == right.configuration
        });
        Ok(dependencies)
    }

    /// Loads the select() keys of `rule` for `configuration`, following aliases. As in Bazel,
    /// every key is analyzed before the target's compatibility is known.
    pub(crate) async fn load_rule_conditions<'r>(
        &self,
        rule: &'r Rule,
        configuration: ConfigurationKind,
    ) -> anyhow::Result<BTreeMap<CanonicalLabel<'r>, Condition>> {
        let mut labels = BTreeSet::new();
        for (_, attribute) in rule.attribute_values() {
            for selector in attribute.value.selectors() {
                labels.extend(selector.entries.keys().map(CanonicalLabel::as_borrowed));
            }
        }
        self.load_conditions(labels, configuration, &BTreeSet::new())
            .await
    }

    /// The `target_compatible_with` constraints of `rule` in `configuration`, if the target
    /// platform lacks any of them. Like Bazel without an explicit target platform, razel only
    /// checks compatibility with an explicit one.
    pub(crate) async fn incompatible_constraints<'r>(
        &self,
        rule: &'r Rule,
        configuration: ConfigurationKind,
        matches: &BTreeMap<CanonicalLabel<'_>, Option<ConditionMatch<'_>>>,
    ) -> anyhow::Result<Option<Incompatibility<'r>>> {
        if configuration != ConfigurationKind::Target
            || !self.configurations.target_platform_explicit
        {
            return Ok(None);
        }
        let Some((schema, attribute)) = rule.attribute_with_schema("target_compatible_with") else {
            return Ok(None);
        };
        let mut constraints = Vec::new();
        visit_resolved_labels(
            resolve_attribute(schema, &attribute.value, matches)?,
            |label| constraints.push(label),
        );
        let resolved = join_all(
            constraints
                .iter()
                .map(|constraint| resolve_constraint_value(self.workspace, constraint)),
        )
        .await;
        let mut unsatisfied = Vec::new();
        for result in resolved {
            let (constraint, _) = result?;
            let requirements = ConfigurationRequirements::for_constraint(constraint.clone());
            if !self
                .configurations
                .matches(ConfigurationKind::Target, &requirements)
            {
                unsatisfied.push(constraint);
            }
        }
        Ok((!unsatisfied.is_empty()).then_some(Incompatibility {
            constraints,
            unsatisfied,
        }))
    }

    async fn validate_rule(&self, rule: &Rule, label: &CanonicalLabel<'_>) -> anyhow::Result<()> {
        match rule.rule_class().native_name() {
            Some("config_setting") => {
                let requirements = ConfigurationRequirements::from_rule(rule)?;
                resolve_constraint_values(self.workspace, &requirements.constraints, || {
                    format!("config_setting `{label}`")
                })
                .await?;
            }
            Some("constraint_setting") => {
                reject_explicit_attribute(
                    rule,
                    "default_constraint_value",
                    "default constraint values",
                )?;
                reject_explicit_attribute(
                    rule,
                    "refines_constraint_value",
                    "constraint refinement",
                )?;
            }
            Some("constraint_value") => {
                resolve_constraint_value(self.workspace, label).await?;
            }
            Some("platform") => {
                reject_explicit_attribute(rule, "parents", "platform inheritance")?;
                reject_explicit_attribute(rule, "flags", "platform flags")?;
                resolve_constraint_values(
                    self.workspace,
                    crate::bazel::config::label_list(rule, "constraint_values")?,
                    || format!("platform `{label}`"),
                )
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) async fn required_target(
        &self,
        label: &CanonicalLabel<'_>,
    ) -> anyhow::Result<LoadedTarget> {
        self.workspace
            .load_target(label)
            .await?
            .ok_or_else(|| anyhow::anyhow!("target `{label}` does not exist"))
    }

    /// Loads the targets of select() keys `labels` concurrently, following aliases. `aliases`
    /// are those already followed, to detect cycles.
    async fn load_conditions<'l>(
        &self,
        labels: BTreeSet<CanonicalLabel<'l>>,
        configuration: ConfigurationKind,
        aliases: &BTreeSet<CanonicalLabel<'static>>,
    ) -> anyhow::Result<BTreeMap<CanonicalLabel<'l>, Condition>> {
        let loaded = join_all(labels.iter().map(|label| {
            let mut aliases = aliases.clone();
            async move {
                self.load_condition(label, configuration, &mut aliases)
                    .await
            }
        }))
        .await;
        labels
            .into_iter()
            .zip(loaded)
            .map(|(label, condition)| Ok((label, condition?)))
            .collect()
    }

    /// Loads the target of select() key `label`, following aliases.
    #[async_recursion::async_recursion]
    async fn load_condition<'l>(
        &self,
        label: &CanonicalLabel<'l>,
        configuration: ConfigurationKind,
        aliases: &mut BTreeSet<CanonicalLabel<'static>>,
    ) -> anyhow::Result<Condition> {
        let target = self
            .workspace
            .load_target(label)
            .await?
            .ok_or_else(|| anyhow::anyhow!("select condition `{label}` does not exist"))?;
        let Some(rule) = target.target.as_rule() else {
            anyhow::bail!("select condition `{label}` is not a config_setting or constraint_value");
        };
        let (platform, constraints) = match rule.rule_class().native_name() {
            Some("alias") => {
                if !aliases.insert(label.clone().into_owned()) {
                    anyhow::bail!("alias cycle detected at select condition `{label}`");
                }
                let schema = rule
                    .rule_class()
                    .attributes()
                    .iter()
                    .find(|schema| schema.name == "actual")
                    .ok_or_else(|| {
                        anyhow::anyhow!("alias select condition `{label}` has no actual attribute")
                    })?;
                let attribute = rule.attribute("actual").ok_or_else(|| {
                    anyhow::anyhow!("alias select condition `{label}` has no actual target")
                })?;
                let mut labels = BTreeSet::new();
                for part in &attribute.parts {
                    if let AttributeValuePart::Selector(selector) = part {
                        labels.extend(selector.entries.keys().map(CanonicalLabel::as_borrowed));
                    }
                }
                let conditions = self.load_conditions(labels, configuration, aliases).await?;
                let matches = self
                    .configurations
                    .match_conditions(configuration, &conditions)?;
                let actual = resolve_attribute(schema, attribute, &matches)?;
                let DirectAttributeValue::Label(actual) = &*actual else {
                    anyhow::bail!("alias select condition `{label}` has an invalid actual target");
                };
                return self.load_condition(actual, configuration, aliases).await;
            }
            Some("config_setting") => {
                let requirements = ConfigurationRequirements::from_rule(rule)?;
                let platform = match requirements.values.get("platforms") {
                    Some(platform) => {
                        let repository = self.workspace.main_repo().await?;
                        let parsed = crate::bazel::label::parse_label(platform, &MAIN_REPO_ROOT)
                            .map_err(|error| {
                                anyhow::anyhow!("invalid platforms condition: {error}")
                            })?;
                        let canonical = repository.resolve_label(parsed).ok_or_else(|| {
                            anyhow::anyhow!("unknown repository in platforms condition")
                        })?;
                        Some(canonical.to_string())
                    }
                    None => None,
                };
                let constraints =
                    resolve_constraint_values(self.workspace, &requirements.constraints, || {
                        format!("config_setting `{label}`")
                    })
                    .await?
                    .into_keys()
                    .collect();
                (platform, constraints)
            }
            Some("constraint_value") => {
                let (constraint, _) = resolve_constraint_value(self.workspace, label).await?;
                (None, BTreeSet::from([constraint]))
            }
            _ => anyhow::bail!(
                "select condition `{label}` is not a config_setting or constraint_value"
            ),
        };
        Ok(Condition {
            target,
            platform,
            constraints,
        })
    }
}

/// The configuration of the dependencies that attribute `schema` of a target in `configuration`
/// has.
pub(crate) fn dependency_configuration(
    schema: &AttributeSchema,
    configuration: ConfigurationKind,
) -> ConfigurationKind {
    match schema.transition {
        AttributeTransition::Target => configuration,
        AttributeTransition::Exec => ConfigurationKind::Exec,
    }
}

/// Resolves the select()s of `value` with the conditions in `matches`.
pub(crate) fn resolve_attribute<'v>(
    schema: &'v AttributeSchema,
    value: &'v AttributeValue,
    matches: &BTreeMap<CanonicalLabel<'_>, Option<ConditionMatch<'_>>>,
) -> anyhow::Result<Cow<'v, DirectAttributeValue>> {
    value.resolve(schema, |condition| {
        Ok(matches.get(&condition).and_then(Option::as_ref))
    })
}

/// Calls `visitor` with each label of a resolved value, borrowing labels from borrowed values.
pub(crate) fn visit_resolved_labels<'v>(
    value: Cow<'v, DirectAttributeValue>,
    mut visitor: impl FnMut(CanonicalLabel<'v>),
) {
    match value {
        Cow::Borrowed(value) => value.visit_labels(|label| visitor(label.as_borrowed())),
        // A concatenated label list is the only owned value with labels; move them out.
        Cow::Owned(DirectAttributeValue::LabelList(labels)) => labels.into_iter().for_each(visitor),
        Cow::Owned(value) => value.visit_labels(|label| visitor(label.clone())),
    }
}

/// Resolves `constraints` concurrently through aliases, failing if two are values of the same
/// constraint setting. `owner` describes the target that lists them, for that error. Each value
/// maps to its setting.
async fn resolve_constraint_values<'l, 'k: 'l>(
    workspace: &Arc<Workspace>,
    constraints: impl IntoIterator<Item = &'l CanonicalLabel<'k>>,
    owner: impl FnOnce() -> String,
) -> anyhow::Result<BTreeMap<CanonicalLabel<'static>, CanonicalLabel<'static>>> {
    let resolved = join_all(
        constraints
            .into_iter()
            .map(|constraint| resolve_constraint_value(workspace, constraint)),
    )
    .await;
    let mut values = BTreeMap::new();
    let mut settings = BTreeSet::new();
    for result in resolved {
        let (value, setting) = result?;
        if !settings.insert(setting.clone()) {
            anyhow::bail!(
                "{} contains multiple values for constraint setting `{setting}`",
                owner()
            );
        }
        values.insert(value, setting);
    }
    Ok(values)
}

/// Collects the target patterns of `expr`, whose configured closure is the universe.
pub(crate) fn collect_target_patterns<'a>(expr: &Expr<'a>, patterns: &mut Vec<&'a str>) {
    match expr {
        Expr::String(pattern) => patterns.push(pattern),
        Expr::Function("deps" | "config", args) => {
            if let Some(argument) = args.first() {
                collect_target_patterns(&argument.inner, patterns);
            }
        }
        Expr::Function("somepath", args) => {
            for argument in args {
                collect_target_patterns(&argument.inner, patterns);
            }
        }
        // aquery's action filters take a regular expression, then the targets to filter.
        Expr::Function("inputs" | "outputs" | "mnemonic", args) => {
            if let Some(argument) = args.get(1) {
                collect_target_patterns(&argument.inner, patterns);
            }
        }
        Expr::Function(_, _) | Expr::Variable(_) => {}
        Expr::Let(_, value, body) => {
            collect_target_patterns(&value.inner, patterns);
            collect_target_patterns(&body.inner, patterns);
        }
        Expr::SetOp(_, left, right) => {
            collect_target_patterns(&left.inner, patterns);
            collect_target_patterns(&right.inner, patterns);
        }
    }
}

fn reject_explicit_attribute(rule: &Rule, attribute: &str, feature: &str) -> anyhow::Result<()> {
    if rule.is_attribute_explicit(attribute) {
        anyhow::bail!("{feature} are not supported by cquery yet");
    }
    Ok(())
}

async fn resolve_direct_alias(
    workspace: &Arc<Workspace>,
    label: &CanonicalLabel<'_>,
) -> anyhow::Result<CanonicalLabel<'static>> {
    let mut label = label.clone().into_owned();
    let mut seen = BTreeSet::new();
    loop {
        if !seen.insert(label.clone()) {
            anyhow::bail!("alias cycle detected at `{label}`");
        }
        let loaded = workspace
            .load_target(&label)
            .await?
            .ok_or_else(|| anyhow::anyhow!("target `{label}` does not exist"))?;
        let Some(rule) = loaded.target.as_rule() else {
            return Ok(label);
        };
        if rule.rule_class().native_name() != Some("alias") {
            return Ok(label);
        }
        let actual = rule
            .attribute("actual")
            .and_then(|attribute| attribute.direct_value())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "configurable aliases in platform and constraint attributes are not supported yet"
                )
            })?;
        let DirectAttributeValue::Label(actual) = actual else {
            anyhow::bail!("alias `{label}` has an invalid actual target");
        };
        label = actual.clone();
    }
}

async fn resolve_constraint_value(
    workspace: &Arc<Workspace>,
    label: &CanonicalLabel<'_>,
) -> anyhow::Result<(CanonicalLabel<'static>, CanonicalLabel<'static>)> {
    let label = resolve_direct_alias(workspace, label).await?;
    let loaded = workspace
        .load_target(&label)
        .await?
        .ok_or_else(|| anyhow::anyhow!("constraint value `{label}` does not exist"))?;
    let Some(rule) = loaded.target.as_rule() else {
        anyhow::bail!("target `{label}` is not a constraint_value");
    };
    if rule.rule_class().native_name() != Some("constraint_value") {
        anyhow::bail!("target `{label}` is not a constraint_value");
    }
    let setting = rule
        .attribute("constraint_setting")
        .and_then(|attribute| attribute.direct_value())
        .ok_or_else(|| anyhow::anyhow!("constraint_value `{label}` has no constraint_setting"))?;
    let DirectAttributeValue::Label(setting) = setting else {
        anyhow::bail!("constraint_value `{label}` has an invalid constraint_setting");
    };
    let setting = resolve_direct_alias(workspace, setting).await?;
    let loaded_setting = workspace
        .load_target(&setting)
        .await?
        .ok_or_else(|| anyhow::anyhow!("constraint setting `{setting}` does not exist"))?;
    let Some(setting_rule) = loaded_setting.target.as_rule() else {
        anyhow::bail!("target `{setting}` is not a constraint_setting");
    };
    if setting_rule.rule_class().native_name() != Some("constraint_setting") {
        anyhow::bail!("target `{setting}` is not a constraint_setting");
    }
    reject_explicit_attribute(
        setting_rule,
        "default_constraint_value",
        "default constraint values",
    )?;
    reject_explicit_attribute(
        setting_rule,
        "refines_constraint_value",
        "constraint refinement",
    )?;
    Ok((label, setting))
}

/// Streams results in evaluation order, which Bazel's cquery, having no `--order_output`, also
/// prints: patterns in the order the universe is traversed, and `deps()` breadth first.
pub(crate) async fn cquery<W>(
    out: &mut W,
    invocation_options: Arc<crate::bazel::InvocationOptions>,
    options: &crate::BuildOptions,
    output: QueryOutput,
    query: &str,
) -> Result<(), QueryError>
where
    W: AsyncWrite + Unpin,
{
    let ast = crate::query_syntax::parse(query)?;
    let workspace = Workspace::new(".", invocation_options)
        .await
        .map_err(crate::query::workspace_error)?;
    let configurations = Configurations::new(&workspace, options)
        .await
        .map_err(QueryError::Configuration)?;
    let mut universe = Vec::new();
    collect_target_patterns(&ast.inner, &mut universe);
    let scope = Scope::new(
        ConfiguredEnvironment::new(Analysis {
            workspace: &workspace,
            configurations: &configurations,
            universe: &universe,
        })
        .await,
    );
    let mut result = scope.eval(&ast.inner, Order::Any);
    while let Some(target) = result.next().await {
        let target = target.map_err(|error| anyhow::anyhow!("Cquery evaluation error: {error}"))?;
        if output == QueryOutput::LabelKind {
            crate::query::write_kind(out, &target.target.kind).await?;
        }
        crate::query::write_label(out, &target.target.label).await?;
        out.write_all(b" (").await?;
        out.write_all(configurations.display(target.configuration).as_bytes())
            .await?;
        out.write_all(b")\n").await?;
        out.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_workspace(
        packages: &[(&str, &str)],
    ) -> (assert_fs::TempDir, Arc<Workspace>, Configurations) {
        let root = assert_fs::TempDir::new().unwrap();
        std::fs::write(
            root.path().join("MODULE.bazel"),
            "module(name = 'cquery_test')",
        )
        .unwrap();
        for (package, source) in packages {
            let path = root.path().join(package);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("BUILD.bazel"), source).unwrap();
        }
        let workspace = Workspace::new(
            root.path(),
            Arc::new(crate::bazel::InvocationOptions {
                ignore_dev_dependency: false,
            }),
        )
        .await
        .unwrap();
        let target = Arc::new(BuildConfiguration::new([]));
        let configurations = Configurations {
            exec: target.transition([]),
            target,
            target_constraints: BTreeSet::new(),
            target_platform_explicit: false,
            target_platform_cpu: host_platform_cpu().to_owned(),
        };
        (root, workspace, configurations)
    }

    /// Evaluates `source` like `cquery()`, returning each result's label up to the first error.
    async fn evaluate(
        workspace: &Arc<Workspace>,
        configurations: &Configurations,
        source: &str,
    ) -> Vec<Result<String, String>> {
        let expression = crate::query_syntax::parse(source).unwrap();
        let mut universe = Vec::new();
        collect_target_patterns(&expression.inner, &mut universe);
        let scope = Scope::new(
            ConfiguredEnvironment::new(Analysis {
                workspace,
                configurations,
                universe: &universe,
            })
            .await,
        );
        let mut results = scope.eval(&expression.inner, Order::Any);
        let mut labels = Vec::new();
        while let Some(result) = results.next().await {
            let failed = result.is_err();
            labels.push(result.map(|target| target.target.label.to_string()));
            if failed {
                break;
            }
        }
        labels
    }

    #[test]
    fn the_universe_holds_the_patterns_of_every_target_expression() {
        let patterns = |source| {
            let expression = crate::query_syntax::parse(source).unwrap();
            let mut patterns = Vec::new();
            collect_target_patterns(&expression.inner, &mut patterns);
            patterns.into_iter().map(str::to_owned).collect::<Vec<_>>()
        };
        // Neither a depth, a configuration nor a filter's pattern is a target pattern.
        assert_eq!(
            patterns(
                "somepath(//:a, deps(//:b, 2)) + config(//:c, target) \
                 + inputs('//:x', somepath(//:d + //:e, let v = //:f in $v))"
            ),
            ["//:a", "//:b", "//:c", "//:d", "//:e", "//:f"]
        );
    }

    #[tokio::test]
    async fn exact_patterns_require_their_target_while_wildcards_may_match_nothing() {
        let (root, workspace, configurations) =
            test_workspace(&[("", "filegroup(name = 'a')"), ("empty", "")]).await;
        let build_file = |package: &str| root.path().join(package).join("BUILD.bazel");
        assert_eq!(
            evaluate(
                &workspace,
                &configurations,
                "//:a + //empty:all + //empty/..."
            )
            .await,
            [Ok("@@//:a".to_owned())]
        );
        assert_eq!(
            evaluate(&workspace, &configurations, "//:a + //:missing").await,
            [
                Ok("@@//:a".to_owned()),
                Err(format!(
                    "no such target '//:missing': target 'missing' not declared in package '' \
                     defined by {}",
                    build_file("").display()
                )),
            ]
        );
        assert_eq!(
            evaluate(&workspace, &configurations, "//empty:missing").await,
            [Err(format!(
                "no such target '//empty:missing': target 'missing' not declared in package \
                 'empty' defined by {}",
                build_file("empty").display()
            ))]
        );
    }

    #[tokio::test]
    async fn every_pattern_shares_one_analysis_of_the_universe() {
        let targets = (0..32)
            .map(|index| format!("filegroup(name = 't{index}', srcs = [':common'])\n"))
            .collect::<String>();
        let build = format!("{targets}filegroup(name = 'common')\n");
        let (_root, workspace, configurations) = test_workspace(&[("", &build)]).await;
        let source = (0..32)
            .map(|index| format!("//:t{index}"))
            .collect::<Vec<_>>()
            .join(" + ");

        ANALYZED.set(0);
        let results = evaluate(&workspace, &configurations, &source).await;
        assert_eq!(results.len(), 32);
        assert!(results.iter().all(Result::is_ok));
        // The 32 roots and their shared dependency, each analyzed once rather than once per
        // pattern.
        assert_eq!(ANALYZED.get(), 33);
    }

    #[tokio::test]
    async fn patterns_that_are_not_being_read_hold_only_their_own_matches() {
        let targets = (0..32)
            .map(|index| format!("filegroup(name = 't{index}')\n"))
            .collect::<String>();
        let (_root, workspace, configurations) =
            test_workspace(&[("", &targets), ("sub", "filegroup(name = 'other')")]).await;
        for (source, held, count) in [
            // While the left operand reads the whole universe, the right one holds one target.
            ("//... + //:t0", 1, 33),
            // config() reads its argument first, whose pattern holds its one match, and holds
            // none of the universe's targets, as none is in the null configuration.
            ("//... + config(//sub:other, null)", 1, 33),
        ] {
            let expression = crate::query_syntax::parse(source).unwrap();
            let mut universe = Vec::new();
            collect_target_patterns(&expression.inner, &mut universe);
            let scope = Scope::new(
                ConfiguredEnvironment::new(Analysis {
                    workspace: &workspace,
                    configurations: &configurations,
                    universe: &universe,
                })
                .await,
            );
            let mut results = scope.eval(&expression.inner, Order::Any);
            let mut most_held = 0;
            let mut read = 0;
            while let Some(result) = results.next().await {
                if source.contains("config") && read == 33 {
                    // `//sub:other` is never in the null configuration.
                    assert!(result.is_err(), "{source}");
                    break;
                }
                result.unwrap();
                read += 1;
                most_held = most_held.max(scope.env.universe.queued());
            }
            assert_eq!(read, count, "{source}");
            assert_eq!(most_held, held, "{source}");
        }
    }

    #[tokio::test]
    async fn apparent_repository_patterns_match_their_resolved_repository() {
        let (_root, workspace, configurations) =
            test_workspace(&[("", "filegroup(name = 'a')\nfilegroup(name = 'b')")]).await;
        let expression = crate::query_syntax::parse("@alias//:a + @missing//:b").unwrap();
        let mut environment = ConfiguredEnvironment::new(Analysis {
            workspace: &workspace,
            configurations: &configurations,
            universe: &["//:a", "//:b"],
        })
        .await;
        // As though the main repository mapped `@alias` to itself.
        environment.repositories = Arc::new(HashMap::from([
            ("@alias//:a", Ok(crate::bazel::label::MAIN_REPO)),
            (
                "@missing//:b",
                Err("Unknown apparent repository `@missing`".to_owned()),
            ),
        ]));
        let results = Scope::new(environment)
            .eval(&expression.inner, Order::Any)
            .map(|result| result.map(|target| target.target.label.to_string()))
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            results,
            [
                Ok("@@//:a".to_owned()),
                Err("Unknown apparent repository `@missing`".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn universe_loading_is_lazy_and_cancellable() {
        let (root, workspace, configurations) = test_workspace(&[
            ("a", "filegroup(name = 'early')"),
            ("z", "fail('late package error')"),
        ])
        .await;
        let analysis = Analysis {
            workspace: &workspace,
            configurations: &configurations,
            universe: &["//..."],
        };
        let mut targets = analysis.walk_universe();
        let first = targets.next().await.unwrap().unwrap();
        assert_eq!(first.target.label.package(), "a");
        assert_eq!(first.target.label.name(), "early");
        drop(targets);

        // The later package was never evaluated, including after cancellation.
        std::fs::write(
            root.path().join("z/BUILD.bazel"),
            "filegroup(name = 'late')",
        )
        .unwrap();
        let mut targets = analysis.walk_universe();
        assert_eq!(
            targets.next().await.unwrap().unwrap().target.label.name(),
            "early"
        );
        assert_eq!(
            targets.next().await.unwrap().unwrap().target.label.name(),
            "late"
        );
        assert!(targets.next().await.is_none());
    }
}
