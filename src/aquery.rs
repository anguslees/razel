//! `aquery`: queries the actions that analysis registers for configured targets.
//!
//! Expressions evaluate as in `cquery`, through the shared query engine, to configured targets.
//! Each target is analyzed into its actions as it arrives, and its actions are written before
//! the next target's, so neither the target set nor the action graph is ever held in full. Like
//! Bazel's, the `inputs()`, `outputs()` and `mnemonic()` functions around an expression filter
//! the actions of the targets that it yields.

use crate::actions::{Action, ActionKind, ActionOwner, Artifact, BashCommand, shell_escape};
use crate::bazel::config::{BuildConfiguration, ConfigurationKind};
use crate::bazel::label::{CanonicalLabel, CanonicalRepo};
use crate::bazel::package::PackageId;
use crate::bazel::rule::{ConditionMatch, DirectAttributeValue, Rule};
use crate::bazel::target::Target;
use crate::cquery::{
    Analysis, Configurations, ConfiguredEnvironment, ConfiguredTarget, collect_target_patterns,
    dependency_configuration, resolve_attribute, visit_resolved_labels,
};
use crate::make_variables::{LocationMap, TemplateContext};
use crate::query::QueryError;
use crate::query_engine::{Dependencies, Order, QueryEnvironment, QueryResults, Scope, failure};
use crate::query_syntax::Expr;
use crate::workspace::{ExpandedTargetKind, Workspace};
use anyhow::Context;
use base64::Engine;
use chumsky::span::Spanned;
use clap::{Args, ValueEnum};
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::StreamExt;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// How many targets are analyzed ahead of the one whose actions are being written.
const ANALYSIS_CONCURRENCY: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AqueryOutput {
    /// Describe each action
    Text,
    /// Count the actions by mnemonic, configuration and execution platform
    Summary,
    /// Print the command line of each action that runs one
    Commands,
}

/// Options of `aquery`, like Bazel's `AqueryOptions`. Like Bazel's booleans, each may be negated
/// with a `no` prefix, which takes no value.
#[derive(Args, Debug)]
pub struct AqueryOptions {
    /// Include the command lines of actions
    #[arg(
        long = "include_commandline",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL",
        value_parser = crate::bazel::config::parse_bool,
        overrides_with = "noinclude_commandline"
    )]
    include_commandline: Option<bool>,
    #[arg(long = "noinclude_commandline", hide = true)]
    noinclude_commandline: bool,
    /// Include the inputs and outputs of actions
    #[arg(
        long = "include_artifacts",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL",
        value_parser = crate::bazel::config::parse_bool,
        overrides_with = "noinclude_artifacts"
    )]
    include_artifacts: Option<bool>,
    #[arg(long = "noinclude_artifacts", hide = true)]
    noinclude_artifacts: bool,
    /// Include the contents of files that actions write, base64-encoded
    #[arg(
        long = "include_file_write_contents",
        require_equals = true,
        default_missing_value = "true",
        num_args(0..=1),
        value_name = "BOOL",
        value_parser = crate::bazel::config::parse_bool,
        overrides_with = "noinclude_file_write_contents"
    )]
    include_file_write_contents: Option<bool>,
    #[arg(long = "noinclude_file_write_contents", hide = true)]
    noinclude_file_write_contents: bool,
}

impl AqueryOptions {
    /// Each boolean option's name, the name of its negation, and its value if it was given.
    pub(crate) fn booleans(
        &self,
    ) -> impl Iterator<Item = (&'static str, &'static str, Option<bool>)> {
        [
            (
                "include_commandline",
                "noinclude_commandline",
                self.include_commandline,
            ),
            (
                "include_artifacts",
                "noinclude_artifacts",
                self.include_artifacts,
            ),
            (
                "include_file_write_contents",
                "noinclude_file_write_contents",
                self.include_file_write_contents,
            ),
        ]
        .into_iter()
    }

    fn include_commandline(&self) -> bool {
        enabled(self.include_commandline, self.noinclude_commandline, true)
    }

    fn include_artifacts(&self) -> bool {
        enabled(self.include_artifacts, self.noinclude_artifacts, true)
    }

    fn include_file_write_contents(&self) -> bool {
        enabled(
            self.include_file_write_contents,
            self.noinclude_file_write_contents,
            false,
        )
    }
}

/// The value of a boolean option, given as `value` or `negated`, the last of which wins.
fn enabled(value: Option<bool>, negated: bool, default: bool) -> bool {
    !negated && value.unwrap_or(default)
}

/// aquery's functions that filter actions: each takes a regular expression, then an expression.
const FILTER_FUNCTIONS: [&str; 3] = ["inputs", "outputs", "mnemonic"];

/// The pattern and expression of a filter function's arguments.
fn filter_arguments<'e, 'a>(
    args: &'e [Spanned<Expr<'a>>],
) -> Result<(&'a str, &'e Expr<'a>), String> {
    match args {
        [pattern, expression] => match pattern.inner {
            Expr::String(pattern) => Ok((pattern, &expression.inner)),
            _ => Err(format!(
                "{FILTER_ERROR_PREFIX} take a pattern, not an expression, as their first argument"
            )),
        },
        _ => Err(format!(
            "{FILTER_ERROR_PREFIX} must have exactly 2 arguments"
        )),
    }
}

/// How Bazel's errors about the arguments of filter functions start.
const FILTER_ERROR_PREFIX: &str = "aquery filter functions (inputs, outputs, mnemonics)";

/// Compiles a filter's pattern, which must match the whole text, as Java's `Matcher.matches()`.
fn full_match(pattern: &str) -> Result<Regex, regex::Error> {
    // Check the pattern alone first, so that its errors point into it, and so that unbalanced
    // groups aren't balanced by the anchoring group.
    Regex::new(pattern)?;
    Regex::new(&format!("^(?:{pattern})$"))
}

/// The filters that the outermost functions of an expression apply to actions. An action must
/// match every filter, and for `inputs()` and `outputs()`, one of its files must match every
/// pattern of the function.
#[derive(Debug, Default)]
struct ActionFilters {
    mnemonic: Vec<Regex>,
    inputs: Vec<Regex>,
    outputs: Vec<Regex>,
}

impl ActionFilters {
    /// Collects the filters of `expr` as Bazel does: through the chain of functions that starts
    /// at its root and follows the first argument of each that is a function call. Filters
    /// elsewhere filter nothing. A filter can't be the argument of another function, as it yields
    /// actions rather than targets.
    fn new(expr: &Expr<'_>) -> Result<Self, String> {
        fn function<'e, 'a>(expr: &'e Expr<'a>) -> Option<(&'a str, &'e [Spanned<Expr<'a>>])> {
            match expr {
                Expr::Function(name, args) => Some((name, args)),
                _ => None,
            }
        }
        let mut filters = Self::default();
        let mut next = function(expr);
        let mut outer = None;
        while let Some((name, args)) = next {
            if FILTER_FUNCTIONS.contains(&name) {
                if let Some(outer) = outer {
                    return Err(format!(
                        "aquery filter functions (inputs, outputs, mnemonic) produce actions, and \
                         therefore can't be the input of other function types: {outer}"
                    ));
                }
                let (pattern, _) = filter_arguments(args)?;
                let pattern =
                    full_match(pattern).map_err(|error| format!("Wrong query syntax: {error}"))?;
                match name {
                    "inputs" => filters.inputs.push(pattern),
                    "outputs" => filters.outputs.push(pattern),
                    _ => filters.mnemonic.push(pattern),
                }
            } else {
                outer = Some(name);
            }
            next = args.iter().find_map(|arg| function(&arg.inner));
        }
        Ok(filters)
    }

    fn matches(&self, action: &Action) -> bool {
        let all =
            |patterns: &[Regex], text: &str| patterns.iter().all(|pattern| pattern.is_match(text));
        let any_file = |patterns: &[Regex], files: &[Artifact]| {
            patterns.is_empty() || files.iter().any(|file| all(patterns, file.exec_path()))
        };
        all(&self.mnemonic, action.mnemonic)
            && any_file(&self.inputs, &action.inputs)
            && any_file(&self.outputs, &action.outputs)
    }
}

/// The environment of `aquery`: `cquery`'s, with the filter functions instead of `config()`.
#[derive(Clone)]
struct ActionEnvironment<'a> {
    configured: ConfiguredEnvironment<'a>,
}

impl<'a> QueryEnvironment<'a> for ActionEnvironment<'a> {
    type Target = ConfiguredTarget;

    fn command(&self) -> &'static str {
        "aquery"
    }

    fn pattern(&self, pattern: &'a str, order: Order) -> QueryResults<'a, ConfiguredTarget> {
        self.configured.pattern(pattern, order)
    }

    fn dependencies(&self) -> Dependencies<'a, ConfiguredTarget> {
        self.configured.dependencies()
    }

    // The filters were collected before evaluation, so here they just pass their targets on.
    fn function(
        &self,
        scope: &Scope<'a, Self>,
        name: &'a str,
        args: &'a [Spanned<Expr<'a>>],
        order: Order,
    ) -> Option<QueryResults<'a, ConfiguredTarget>> {
        if !FILTER_FUNCTIONS.contains(&name) {
            return None;
        }
        let expression = filter_arguments(args).and_then(|(pattern, expression)| {
            full_match(pattern)
                .map_err(|error| format!("Illegal '{name}' pattern regexp '{pattern}': {error}"))?;
            Ok(expression)
        });
        Some(match expression {
            Ok(expression) => scope.eval(expression, order),
            Err(error) => failure(error),
        })
    }
}

/// The attributes of a configured rule, with its select()s resolved.
struct Attributes<'r, 'm> {
    rule: &'r Rule,
    matches: &'m BTreeMap<CanonicalLabel<'m>, Option<ConditionMatch<'m>>>,
}

impl<'r> Attributes<'r, '_> {
    fn value(&self, name: &str) -> anyhow::Result<Cow<'r, DirectAttributeValue>> {
        let (schema, attribute) = self
            .rule
            .attribute_with_schema(name)
            .with_context(|| format!("attribute `{name}` has no value"))?;
        resolve_attribute(schema, &attribute.value, self.matches)
    }

    fn labels(&self, name: &str) -> anyhow::Result<Vec<CanonicalLabel<'static>>> {
        let mut labels = Vec::new();
        visit_resolved_labels(self.value(name)?, |label| labels.push(label.into_owned()));
        Ok(labels)
    }

    fn string(&self, name: &str) -> anyhow::Result<Cow<'r, str>> {
        match self.value(name)? {
            Cow::Borrowed(DirectAttributeValue::String(value)) => Ok(Cow::Borrowed(value)),
            Cow::Owned(DirectAttributeValue::String(value)) => Ok(Cow::Owned(value)),
            _ => anyhow::bail!("attribute `{name}` is not a string"),
        }
    }

    fn boolean(&self, name: &str) -> anyhow::Result<bool> {
        match *self.value(name)? {
            DirectAttributeValue::Bool(value) => Ok(value),
            _ => anyhow::bail!("attribute `{name}` is not a boolean"),
        }
    }

    fn int(&self, name: &str) -> anyhow::Result<i64> {
        match *self.value(name)? {
            DirectAttributeValue::Int(value) => Ok(value),
            _ => anyhow::bail!("attribute `{name}` is not an integer"),
        }
    }
}

/// The files that a configured target gives the rules that depend on it, as Bazel's
/// `FileProvider` and `FilesToRunProvider` do.
#[derive(Clone, Debug)]
struct Provided {
    /// The target's label, after following aliases.
    label: CanonicalLabel<'static>,
    /// The files that building the target builds.
    files: Vec<Artifact>,
    /// The file that running the target runs.
    executable: Option<Artifact>,
}

/// An error for something that razel can't analyze yet, unlike an error in what it analyzes.
#[derive(Debug)]
struct Unsupported(String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

/// Why a configured target is incompatible with the target platform: it lacks constraints itself,
/// or depends on an incompatible target. Each target links to its dependency's incompatibility
/// rather than copying it, so a chain of N incompatible targets holds N links in all.
#[derive(Debug)]
struct Incompatible {
    label: CanonicalLabel<'static>,
    configuration: ConfigurationKind,
    /// The incompatible dependency that is responsible, unless the target lacks constraints
    /// itself.
    dependency: Option<Arc<Incompatible>>,
    /// The constraint values that the target at the end of the chain lacks, shared along it.
    unsatisfied: Arc<[CanonicalLabel<'static>]>,
}

impl Drop for Incompatible {
    /// The default drop frees each link from inside its dependent's drop, nesting a call per
    /// link, so a long enough chain overflows the stack. Instead, free the links that this one
    /// solely owns in a loop.
    fn drop(&mut self) {
        let mut dependency = self.dependency.take();
        while let Some(mut link) = dependency.and_then(Arc::into_inner) {
            dependency = link.dependency.take();
        }
    }
}

impl Incompatible {
    /// The incompatibility of `label`, which depends on the incompatible target `dependency`.
    fn through(
        dependency: Arc<Self>,
        label: &CanonicalLabel<'static>,
        configuration: ConfigurationKind,
    ) -> Self {
        Self {
            label: label.clone(),
            configuration,
            unsatisfied: dependency.unsatisfied.clone(),
            dependency: Some(dependency),
        }
    }

    /// The incompatibility of `label`, which is responsible in place of the target of `self`,
    /// as a generated file is in place of its rule.
    fn instead(&self, label: &CanonicalLabel<'static>, configuration: ConfigurationKind) -> Self {
        Self {
            label: label.clone(),
            configuration,
            dependency: self.dependency.clone(),
            unsatisfied: self.unsatisfied.clone(),
        }
    }

    /// The targets from this one to the one that lacks constraints itself.
    fn chain(&self) -> Vec<&Self> {
        let mut chain = vec![self];
        while let Some(dependency) = &chain[chain.len() - 1].dependency {
            chain.push(dependency);
        }
        chain
    }

    /// The error for an incompatible target that was explicitly requested, as Bazel reports it.
    fn requested_error(&self, configurations: &Configurations) -> anyhow::Error {
        let chain = self.chain();
        let mut message = format!(
            "Target {} is incompatible and cannot be built, but was explicitly requested.\n\
             Dependency chain:",
            self.label
        );
        for target in chain {
            let checksum = configurations.display(target.configuration);
            message.push_str(&format!(
                "\n    {} ({})",
                target.label,
                &checksum[..checksum.len().min(6)]
            ));
        }
        let platform = configurations
            .target_platform()
            .map_or_else(|| "none".to_owned(), ToString::to_string);
        message.push_str(&format!(
            "   <-- target platform ({platform}) didn't satisfy constraint"
        ));
        match &self.unsatisfied[..] {
            [constraint] => message.push_str(&format!(" {constraint}")),
            constraints => message.push_str(&format!(
                "s [{}]",
                constraints
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
        anyhow::anyhow!(message)
    }
}

/// The incompatibility of each configured target whose compatibility was checked, `None` for
/// compatible ones, so that each is only checked once. It is only filled with an explicit target
/// platform, as targets are otherwise compatible.
type CompatibilityCache =
    Mutex<HashMap<(CanonicalLabel<'static>, ConfigurationKind), Option<Arc<Incompatible>>>>;

/// The files of the configured targets that one rule depends on, so that a target that is
/// reached in several ways is only analyzed once.
type ProvidedCache = Mutex<HashMap<(CanonicalLabel<'static>, ConfigurationKind), Arc<Provided>>>;

/// Files without duplicates, in the order first added, as Bazel's stable-order nested sets.
#[derive(Default)]
struct UniqueFiles {
    files: Vec<Artifact>,
    seen: HashSet<Artifact>,
}

impl UniqueFiles {
    fn extend<'f>(&mut self, files: impl IntoIterator<Item = &'f Artifact>) {
        for file in files {
            if self.seen.insert(file.clone()) {
                self.files.push(file.clone());
            }
        }
    }
}

/// Analyzes configured targets into their actions.
#[derive(Clone, Copy)]
struct ActionAnalysis<'a> {
    analysis: Analysis<'a>,
    compatibility: &'a CompatibilityCache,
}

impl<'a> ActionAnalysis<'a> {
    fn configuration(&self, kind: ConfigurationKind) -> anyhow::Result<&'a BuildConfiguration> {
        self.analysis
            .configurations
            .get(kind)
            .context("the null configuration builds no files")
    }

    /// Where actions in configuration `kind` write files, such as `bazel-out/k8-fastbuild/bin`.
    fn bin_directory(&self, kind: ConfigurationKind) -> anyhow::Result<String> {
        Ok(crate::actions::bin_directory(
            self.analysis.workspace.output_path(),
            self.configuration(kind)?.mnemonic(),
        ))
    }

    /// The actions of `target`, which must be compatible with the target platform. Targets that
    /// build no files have none.
    async fn actions(self, target: &ConfiguredTarget) -> anyhow::Result<Vec<Action>> {
        let label = &target.target.label;
        let ExpandedTargetKind::Rule(kind) = &target.target.kind else {
            // Files are built by the actions of the rules that generate them.
            return Ok(Vec::new());
        };
        let loaded = self.analysis.required_target(label).await?;
        let rule = loaded
            .target
            .as_rule()
            .with_context(|| format!("target `{label}` is not a rule"))?;
        match rule.rule_class().native_name() {
            Some("genrule") => self.genrule_actions(target, rule).await,
            Some(
                "alias" | "config_setting" | "constraint_setting" | "constraint_value"
                | "filegroup" | "platform",
            ) => Ok(Vec::new()),
            _ => Err(Unsupported(format!(
                "aquery does not support the actions of {kind} rules yet, such as `{label}`"
            ))
            .into()),
        }
    }

    /// Checks that `target` analyzes into its actions, unless it is incompatible with the target
    /// platform, whose targets Bazel doesn't analyze. Targets that razel can't analyze yet pass,
    /// as only writing their actions needs them.
    async fn check(self, target: &ConfiguredTarget) -> anyhow::Result<()> {
        if self
            .incompatibility(
                target.target.label.clone(),
                target.configuration,
                &mut Vec::new(),
            )
            .await?
            .is_some()
        {
            return Ok(());
        }
        match self.actions(target).await {
            Err(error) if error.is::<Unsupported>() => Ok(()),
            result => result.map(drop),
        }
    }

    /// Why `label` in `configuration` is incompatible with the target platform, if it is: like
    /// Bazel, a target is incompatible if its `target_compatible_with` is unsatisfied, or if any
    /// dependency is incompatible. `path` holds the targets being checked, so that a cycle,
    /// which the universe traversal reports, doesn't recurse forever.
    fn incompatibility<'s>(
        self,
        label: CanonicalLabel<'static>,
        configuration: ConfigurationKind,
        path: &'s mut Vec<(CanonicalLabel<'static>, ConfigurationKind)>,
    ) -> BoxFuture<'s, anyhow::Result<Option<Arc<Incompatible>>>>
    where
        'a: 's,
    {
        async move {
            // Razel only checks compatibility with an explicit target platform.
            if configuration != ConfigurationKind::Target
                || self.analysis.configurations.target_platform().is_none()
            {
                return Ok(None);
            }
            let key = (label, configuration);
            if let Some(incompatible) = self.compatibility.lock().unwrap().get(&key) {
                return Ok(incompatible.clone());
            }
            if path.contains(&key) {
                return Ok(None);
            }
            path.push(key.clone());
            let incompatible = self.check_compatibility(&key.0, configuration, path).await;
            path.pop();
            let incompatible = incompatible?.map(Arc::new);
            self.compatibility
                .lock()
                .unwrap()
                .insert(key, incompatible.clone());
            Ok(incompatible)
        }
        .boxed()
    }

    async fn check_compatibility(
        self,
        label: &CanonicalLabel<'static>,
        configuration: ConfigurationKind,
        path: &mut Vec<(CanonicalLabel<'static>, ConfigurationKind)>,
    ) -> anyhow::Result<Option<Incompatible>> {
        let loaded = self.analysis.required_target(label).await?;
        match &loaded.target {
            Target::SourceFile(_) => return Ok(None),
            // A generated file is incompatible as its rule is, and responsible in its place.
            Target::GeneratedFile(generated) => {
                let rule = label.same_package_label(generated.generating_rule.clone());
                return Ok(self
                    .incompatibility(rule, configuration, path)
                    .await?
                    .map(|incompatible| incompatible.instead(label, configuration)));
            }
            Target::Rule(rule) => {
                // Like Bazel, which doesn't check these rules' compatibility.
                if matches!(
                    rule.rule_class().native_name(),
                    Some("config_setting" | "toolchain" | "label_flag")
                ) {
                    return Ok(None);
                }
                let conditions = self
                    .analysis
                    .load_rule_conditions(rule, configuration)
                    .await?;
                let matches = self
                    .analysis
                    .configurations
                    .match_conditions(configuration, &conditions)?;
                if let Some(incompatibility) = self
                    .analysis
                    .incompatible_constraints(rule, configuration, &matches)
                    .await?
                {
                    return Ok(Some(Incompatible {
                        label: label.clone(),
                        configuration,
                        dependency: None,
                        unsatisfied: incompatibility.unsatisfied.into(),
                    }));
                }
            }
        }
        // The first incompatible dependency is responsible.
        let target = ConfiguredTarget::new(loaded, configuration);
        for dependency in self.analysis.dependencies(&target).await? {
            if let Some(incompatible) = self
                .incompatibility(dependency.target.label, dependency.configuration, path)
                .await?
            {
                return Ok(Some(Incompatible::through(
                    incompatible,
                    label,
                    configuration,
                )));
            }
        }
        Ok(None)
    }

    /// Loads the select() keys of `rule` in `configuration` and matches them.
    async fn configure<'r>(
        self,
        rule: &'r Rule,
        configuration: ConfigurationKind,
    ) -> anyhow::Result<BTreeMap<CanonicalLabel<'r>, crate::cquery::Condition>> {
        self.analysis
            .load_rule_conditions(rule, configuration)
            .await
    }

    /// The files that `label` provides in `configuration`. `path` holds the targets whose files
    /// are being found, each depending on the next, so that a target that depends on itself fails
    /// rather than recursing forever. The universe traversal reports such a cycle too, but only
    /// after it yields the targets before it, which may then be analyzed first.
    fn provided<'s>(
        self,
        cache: &'s ProvidedCache,
        path: &'s mut Vec<(CanonicalLabel<'static>, ConfigurationKind)>,
        label: CanonicalLabel<'static>,
        configuration: ConfigurationKind,
    ) -> BoxFuture<'s, anyhow::Result<Arc<Provided>>>
    where
        'a: 's,
    {
        async move {
            let key = (label, configuration);
            if let Some(provided) = cache.lock().unwrap().get(&key) {
                return Ok(provided.clone());
            }
            if path.contains(&key) {
                // As cquery reports it.
                anyhow::bail!("configured dependency cycle detected at `{}`", key.0);
            }
            path.push(key.clone());
            let provided = self
                .analyze_provided(cache, path, &key.0, configuration)
                .await;
            path.pop();
            let provided = Arc::new(provided?);
            cache.lock().unwrap().insert(key, provided.clone());
            Ok(provided)
        }
        .boxed()
    }

    async fn analyze_provided(
        self,
        cache: &ProvidedCache,
        path: &mut Vec<(CanonicalLabel<'static>, ConfigurationKind)>,
        label: &CanonicalLabel<'static>,
        configuration: ConfigurationKind,
    ) -> anyhow::Result<Provided> {
        let loaded = self.analysis.required_target(label).await?;
        let single = |file: Artifact| Provided {
            label: label.clone(),
            files: vec![file.clone()],
            executable: Some(file),
        };
        let rule = match &loaded.target {
            Target::SourceFile(_) => return Ok(single(Artifact::source(label))),
            Target::GeneratedFile(_) => {
                let bin_directory = self.bin_directory(configuration)?;
                return Ok(single(Artifact::derived(&bin_directory, label)));
            }
            Target::Rule(rule) => rule,
        };
        let conditions = self.configure(rule, configuration).await?;
        let matches = self
            .analysis
            .configurations
            .match_conditions(configuration, &conditions)?;
        let attributes = Attributes {
            rule,
            matches: &matches,
        };
        match rule.rule_class().native_name() {
            Some("filegroup") => {
                let mut files = UniqueFiles::default();
                for source in attributes.labels("srcs")? {
                    files.extend(
                        &self
                            .provided(cache, path, source, configuration)
                            .await?
                            .files,
                    );
                }
                Ok(Provided {
                    label: label.clone(),
                    files: files.files,
                    executable: None,
                })
            }
            Some("alias") => {
                let [actual] = &attributes.labels("actual")?[..] else {
                    anyhow::bail!("alias `{label}` must have one actual target");
                };
                Ok(Arc::unwrap_or_clone(
                    self.provided(cache, path, actual.clone(), configuration)
                        .await?,
                ))
            }
            Some("genrule") => {
                let bin_directory = self.bin_directory(configuration)?;
                let files = attributes
                    .labels("outs")?
                    .iter()
                    .map(|out| Artifact::derived(&bin_directory, out))
                    .collect::<Vec<_>>();
                let executable = match &files[..] {
                    [file] if attributes.boolean("executable")? => Some(file.clone()),
                    _ => None,
                };
                Ok(Provided {
                    label: label.clone(),
                    files,
                    executable,
                })
            }
            _ => Err(Unsupported(format!(
                "razel cannot tell the files of {} rules yet, such as `{label}`",
                rule.rule_class().display_name(),
            ))
            .into()),
        }
    }

    /// The actions of a genrule, which runs its command with Bash. See Bazel's `GenRuleBase`.
    async fn genrule_actions(
        self,
        target: &ConfiguredTarget,
        rule: &Rule,
    ) -> anyhow::Result<Vec<Action>> {
        let label = &target.target.label;
        let configuration = target.configuration;
        let conditions = self.configure(rule, configuration).await?;
        let matches = self
            .analysis
            .configurations
            .match_conditions(configuration, &conditions)?;
        let attributes = Attributes {
            rule,
            matches: &matches,
        };
        let build_configuration = self.configuration(configuration)?;
        let bin_directory = self.bin_directory(configuration)?;
        let error = |attribute: &str, message: &dyn std::fmt::Display| {
            anyhow::anyhow!("in {attribute} attribute of genrule rule {label}: {message}")
        };

        let cache = ProvidedCache::default();
        let mut locations = LocationMap::default();
        let mut sources = UniqueFiles::default();
        for source in attributes.labels("srcs")? {
            let provided = self
                .provided(&cache, &mut Vec::new(), source.clone(), configuration)
                .await?;
            sources.extend(&provided.files);
            locations.add(source, provided.files.iter().cloned());
        }
        let tools_configuration = rule
            .attribute_with_schema("tools")
            .map_or(ConfigurationKind::Exec, |(schema, _)| {
                dependency_configuration(schema, configuration)
            });
        let mut tools = UniqueFiles::default();
        for tool in attributes.labels("tools")? {
            let provided = self
                .provided(&cache, &mut Vec::new(), tool.clone(), tools_configuration)
                .await?;
            tools.extend(&provided.files);
            // A tool's location is the file that runs it, if any. Both the label in `tools` and
            // the label it is an alias of name it.
            let files = match &provided.executable {
                Some(executable) => std::slice::from_ref(executable),
                None => &provided.files[..],
            };
            locations.add(provided.label.clone(), files.iter().cloned());
            locations.add(tool, files.iter().cloned());
        }
        let mut outputs = Vec::new();
        for out in attributes.labels("outs")? {
            let output = Artifact::derived(&bin_directory, &out);
            locations.add(out, [output.clone()]);
            outputs.push(output);
        }
        if attributes.boolean("executable")? && outputs.len() > 1 {
            return Err(error(
                "executable",
                &"if genrules produce executables, they are allowed only one output. If you \
                  need the executable=1 argument, then you should split this genrule into \
                  genrules producing single outputs",
            ));
        }
        // Like Bazel on platforms other than Windows.
        let command_attribute = ["cmd_bash", "cmd"]
            .into_iter()
            .find(|name| rule.is_attribute_explicit(name))
            .ok_or_else(|| {
                error(
                    "cmd",
                    &"missing value for `cmd` attribute, you can also set `cmd_ps` or `cmd_bat` \
                      on Windows and `cmd_bash` on other platforms.",
                )
            })?;
        if attributes.boolean("heuristic_label_expansion")? {
            return Err(Unsupported(format!(
                "heuristic_label_expansion is not supported by aquery yet, as used by `{label}`"
            ))
            .into());
        }

        let repository = self.analysis.workspace.repository(&label.repo).await?;
        let rule_directory =
            crate::actions::join(&bin_directory, &PackageId::of_label(label).exec_path());
        let context = GenruleVariables {
            sources: &sources.files,
            outputs: &outputs,
            rule_directory,
            bin_directory: &bin_directory,
            configuration: build_configuration,
            platform_cpu: self.analysis.configurations.platform_cpu(configuration),
            locations,
            resolver: crate::starlark::rule::LabelResolver::new(&repository, label.as_borrowed()),
        };
        let command =
            crate::make_variables::expand(&attributes.string(command_attribute)?, &context)
                .map_err(|message| error(command_attribute, &message))?;
        drop(context);

        let setup = genrule_setup();
        let command = format!("source {}; {command}", setup.exec_path());
        let mut inputs = sources;
        inputs.extend(&tools.files);
        inputs.extend([&setup]);
        // A tristate: 1 stamps, -1 follows --stamp, which razel doesn't have, and 0 doesn't.
        if attributes.int("stamp")? == 1 {
            inputs.extend(&Artifact::workspace_status(
                self.analysis.workspace.output_path(),
            ));
        }

        let mut execution_info = crate::actions::execution_info_from_tags(
            match rule.attribute("tags").and_then(|tags| tags.direct_value()) {
                Some(DirectAttributeValue::StringList(tags)) => tags.as_slice(),
                _ => &[],
            }
            .iter()
            .map(String::as_str),
        );
        if attributes.boolean("local")? {
            execution_info.insert("local".to_owned(), String::new());
        }
        let message = attributes.string("message")?;
        let owner = ActionOwner {
            label,
            bin_directory: &bin_directory,
            for_tool: configuration == ConfigurationKind::Exec,
        };
        let message = owner.progress_message(format_args!(
            "{} {label}",
            if message.is_empty() {
                "Executing genrule"
            } else {
                &message
            },
        ));
        Ok(owner.bash_actions(
            BashCommand {
                mnemonic: "Genrule",
                progress_message: message,
                command,
                inputs: inputs.files,
                outputs,
                execution_info,
            },
            ".genrule_script.sh",
        ))
    }
}

/// The script that genrule commands source first, from `@bazel_tools`.
fn genrule_setup() -> Artifact {
    Artifact::source(&CanonicalLabel::new(
        CanonicalRepo::new("bazel_tools"),
        "tools/genrule",
        "genrule-setup.sh",
    ))
}

/// The "Make" variables of a genrule's command, as Bazel's genrule `CommandResolverContext`.
struct GenruleVariables<'c> {
    sources: &'c [Artifact],
    outputs: &'c [Artifact],
    rule_directory: String,
    bin_directory: &'c str,
    configuration: &'c BuildConfiguration,
    platform_cpu: &'c str,
    locations: LocationMap,
    resolver: crate::starlark::rule::LabelResolver<'c>,
}

impl GenruleVariables<'_> {
    fn join(files: &[Artifact]) -> String {
        files
            .iter()
            .map(Artifact::exec_path)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn single<'f>(files: &'f [Artifact], variable: &str, kind: &str) -> Result<&'f str, String> {
        match files {
            [] => Err(format!("variable '{variable}' : no {kind}")),
            [file] => Ok(file.exec_path()),
            _ => Err(format!("variable '{variable}' : more than one {kind}")),
        }
    }
}

impl TemplateContext for GenruleVariables<'_> {
    fn lookup_variable(&self, name: &str) -> Result<Cow<'_, str>, String> {
        match name {
            "SRCS" => return Ok(Cow::Owned(Self::join(self.sources))),
            "<" => return Self::single(self.sources, "$<", "input file").map(Cow::Borrowed),
            "OUTS" => return Ok(Cow::Owned(Self::join(self.outputs))),
            "@" => return Self::single(self.outputs, "$@", "output file").map(Cow::Borrowed),
            "RULEDIR" => return Ok(Cow::Borrowed(&self.rule_directory)),
            // The directory of the only output, or else the rule's.
            "@D" => {
                return Ok(Cow::Borrowed(match self.outputs {
                    [output] => output
                        .exec_path()
                        .rsplit_once('/')
                        .map_or("", |(directory, _)| directory),
                    _ => &self.rule_directory,
                }));
            }
            _ => {}
        }
        // `--define` overrides the configuration's variables.
        if let Some(value) = self.configuration.define(name) {
            return Ok(Cow::Owned(value.to_owned()));
        }
        match name {
            "TARGET_CPU" => Ok(Cow::Borrowed(self.platform_cpu)),
            "COMPILATION_MODE" => Ok(Cow::Borrowed(
                self.configuration
                    .native_option("compilation_mode")
                    .unwrap_or_default(),
            )),
            "BINDIR" | "GENDIR" => Ok(Cow::Borrowed(self.bin_directory)),
            _ => Err(format!("$({name}) not defined")),
        }
    }

    fn lookup_function(&self, name: &str, param: &str) -> Result<String, String> {
        self.locations
            .lookup_function(name, param, |text| {
                self.resolver
                    .resolve(text)
                    .map_err(|error| error.to_string())
            })
            .unwrap_or_else(|| Err(format!("$({name}) not defined")))
    }
}

/// Counts of actions by what describes them, for the summary.
#[derive(Default)]
struct Summary {
    actions: usize,
    mnemonics: HashMap<&'static str, usize>,
    configurations: HashMap<String, usize>,
}

impl Summary {
    async fn write<W>(&self, out: &mut W) -> std::io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        if self.actions == 0 {
            return out.write_all(b"No actions matched.\n").await;
        }
        out.write_all(self.actions.to_string().as_bytes()).await?;
        out.write_all(if self.actions == 1 {
            b" total action.\n"
        } else {
            b" total actions.\n"
        })
        .await?;
        let platforms = HashMap::from([(crate::actions::EXECUTION_PLATFORM, self.actions)]);
        Self::write_counts(
            out,
            "Mnemonics:",
            self.mnemonics.iter().map(|(k, v)| (*k, *v)),
        )
        .await?;
        Self::write_counts(
            out,
            "Configurations:",
            self.configurations.iter().map(|(k, v)| (k.as_str(), *v)),
        )
        .await?;
        Self::write_counts(out, "Execution Platforms:", platforms.into_iter()).await
    }

    /// Writes `counts` under `heading`, from least to most, like Bazel's.
    async fn write_counts<W>(
        out: &mut W,
        heading: &str,
        counts: impl Iterator<Item = (&str, usize)>,
    ) -> std::io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        let mut counts = counts.collect::<Vec<_>>();
        counts.sort_unstable_by(|(a, a_count), (b, b_count)| a_count.cmp(b_count).then(a.cmp(b)));
        out.write_all(b"\n").await?;
        out.write_all(heading.as_bytes()).await?;
        out.write_all(b"\n").await?;
        for (name, count) in counts {
            out.write_all(b"  ").await?;
            out.write_all(name.as_bytes()).await?;
            out.write_all(b": ").await?;
            out.write_all(count.to_string().as_bytes()).await?;
            out.write_all(b"\n").await?;
        }
        Ok(())
    }
}

/// Writes `items`, separated by `separator`.
async fn write_joined<W, S>(
    out: &mut W,
    items: impl IntoIterator<Item = S>,
    separator: &[u8],
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    S: AsRef<str>,
{
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            out.write_all(separator).await?;
        }
        out.write_all(item.as_ref().as_bytes()).await?;
    }
    Ok(())
}

/// Writes the exec paths of `files` in sorted order, as Bazel's text output lists them.
async fn write_files<W>(out: &mut W, heading: &[u8], files: &[Artifact]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut paths = files.iter().map(Artifact::exec_path).collect::<Vec<_>>();
    paths.sort_unstable();
    out.write_all(heading).await?;
    write_joined(out, paths, b", ").await?;
    out.write_all(b"]\n").await
}

/// Writes an action as Bazel's text output does.
async fn write_text<W>(
    out: &mut W,
    options: &AqueryOptions,
    target: &ConfiguredTarget,
    configuration: &BuildConfiguration,
    action: &Action,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    out.write_all(b"action '").await?;
    out.write_all(action.progress_message.as_bytes()).await?;
    out.write_all(b"'\n  Mnemonic: ").await?;
    out.write_all(action.mnemonic.as_bytes()).await?;
    out.write_all(b"\n  Target: ").await?;
    crate::query::write_label(out, &target.target.label).await?;
    out.write_all(b"\n  Configuration: ").await?;
    out.write_all(configuration.mnemonic().as_bytes()).await?;
    out.write_all(b"\n  Execution platform: ").await?;
    out.write_all(crate::actions::EXECUTION_PLATFORM.as_bytes())
        .await?;
    out.write_all(b"\n  ActionKey: ").await?;
    out.write_all(action.key(configuration.checksum()).as_bytes())
        .await?;
    out.write_all(b"\n").await?;
    if options.include_artifacts() {
        write_files(out, b"  Inputs: [", &action.inputs).await?;
        write_files(out, b"  Outputs: [", &action.outputs).await?;
    }
    match &action.kind {
        ActionKind::Spawn {
            arguments,
            environment,
            execution_info,
        } => {
            if !environment.is_empty() {
                let mut variables = environment
                    .iter()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect::<Vec<_>>();
                variables.sort_unstable();
                out.write_all(b"  Environment: [").await?;
                write_joined(out, variables, b", ").await?;
                out.write_all(b"]\n").await?;
            }
            if options.include_commandline() {
                // Bazel's complete command description, as a subshell that could run it.
                out.write_all(b"  Command Line: (exec ").await?;
                write_joined(
                    out,
                    arguments.iter().map(|argument| shell_escape(argument)),
                    b" \\\n    ",
                )
                .await?;
                out.write_all(b")\n# Configuration: ").await?;
                out.write_all(configuration.checksum().as_bytes()).await?;
                out.write_all(b"\n# Execution platform: ").await?;
                out.write_all(crate::actions::EXECUTION_PLATFORM.as_bytes())
                    .await?;
                out.write_all(b"\n").await?;
            }
            if !execution_info.is_empty() {
                out.write_all(b"  ExecutionInfo: {").await?;
                for (index, (name, value)) in execution_info.iter().enumerate() {
                    if index > 0 {
                        out.write_all(b", ").await?;
                    }
                    out.write_all(shell_escape(name).as_bytes()).await?;
                    out.write_all(b": ").await?;
                    out.write_all(shell_escape(value).as_bytes()).await?;
                }
                out.write_all(b"}\n").await?;
            }
        }
        ActionKind::FileWrite {
            contents,
            executable,
        } => {
            out.write_all(b"  IsExecutable: ").await?;
            out.write_all(if *executable { b"true\n" } else { b"false\n" })
                .await?;
            if options.include_file_write_contents() {
                out.write_all(b"  FileWriteContents: [").await?;
                out.write_all(
                    base64::engine::general_purpose::STANDARD
                        .encode(contents)
                        .as_bytes(),
                )
                .await?;
                out.write_all(b"]\n").await?;
            }
        }
    }
    out.write_all(b"\n").await
}

/// Writes the command line of an action that runs one, as Bazel's `commands` output does.
async fn write_command<W>(out: &mut W, action: &Action) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let Some(arguments) = action.arguments() else {
        return Ok(());
    };
    write_joined(
        out,
        arguments.iter().map(|argument| shell_escape(argument)),
        b" ",
    )
    .await?;
    out.write_all(b"\n").await
}

/// The target that `pattern` names, if it names a single one rather than a wildcard.
async fn explicit_target(
    workspace: &Arc<Workspace>,
    pattern: &str,
) -> anyhow::Result<Option<CanonicalLabel<'static>>> {
    // Evaluation reports invalid patterns.
    let Ok(pattern) =
        crate::bazel::label::parse_target_pattern(pattern, &crate::bazel::label::MAIN_REPO_ROOT)
    else {
        return Ok(None);
    };
    let crate::bazel::label::TargetPatternKind::Exact(name) = &pattern.target_kind else {
        return Ok(None);
    };
    if pattern.include_subpackages {
        return Ok(None);
    }
    let repository = match &pattern.repo {
        crate::bazel::label::Repo::Canonical(repo) => repo.clone().into_owned(),
        crate::bazel::label::Repo::Apparent(apparent) => workspace
            .main_repo()
            .await?
            .resolve_repo(apparent)
            .with_context(|| format!("Unknown apparent repository `{apparent}`"))?
            .into_owned(),
    };
    Ok(Some(CanonicalLabel::new(
        repository,
        pattern.package.clone().into_owned(),
        name.clone().into_owned(),
    )))
}

/// Why the target that `pattern` names explicitly is incompatible with the target platform, if
/// it names one and it is.
async fn requested_incompatibility(
    workspace: &Arc<Workspace>,
    actions: ActionAnalysis<'_>,
    pattern: &str,
) -> anyhow::Result<Option<Arc<Incompatible>>> {
    // Evaluation reports patterns that match nothing.
    let Some(label) = explicit_target(workspace, pattern).await? else {
        return Ok(None);
    };
    let Some(loaded) = workspace.load_target(&label).await? else {
        return Ok(None);
    };
    let target = ConfiguredTarget::new(loaded, ConfigurationKind::Target);
    actions
        .incompatibility(label, target.configuration, &mut Vec::new())
        .await
}

/// Runs `aquery`, writing the actions of the configured targets that `query` yields.
pub(crate) async fn aquery<W>(
    out: &mut W,
    invocation_options: Arc<crate::bazel::InvocationOptions>,
    build_options: &crate::BuildOptions,
    output: AqueryOutput,
    options: &AqueryOptions,
    query: &str,
) -> Result<(), QueryError>
where
    W: AsyncWrite + Unpin,
{
    let ast = crate::query_syntax::parse(query)?;
    // Like Bazel, report an invalid filter with the expression.
    let filters = ActionFilters::new(&ast.inner)
        .map_err(|error| QueryError::Analysis(anyhow::anyhow!("{error}\n{query}")))?;
    let workspace = Workspace::new(".", invocation_options)
        .await
        .map_err(crate::query::workspace_error)?;
    let configurations = Configurations::new(&workspace, build_options)
        .await
        .map_err(QueryError::Configuration)?;
    let mut universe = Vec::new();
    collect_target_patterns(&ast.inner, &mut universe);
    let analysis = Analysis {
        workspace: &workspace,
        configurations: &configurations,
        universe: &universe,
    };
    let compatibility = CompatibilityCache::default();
    let actions = ActionAnalysis {
        analysis,
        compatibility: &compatibility,
    };
    // Like Bazel, fail before writing anything if a target that a pattern names explicitly is
    // incompatible. Like the analysis of every target, this fails the build if it fails. Without
    // a target platform every target is compatible, so this loads nothing, leaving evaluation
    // lazy: `somepath()` may finish before a pattern that it doesn't need fails.
    if configurations.target_platform().is_some() {
        for pattern in &universe {
            if let Some(incompatible) = requested_incompatibility(&workspace, actions, pattern)
                .await
                .map_err(QueryError::Analysis)?
            {
                return Err(QueryError::Analysis(
                    incompatible.requested_error(&configurations),
                ));
            }
        }
    }
    // Like Bazel, analyze every compatible target of the universe, not just those whose actions
    // are written, so that an invalid target fails the query wherever it is. Each target is
    // checked as the universe is traversed, so evaluation stays lazy, and its actions are
    // dropped, so the targets whose actions are written are analyzed again rather than kept.
    let universe = analysis
        .walk_universe()
        .map(move |result| async move {
            let target = result?;
            actions
                .check(&target)
                .await
                .map_err(|error| format!("{error:#}"))?;
            Ok(target)
        })
        .buffered(ANALYSIS_CONCURRENCY)
        .boxed();
    let scope = Scope::new(ActionEnvironment {
        configured: ConfiguredEnvironment::with_universe(analysis, universe).await,
    });
    let targets = scope.eval(&ast.inner, Order::Any);

    // Analyze a few targets ahead, so that loading overlaps with writing, keeping their order.
    // Incompatible targets are skipped, so they have no actions.
    let mut analyzed = targets
        .map(|target| async move {
            // Like Bazel's, evaluation errors read the same as analysis errors, which the
            // universe's traversal reports among them.
            let target = target.map_err(|error| anyhow::anyhow!(error))?;
            let label = target.target.label.clone();
            let target_actions = match actions
                .incompatibility(label, target.configuration, &mut Vec::new())
                .await?
            {
                Some(_) => Vec::new(),
                None => actions.actions(&target).await?,
            };
            anyhow::Ok((target, target_actions))
        })
        .buffered(ANALYSIS_CONCURRENCY);
    let mut summary = Summary::default();
    while let Some(result) = analyzed.next().await {
        let (target, target_actions) = result.map_err(QueryError::Analysis)?;
        let Some(configuration) = configurations.get(target.configuration) else {
            continue;
        };
        for action in target_actions
            .iter()
            .filter(|action| filters.matches(action))
        {
            match output {
                AqueryOutput::Text => {
                    write_text(out, options, &target, configuration, action).await?
                }
                AqueryOutput::Commands => write_command(out, action).await?,
                AqueryOutput::Summary => {
                    summary.actions += 1;
                    *summary.mnemonics.entry(action.mnemonic).or_default() += 1;
                    *summary
                        .configurations
                        .entry(configuration.mnemonic().to_owned())
                        .or_default() += 1;
                }
            }
        }
        out.flush().await?;
    }
    if output == AqueryOutput::Summary {
        summary.write(out).await?;
        out.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filters(query: &str) -> Result<ActionFilters, String> {
        ActionFilters::new(&crate::query_syntax::parse(query).unwrap().inner)
    }

    fn action(mnemonic: &'static str, inputs: &[&str], outputs: &[&str]) -> Action {
        let artifacts = |names: &[&str]| {
            names
                .iter()
                .map(|name| {
                    Artifact::source(&CanonicalLabel::new(
                        crate::bazel::label::MAIN_REPO,
                        "",
                        name.to_string(),
                    ))
                })
                .collect()
        };
        Action {
            mnemonic,
            progress_message: String::new(),
            inputs: artifacts(inputs),
            outputs: artifacts(outputs),
            kind: ActionKind::FileWrite {
                contents: String::new(),
                executable: false,
            },
        }
    }

    #[test]
    fn filters_come_from_the_outermost_function_chain() {
        let compile = action("Compile", &["a.c", "a.h"], &["a.o"]);
        let link = action("Link", &["a.o"], &["a"]);
        let matching = |query| {
            let filters = filters(query).unwrap();
            [&compile, &link]
                .into_iter()
                .filter(|action| filters.matches(action))
                .map(|action| action.mnemonic)
                .collect::<Vec<_>>()
        };
        assert_eq!(matching("//:all"), ["Compile", "Link"]);
        // Patterns match whole names.
        assert_eq!(matching("mnemonic(Comp, //:all)"), Vec::<&str>::new());
        assert_eq!(matching("mnemonic('Comp.*', //:all)"), ["Compile"]);
        assert_eq!(matching("inputs('.*\\.o', //:all)"), ["Link"]);
        assert_eq!(matching("outputs('a', deps(//:all))"), ["Link"]);
        // One file must match every pattern of a function.
        assert_eq!(
            matching("inputs('a.*', inputs('.*h', //:all))"),
            ["Compile"]
        );
        assert_eq!(
            matching("inputs('a.c', inputs('a.h', //:all))"),
            Vec::<&str>::new()
        );
        assert_eq!(
            matching("mnemonic(Compile, outputs('a.o', //:all))"),
            ["Compile"]
        );
        // Filters outside the chain filter nothing.
        assert_eq!(
            matching("let x = inputs('a.c', //:all) in $x"),
            ["Compile", "Link"]
        );
        assert_eq!(matching("inputs('a.c', //:a) + //:b"), ["Compile", "Link"]);
    }

    #[test]
    fn filters_must_not_be_arguments_of_other_functions() {
        assert_eq!(
            filters("deps(inputs('.*', //:a))").unwrap_err(),
            "aquery filter functions (inputs, outputs, mnemonic) produce actions, and therefore \
             can't be the input of other function types: deps"
        );
        assert!(
            filters("inputs('(', //:a)")
                .unwrap_err()
                .starts_with("Wrong query syntax: ")
        );
        // The pattern alone must be valid, even though anchoring would balance it.
        assert!(filters("inputs('a)|(b', //:a)").is_err());
        assert_eq!(
            filters("mnemonic(Genrule)").unwrap_err(),
            "aquery filter functions (inputs, outputs, mnemonics) must have exactly 2 arguments"
        );
        // Filters off the chain are checked when they are evaluated. Like Bazel, the chain only
        // follows the first argument that is a function call, so a filter in a later argument is
        // off it, and passes its targets on.
        assert!(filters("deps(//:a + inputs('(', //:b))").is_ok());
        assert!(filters("somepath(deps(//:a), inputs('.*', //:b))").is_ok());
        assert!(filters("somepath(//:a, inputs('.*', //:b))").is_err());
    }

    #[test]
    fn incompatibility_chains_share_their_links() {
        let label =
            |name: &str| CanonicalLabel::new(crate::bazel::label::MAIN_REPO, "", name.to_owned());
        let root = Arc::new(Incompatible {
            label: label("root"),
            configuration: ConfigurationKind::Target,
            dependency: None,
            unsatisfied: vec![label("constraint")].into(),
        });
        let extend = |dependency, index: usize| {
            Arc::new(Incompatible::through(
                dependency,
                &label(&format!("dependent{index}")),
                ConfigurationKind::Target,
            ))
        };
        // A long chain of dependents holds one link each, rather than a copy of the chain.
        let mut chain = root.clone();
        for index in 0..2000 {
            chain = extend(chain, index);
        }
        assert_eq!(Arc::strong_count(&root), 2);
        let targets = chain.chain();
        assert_eq!(targets.len(), 2001);
        assert_eq!(targets[0].label.name(), "dependent1999");
        assert_eq!(targets[2000].label.name(), "root");
        assert_eq!(chain.unsatisfied[..], [label("constraint")]);

        // A generated file stands in for its rule at the start of the chain.
        let file = root.instead(&label("file.txt"), ConfigurationKind::Target);
        assert_eq!(
            file.chain()
                .iter()
                .map(|target| target.label.name())
                .collect::<Vec<_>>(),
            ["file.txt"]
        );
        assert_eq!(file.unsatisfied[..], [label("constraint")]);

        // Two chains that share their first 100,000 links. Dropping one recursively would
        // overflow this stack, and the other keeps the links they share.
        let mut shared = root.clone();
        for index in 0..100_000 {
            shared = extend(shared, index);
        }
        let kept = extend(shared.clone(), 100_000);
        let mut dropped = shared;
        for index in 100_001..200_000 {
            dropped = extend(dropped, index);
        }
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || drop(dropped))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(kept.chain().len(), 100_002);
        drop(chain);
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || drop(kept))
            .unwrap()
            .join()
            .unwrap();
        // Every link that held the root is gone.
        assert_eq!(Arc::strong_count(&root), 1);
    }

    #[test]
    fn boolean_options_follow_their_last_spelling() {
        assert!(enabled(None, false, true));
        assert!(!enabled(None, false, false));
        assert!(!enabled(Some(false), false, true));
        assert!(!enabled(None, true, true));
        assert!(enabled(Some(true), false, false));
    }
}
