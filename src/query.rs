use crate::bazel::InvocationOptions;
use crate::bazel::label::{CanonicalLabel, MAIN_REPO_ROOT};
use crate::bazel::target::Target;
use crate::query_engine::{
    Dependencies, Order, QueryEnvironment, QueryResults, QueryTarget, Scope, failure, some_path,
    sorted,
};
use crate::query_syntax::{Expr, QuerySyntaxError};
use crate::workspace::{ExpandedTarget, ExpandedTargetKind, Workspace};
use chumsky::span::Spanned;
use clap::ValueEnum;
use futures::FutureExt;
use futures::stream::StreamExt;
use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum QueryOutput {
    #[default]
    Label,
    LabelKind,
}

/// Values of `--order_output`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum OrderOutput {
    /// No particular order: each result is printed as soon as it is found
    No,
    /// Dependency order (not supported yet)
    Deps,
    /// Label order, Bazel's default for the `label` and `label_kind` outputs
    #[default]
    Auto,
    /// Dependency order with ties broken by label (not supported yet)
    Full,
}

#[derive(Debug)]
pub enum QueryError {
    Syntax(QuerySyntaxError),
    UnsupportedOrderOutput(OrderOutput),
    NotInWorkspace(std::io::Error),
    Environment(std::io::Error),
    Evaluation(anyhow::Error),
    /// A failure that fails the build, rather than just the query, as in `aquery`.
    Analysis(anyhow::Error),
    Output(std::io::Error),
}

impl fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(error) => error.fmt(formatter),
            Self::UnsupportedOrderOutput(order) => write!(
                formatter,
                "--order_output={} is not supported yet",
                order.to_possible_value().unwrap().get_name()
            ),
            Self::NotInWorkspace(error) => error.fmt(formatter),
            Self::Environment(error) => error.fmt(formatter),
            Self::Evaluation(error) | Self::Analysis(error) => write!(formatter, "{error:#}"),
            Self::Output(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for QueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Syntax(error) => Some(error),
            Self::UnsupportedOrderOutput(_) => None,
            Self::NotInWorkspace(error) => Some(error),
            Self::Environment(error) => Some(error),
            Self::Evaluation(error) | Self::Analysis(error) => Some(error.as_ref()),
            Self::Output(error) => Some(error),
        }
    }
}

impl From<QuerySyntaxError> for QueryError {
    fn from(error: QuerySyntaxError) -> Self {
        Self::Syntax(error)
    }
}

impl From<anyhow::Error> for QueryError {
    fn from(error: anyhow::Error) -> Self {
        Self::Evaluation(error)
    }
}

impl From<std::io::Error> for QueryError {
    fn from(error: std::io::Error) -> Self {
        Self::Output(error)
    }
}

pub(crate) fn workspace_error(error: std::io::Error) -> QueryError {
    if error.kind() == std::io::ErrorKind::NotFound {
        QueryError::NotInWorkspace(error)
    } else {
        QueryError::Environment(error)
    }
}

impl QueryTarget for ExpandedTarget {
    type Key = CanonicalLabel<'static>;

    fn key(&self) -> Self::Key {
        self.label.clone()
    }

    fn cmp_key(&self, other: &Self) -> Ordering {
        self.label.cmp(&other.label)
    }
}

/// The loading-phase query's environment: unconfigured targets, with every `select()` branch.
#[derive(Clone)]
struct LoadingEnvironment {
    workspace: Arc<Workspace>,
}

impl<'a> QueryEnvironment<'a> for LoadingEnvironment {
    type Target = ExpandedTarget;

    fn command(&self) -> &'static str {
        "query"
    }

    // Patterns expand in label order, which suits every order.
    fn pattern(&self, pattern: &'a str, _order: Order) -> QueryResults<'a, ExpandedTarget> {
        match crate::bazel::label::parse_target_pattern(pattern, &MAIN_REPO_ROOT) {
            Ok(pattern) => self
                .workspace
                .clone()
                .expand_pattern(pattern)
                .map(|result| result.map_err(|error| error.to_string()))
                .boxed(),
            Err(error) => failure(error.to_string()),
        }
    }

    fn dependencies(&self) -> Dependencies<'a, ExpandedTarget> {
        let workspace = self.workspace.clone();
        Box::new(move |target| {
            let workspace = workspace.clone();
            async move { unconfigured_dependencies(&workspace, &target).await }.boxed()
        })
    }

    fn function(
        &self,
        scope: &Scope<'a, Self>,
        name: &'a str,
        args: &'a [Spanned<Expr<'a>>],
        order: Order,
    ) -> Option<QueryResults<'a, ExpandedTarget>> {
        match name {
            "somepath" => Some(self.eval_somepath(scope, args, order)),
            _ => None,
        }
    }
}

impl LoadingEnvironment {
    /// Evaluates `somepath(from, to)`: the targets on some path from a target of `from` to one of
    /// `to`, or none if there is no such path.
    fn eval_somepath<'a>(
        &self,
        scope: &Scope<'a, Self>,
        args: &'a [Spanned<Expr<'a>>],
        order: Order,
    ) -> QueryResults<'a, ExpandedTarget> {
        let [from, to] = args else {
            return failure("somepath() expects two arguments");
        };
        let path = some_path(
            scope.eval(&from.inner, Order::Any),
            scope.eval(&to.inner, Order::Any),
            |target: &ExpandedTarget| target.label.clone(),
            self.dependencies(),
        );
        match order {
            // From the start of the path to its end, as Bazel prints a top-level somepath().
            Order::Any => path,
            Order::Sorted => sorted(path),
        }
    }
}

async fn unconfigured_dependencies(
    workspace: &Arc<Workspace>,
    target: &ExpandedTarget,
) -> anyhow::Result<Vec<ExpandedTarget>> {
    let labels = unconfigured_dependency_labels(workspace, target).await?;
    // Load the dependencies concurrently, reporting the first failure in label order.
    futures::future::join_all(labels.iter().map(|label| workspace.load_target(label)))
        .await
        .into_iter()
        .zip(&labels)
        .map(|(dependency, label)| {
            let dependency =
                dependency?.ok_or_else(|| anyhow::anyhow!("target `{label}` does not exist"))?;
            Ok(dependency.expanded)
        })
        .collect()
}

async fn unconfigured_dependency_labels(
    workspace: &Arc<Workspace>,
    target: &ExpandedTarget,
) -> anyhow::Result<Vec<CanonicalLabel<'static>>> {
    let loaded = workspace
        .load_target(&target.label)
        .await?
        .ok_or_else(|| anyhow::anyhow!("target `{}` does not exist", target.label))?;
    let mut labels = Vec::new();
    match &loaded.target {
        Target::Rule(rule) => rule.visit_dependency_labels(|label| labels.push(label.clone())),
        Target::GeneratedFile(generated) => labels.push(
            target
                .label
                .same_package_label(generated.generating_rule.clone()),
        ),
        Target::SourceFile(_) => {}
    }
    labels.sort();
    labels.dedup();
    Ok(labels)
}

pub async fn query<W>(
    out: &mut W,
    options: Arc<InvocationOptions>,
    output: QueryOutput,
    order_output: OrderOutput,
    query: &str,
) -> Result<(), QueryError>
where
    W: AsyncWrite + Unpin,
{
    let order = match order_output {
        OrderOutput::No => Order::Any,
        OrderOutput::Auto => Order::Sorted,
        // Placeholder. Bazel sorts these once, at output time, over the graph of edges that
        // evaluation followed. Supporting them means evaluating in `Order::Any` while recording
        // those edges, then sorting the results topologically.
        OrderOutput::Deps | OrderOutput::Full => {
            return Err(QueryError::UnsupportedOrderOutput(order_output));
        }
    };
    let ast = crate::query_syntax::parse(query)?;
    // Like Bazel, label order doesn't apply to a top-level somepath(), which prints its path in
    // dependency order.
    let order = match &ast.inner {
        Expr::Function("somepath", _) => Order::Any,
        _ => order,
    };

    let workspace = Workspace::new(".", options)
        .await
        .map_err(workspace_error)?;
    let mut result = Scope::new(LoadingEnvironment { workspace }).eval(&ast.inner, order);
    while let Some(target) = result.next().await {
        let target = target.map_err(|error| anyhow::anyhow!("Query evaluation error: {error}"))?;
        if output == QueryOutput::LabelKind {
            write_kind(out, &target.kind).await?;
        }
        write_label(out, &target.label).await?;
        out.write_all(b"\n").await?;
        out.flush().await?;
    }
    Ok(())
}

/// Writes the kind of a target as the `label_kind` output does, followed by a space.
pub(crate) async fn write_kind<W>(out: &mut W, kind: &ExpandedTargetKind) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    match kind {
        ExpandedTargetKind::Rule(rule_class) => {
            out.write_all(rule_class.as_bytes()).await?;
            out.write_all(b" rule ").await
        }
        ExpandedTargetKind::SourceFile => out.write_all(b"source file ").await,
        ExpandedTargetKind::GeneratedFile => out.write_all(b"generated file ").await,
    }
}

pub(crate) async fn write_label<W>(out: &mut W, label: &CanonicalLabel<'_>) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    if !label.repo.as_str().is_empty() {
        out.write_all(b"@@").await?;
        out.write_all(label.repo.as_str().as_bytes()).await?;
    }
    out.write_all(b"//").await?;
    out.write_all(label.package().as_bytes()).await?;
    out.write_all(b":").await?;
    out.write_all(label.name().as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_errors_distinguish_absence_from_environment_failures() {
        assert!(matches!(
            workspace_error(std::io::Error::from(std::io::ErrorKind::NotFound)),
            QueryError::NotInWorkspace(_)
        ));
        assert!(matches!(
            workspace_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            QueryError::Environment(_)
        ));
    }

    #[tokio::test]
    async fn recursive_patterns_expand_in_label_order() {
        use assert_fs::prelude::*;

        // Sorted set operations rely on this order, which differs from that of printed labels.
        let temp = assert_fs::TempDir::new().unwrap();
        temp.child("MODULE.bazel")
            .write_str("module(name = \"order\")\n")
            .unwrap();
        for package in ["", "a", "a-c", "a/b", "b"] {
            temp.child(format!("{package}/BUILD.bazel").trim_start_matches('/'))
                .write_str("filegroup(name = \"z\")\nfilegroup(name = \"y\")\n")
                .unwrap();
        }
        let workspace = Workspace::new(
            temp.path(),
            Arc::new(InvocationOptions {
                ignore_dev_dependency: false,
            }),
        )
        .await
        .unwrap();
        let expr = crate::query_syntax::Expr::String("//...");
        let labels = Scope::new(LoadingEnvironment { workspace })
            .eval(&expr, Order::Sorted)
            .map(|result| result.unwrap().label)
            .collect::<Vec<_>>()
            .await;
        assert_eq!(labels.len(), 10);
        assert!(labels.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
