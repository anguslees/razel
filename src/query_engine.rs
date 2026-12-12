//! Evaluation of query expressions, shared by `query`, `cquery` and `aquery`.
//!
//! Each command supplies a [`QueryEnvironment`] for what differs between them: the targets that a
//! pattern matches, the dependencies of a target, and the functions only that command has.
//! Everything else, from `let` bindings and set operations to `deps()`, is evaluated here.
//!
//! Expressions evaluate to lazy streams. Each operator reads its operands as it is read, and
//! retains only what it needs to remove duplicates, so results are written as soon as they are
//! known rather than once the whole result set has been built.

use crate::query_syntax::{Expr, SetOp};
use crate::stream_tee::{StreamTee, StreamTeeExt};
use chumsky::span::Spanned;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, FusedStream, StreamExt};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;

/// The order in which an expression yields its results. No expression asks its operands for a
/// stricter order than its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Order {
    /// Any order, yielding each result as soon as it is known.
    Any,
    /// Increasing order of [`QueryTarget::cmp_key`], without duplicates.
    Sorted,
}

/// The results of an expression. An error ends the results.
pub(crate) type QueryResults<'a, T> = BoxStream<'a, Result<T, String>>;

/// Finds the direct dependencies of a target, for `deps()`.
pub(crate) type Dependencies<'a, T> =
    Box<dyn Fn(T) -> BoxFuture<'a, anyhow::Result<Vec<T>>> + Send + 'a>;

/// A result of a query: an unconfigured target for `query`, a configured one otherwise.
pub(crate) trait QueryTarget: Clone + Send + Sync {
    /// What makes results the same, so that sets of them hold each once.
    type Key: Clone + Eq + Hash + Send;

    fn key(&self) -> Self::Key;

    /// The order of sorted results. Targets compare equal exactly when their keys are equal.
    fn cmp_key(&self, other: &Self) -> Ordering;
}

/// What a query command adds to the evaluation of expressions.
///
/// Environments are cloned into nested scopes, so they should be cheap to clone. Evaluation
/// creates every stream before any is read, so an environment may hand out readers of shared
/// streams.
pub(crate) trait QueryEnvironment<'a>: Clone + Send + 'a {
    type Target: QueryTarget + 'a;

    /// The command's name, for errors.
    fn command(&self) -> &'static str;

    /// Yields the targets that `pattern` matches, in `order`.
    fn pattern(&self, pattern: &'a str, order: Order) -> QueryResults<'a, Self::Target>;

    /// The dependencies of targets, for `deps()` and `somepath()`. Traversals keep the function
    /// until they end, so it should not hold readers of shared streams.
    fn dependencies(&self) -> Dependencies<'a, Self::Target>;

    /// Evaluates function `name`, if the command has it besides the shared ones.
    fn function(
        &self,
        scope: &Scope<'a, Self>,
        name: &'a str,
        args: &'a [Spanned<Expr<'a>>],
        order: Order,
    ) -> Option<QueryResults<'a, Self::Target>> {
        let _ = (scope, name, args, order);
        None
    }
}

/// The environment and variables in which an expression is evaluated.
#[derive(Clone)]
pub(crate) struct Scope<'a, E: QueryEnvironment<'a>> {
    pub(crate) env: E,
    /// Each binding is evaluated once and replayed to every reference. A tee buffers only
    /// results that a lagging reference has not consumed yet. Later bindings hide earlier ones.
    bindings: Vec<(&'a str, StreamTee<QueryResults<'a, E::Target>>)>,
}

impl<'a, E: QueryEnvironment<'a>> Scope<'a, E> {
    pub(crate) fn new(env: E) -> Self {
        Self {
            env,
            bindings: Vec::new(),
        }
    }

    /// Evaluates `expr`, yielding its results in `order`.
    pub(crate) fn eval(&self, expr: &'a Expr<'a>, order: Order) -> QueryResults<'a, E::Target> {
        match expr {
            Expr::String(pattern) => self.env.pattern(pattern, order),
            Expr::Function("deps", args) => self.eval_deps(args, order),
            Expr::Function("somepath", args) => self.eval_somepath(args, order),
            Expr::Function(name, args) => self
                .env
                .function(self, name, args, order)
                .unwrap_or_else(|| {
                    failure(format!(
                        "Function {name} is not supported by {}",
                        self.env.command()
                    ))
                }),
            Expr::Let(name, value, body) => self.eval_let(name, &value.inner, &body.inner, order),
            Expr::Variable(name) => {
                match self.bindings.iter().rev().find(|(bound, _)| bound == name) {
                    Some((_, value)) => value.clone().boxed(),
                    None => failure(format!("Undefined variable {name}")),
                }
            }
            Expr::SetOp(op, left, right) => {
                let left = self.eval(&left.inner, order);
                let right = self.eval(&right.inner, order);
                match (order, op) {
                    (Order::Any, SetOp::Union) => union(left, right),
                    (Order::Any, SetOp::Intersect) => filter_by(left, right, true),
                    (Order::Any, SetOp::Difference) => filter_by(left, right, false),
                    (Order::Sorted, SetOp::Union) => merge_sorted(left, right, |_, _| true),
                    (Order::Sorted, SetOp::Intersect) => {
                        merge_sorted(left, right, |in_left, in_right| in_left && in_right)
                    }
                    (Order::Sorted, SetOp::Difference) => {
                        merge_sorted(left, right, |in_left, in_right| in_left && !in_right)
                    }
                }
            }
        }
    }

    fn eval_let(
        &self,
        name: &'a str,
        value: &'a Expr<'a>,
        body: &'a Expr<'a>,
        order: Order,
    ) -> QueryResults<'a, E::Target> {
        if !body.references(name) {
            // Like Bazel, evaluate the binding before the body even when nothing uses it, so its
            // errors still fail the query.
            let mut value = self.eval(value, Order::Any);
            let mut body = self.eval(body, order);
            return async_stream::stream! {
                while let Some(result) = value.next().await {
                    if let Err(error) = result {
                        yield Err(error);
                        return;
                    }
                }
                while let Some(result) = body.next().await {
                    yield result;
                }
            }
            .boxed();
        }
        // No reference to the binding needs a stricter order than the body, so one evaluation
        // in the body's order serves them all.
        let value = self.eval(value, order).tee();
        let mut nested = self.clone();
        nested.bindings.push((name, value));
        nested.eval(body, order)
    }

    fn eval_deps(
        &self,
        args: &'a [Spanned<Expr<'a>>],
        order: Order,
    ) -> QueryResults<'a, E::Target> {
        let (roots, max_depth) = match deps_arguments(args) {
            Ok(arguments) => arguments,
            Err(error) => return failure(error),
        };
        // Sorted results are sorted after the traversal, so the roots may arrive in any order.
        let targets = breadth_first(
            self.eval(roots, Order::Any),
            max_depth,
            E::Target::key,
            self.env.dependencies(),
        );
        match order {
            Order::Any => targets,
            Order::Sorted => sorted(targets),
        }
    }

    /// Evaluates `somepath(from, to)`: the targets on some path from a target of `from` to one of
    /// `to`, or none if there is no such path.
    fn eval_somepath(
        &self,
        args: &'a [Spanned<Expr<'a>>],
        order: Order,
    ) -> QueryResults<'a, E::Target> {
        let [from, to] = args else {
            return failure("somepath() expects two arguments");
        };
        let path = some_path(
            self.eval(&from.inner, Order::Any),
            self.eval(&to.inner, Order::Any),
            E::Target::key,
            self.env.dependencies(),
        );
        match order {
            // From the start of the path to its end, as Bazel prints a top-level somepath().
            Order::Any => path,
            Order::Sorted => sorted(path),
        }
    }
}

/// Results that are just `error`.
pub(crate) fn failure<'a, T: Send + 'a>(error: impl Into<String>) -> QueryResults<'a, T> {
    stream::once(futures::future::ready(Err(error.into()))).boxed()
}

/// The roots and maximum depth of `deps(expr[, depth])`.
fn deps_arguments<'e, 'a>(
    args: &'e [Spanned<Expr<'a>>],
) -> Result<(&'e Expr<'a>, Option<usize>), String> {
    let [roots, depth @ ..] = args else {
        return Err("deps() expects one or two arguments".to_owned());
    };
    let max_depth = match depth {
        [] => None,
        [depth] => match &depth.inner {
            Expr::String(depth) => Some(
                depth
                    .parse::<usize>()
                    .map_err(|_| "deps() depth must be a non-negative integer".to_owned())?,
            ),
            _ => return Err("deps() depth must be a non-negative integer".to_owned()),
        },
        _ => return Err("deps() expects one or two arguments".to_owned()),
    };
    Ok((&roots.inner, max_depth))
}

/// Yields `roots` and their transitive dependencies breadth first: the roots as they arrive, then
/// each further level once the previous one is complete, so every target is found at its minimum
/// depth, which `max_depth` limits. Each target's dependencies are resolved right after it is
/// yielded, while its package is likely still loaded. Only keys and the next level are retained.
pub(crate) fn breadth_first<'a, T, K>(
    roots: BoxStream<'a, Result<T, String>>,
    max_depth: Option<usize>,
    key: impl Fn(&T) -> K + Send + 'a,
    dependencies: impl Fn(T) -> BoxFuture<'a, anyhow::Result<Vec<T>>> + Send + 'a,
) -> BoxStream<'a, Result<T, String>>
where
    T: Clone + Send + 'a,
    K: Eq + Hash + Send + 'a,
{
    async_stream::stream! {
        let mut seen = HashSet::new();
        let mut level = roots;
        let mut depth = 0;
        loop {
            let mut next = Vec::new();
            let mut found = HashSet::new();
            while let Some(target) = level.next().await {
                let target = match target {
                    Ok(target) => target,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                if !seen.insert(key(&target)) {
                    continue;
                }
                yield Ok(target.clone());
                if max_depth.is_some_and(|max_depth| depth >= max_depth) {
                    continue;
                }
                match dependencies(target).await {
                    Ok(dependencies) => {
                        for dependency in dependencies {
                            let dependency_key = key(&dependency);
                            // A later target of this level may still be found here; it is skipped
                            // when the next level is read.
                            if !seen.contains(&dependency_key) && found.insert(dependency_key) {
                                next.push(dependency);
                            }
                        }
                    }
                    Err(error) => {
                        yield Err(error.to_string());
                        return;
                    }
                }
            }
            if next.is_empty() {
                return;
            }
            level = stream::iter(next.into_iter().map(Ok)).boxed();
            depth += 1;
        }
    }
    .boxed()
}

/// A target that [`some_path`] reached, with the path that reached it.
struct PathStep<T> {
    target: T,
    previous: Option<Arc<PathStep<T>>>,
}

impl<T> Drop for PathStep<T> {
    /// The default drop frees each step from inside its successor's drop, nesting a call per step,
    /// so a long enough path overflows the stack. Instead, free the steps that this one solely
    /// owns in a loop.
    fn drop(&mut self) {
        let mut previous = self.previous.take();
        while let Some(mut step) = previous.and_then(Arc::into_inner) {
            previous = step.previous.take();
        }
    }
}

/// Yields the targets on a path from one of `roots` to one of `ends`, starting at the root, or
/// nothing if no end is reachable.
///
/// The search is breadth first from the roots, and reads both arguments lazily. Each round
/// concurrently reads the next end and visits the next target, and the search stops at the first
/// round that completes a path: with an end that the search has reached, or a target among the ends
/// read so far. So it can succeed before reading the rest of either argument or resolving the rest
/// of the closure, and so without their errors. The rounds don't depend on which side is quicker,
/// so neither does the result. The path is a shortest one to its end, but a nearer end that is read
/// later can lose to it. Until every end is read, the search keeps the path to every target it has
/// reached; after that, only to the targets it has yet to visit.
fn some_path<'a, T, K>(
    roots: BoxStream<'a, Result<T, String>>,
    ends: BoxStream<'a, Result<T, String>>,
    key: impl Fn(&T) -> K + Clone + Send + 'a,
    dependencies: impl Fn(T) -> BoxFuture<'a, anyhow::Result<Vec<T>>> + Send + 'a,
) -> BoxStream<'a, Result<T, String>>
where
    T: Clone + Send + Sync + 'a,
    K: Eq + std::hash::Hash + Send + 'a,
{
    let roots = roots
        .map(|root| {
            root.map(|target| {
                Arc::new(PathStep {
                    target,
                    previous: None,
                })
            })
        })
        .boxed();
    let step_key = key.clone();
    let steps = breadth_first(
        roots,
        None,
        move |step: &Arc<PathStep<T>>| step_key(&step.target),
        move |step| {
            let found = dependencies(step.target.clone());
            async move {
                Ok(found
                    .await?
                    .into_iter()
                    .map(|target| {
                        Arc::new(PathStep {
                            target,
                            previous: Some(step.clone()),
                        })
                    })
                    .collect())
            }
            .boxed()
        },
    );
    async_stream::stream! {
        let mut ends = ends.fuse();
        let mut steps = steps.fuse();
        // The targets reached so far, while an end read later might be one of them.
        let mut reached = HashMap::new();
        // The ends read so far but not reached, while the search might still reach them.
        let mut wanted = HashSet::new();
        let path = loop {
            let (end, step) = futures::join!(ends.next(), steps.next());
            let mut path = None;
            let mut error = None;
            match end {
                Some(Ok(end)) => {
                    let end = key(&end);
                    if let Some(step) = reached.get(&end) {
                        path = Some(Arc::clone(step));
                    } else if !steps.is_terminated() {
                        wanted.insert(end);
                    }
                }
                Some(Err(end_error)) => error = Some(end_error),
                None => reached = HashMap::new(),
            }
            match step {
                Some(Ok(step)) => {
                    let step_key = key(&step.target);
                    if path.is_none() && wanted.contains(&step_key) {
                        path = Some(Arc::clone(&step));
                    }
                    if !ends.is_terminated() {
                        reached.insert(step_key, step);
                    }
                }
                Some(Err(step_error)) => {
                    error.get_or_insert(step_error);
                }
                None => wanted = HashSet::new(),
            }
            if path.is_some() {
                break path;
            }
            // With every end read and none left to reach, there is no path, whatever the errors.
            if ends.is_terminated() && wanted.is_empty() {
                break None;
            }
            if let Some(error) = error {
                yield Err(error);
                return;
            }
        };
        let mut targets = Vec::new();
        let mut at = path;
        while let Some(step) = at {
            targets.push(step.target.clone());
            at = step.previous.clone();
        }
        for target in targets.into_iter().rev() {
            yield Ok(target);
        }
    }
    .boxed()
}

/// Yields the results of `left`, then those of `right` that `left` lacked.
fn union<'a, T: QueryTarget + 'a>(
    left: QueryResults<'a, T>,
    right: QueryResults<'a, T>,
) -> QueryResults<'a, T> {
    async_stream::stream! {
        let mut seen = HashSet::new();
        for mut values in [left, right] {
            while let Some(result) = values.next().await {
                match result {
                    Ok(target) if seen.insert(target.key()) => yield Ok(target),
                    Ok(_) => {}
                    Err(error) => yield Err(error),
                }
            }
        }
    }
    .boxed()
}

/// Yields the results of `left` that are in `right` if `include_matches`, or else those that are
/// not. `right` is read first, keeping only its keys.
fn filter_by<'a, T: QueryTarget + 'a>(
    mut left: QueryResults<'a, T>,
    mut right: QueryResults<'a, T>,
    include_matches: bool,
) -> QueryResults<'a, T> {
    async_stream::stream! {
        let mut right_keys = HashSet::new();
        while let Some(result) = right.next().await {
            match result {
                Ok(target) => {
                    right_keys.insert(target.key());
                }
                Err(error) => yield Err(error),
            }
        }
        let mut seen = HashSet::new();
        while let Some(result) = left.next().await {
            match result {
                Ok(target) => {
                    let key = target.key();
                    if right_keys.contains(&key) == include_matches && seen.insert(key) {
                        yield Ok(target);
                    }
                }
                Err(error) => yield Err(error),
            }
        }
    }
    .boxed()
}

/// Merges two sorted streams, keeping each target for which `keep(in_left, in_right)` holds.
/// Both streams are read to the end, so neither stream's errors are skipped.
fn merge_sorted<'a, T: QueryTarget + 'a>(
    mut left: QueryResults<'a, T>,
    mut right: QueryResults<'a, T>,
    keep: fn(bool, bool) -> bool,
) -> QueryResults<'a, T> {
    async_stream::stream! {
        let (mut next_left, mut next_right) = (None, None);
        let (mut pull_left, mut pull_right) = (true, true);
        loop {
            if pull_left {
                next_left = match left.next().await.transpose() {
                    Ok(next) => next,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
            }
            if pull_right {
                next_right = match right.next().await.transpose() {
                    Ok(next) => next,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
            }
            let ordering = match (&next_left, &next_right) {
                (None, None) => return,
                (Some(a), Some(b)) => a.cmp_key(b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
            };
            // Advance each stream holding the smallest target; an ended stream is never polled
            // again.
            (pull_left, pull_right) = (ordering.is_le(), ordering.is_ge());
            let target = if pull_left { next_left.take() } else { next_right.take() };
            if keep(pull_left, pull_right) && let Some(target) = target {
                yield Ok(target);
            }
        }
    }
    .boxed()
}

/// Yields `results` in sorted order. On failure, the results found before the error precede it.
fn sorted<'a, T: QueryTarget + 'a>(mut results: QueryResults<'a, T>) -> QueryResults<'a, T> {
    async_stream::stream! {
        let mut targets = Vec::new();
        let mut failure = None;
        while let Some(result) = results.next().await {
            match result {
                Ok(target) => targets.push(target),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        targets.sort_unstable_by(T::cmp_key);
        targets.dedup_by(|a, b| a.cmp_key(b).is_eq());
        for target in targets {
            yield Ok(target);
        }
        if let Some(error) = failure {
            yield Err(error);
        }
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bazel::label::{CanonicalLabel, MAIN_REPO};
    use crate::workspace::{ExpandedTarget, ExpandedTargetKind};
    use std::collections::HashMap;

    fn results(targets: &[(&str, &str)]) -> Vec<Result<ExpandedTarget, String>> {
        targets
            .iter()
            .map(|(package, name)| {
                Ok(ExpandedTarget {
                    label: CanonicalLabel::new(MAIN_REPO, package.to_string(), name.to_string()),
                    kind: ExpandedTargetKind::SourceFile,
                })
            })
            .collect()
    }

    async fn labels(
        stream: QueryResults<'_, ExpandedTarget>,
    ) -> Vec<Result<(String, String), String>> {
        stream
            .map(|result| {
                result.map(|target| {
                    let label = target.label;
                    (label.package().to_owned(), label.name().to_owned())
                })
            })
            .collect()
            .await
    }

    fn expected(targets: &[(&str, &str)]) -> Vec<Result<(String, String), String>> {
        targets
            .iter()
            .map(|(package, name)| Ok((package.to_string(), name.to_string())))
            .collect()
    }

    #[tokio::test]
    async fn sorted_set_operations_merge_in_label_order() {
        // Package paths compare as whole strings, so `a-c` sorts between `a` and `a/b`.
        let left = [("a", "x"), ("a-c", "x"), ("a/b", "x")];
        let right = [("a", "y"), ("a-c", "x"), ("b", "x")];
        let merge = |keep| {
            merge_sorted(
                stream::iter(results(&left)).boxed(),
                stream::iter(results(&right)).boxed(),
                keep,
            )
        };
        assert_eq!(
            labels(merge(|_, _| true)).await,
            expected(&[
                ("a", "x"),
                ("a", "y"),
                ("a-c", "x"),
                ("a/b", "x"),
                ("b", "x")
            ])
        );
        assert_eq!(
            labels(merge(|in_left, in_right| in_left && in_right)).await,
            expected(&[("a-c", "x")])
        );
        assert_eq!(
            labels(merge(|in_left, in_right| in_left && !in_right)).await,
            expected(&[("a", "x"), ("a/b", "x")])
        );

        // An error after the last kept label still ends the merge in failure.
        let mut late_error = results(&[("b", "x")]);
        late_error.push(Err("late error".to_owned()));
        assert_eq!(
            labels(merge_sorted(
                stream::iter(results(&[("a", "x")])).boxed(),
                stream::iter(late_error).boxed(),
                |in_left, in_right| in_left && in_right,
            ))
            .await,
            vec![Err("late error".to_owned())]
        );
    }

    #[tokio::test]
    async fn unordered_set_operations_keep_left_order_without_duplicates() {
        let left = || stream::iter(results(&[("b", "x"), ("a", "x"), ("b", "x")])).boxed();
        let right = || stream::iter(results(&[("c", "x"), ("a", "x")])).boxed();
        assert_eq!(
            labels(union(left(), right())).await,
            expected(&[("b", "x"), ("a", "x"), ("c", "x")])
        );
        assert_eq!(
            labels(filter_by(left(), right(), true)).await,
            expected(&[("a", "x")])
        );
        assert_eq!(
            labels(filter_by(left(), right(), false)).await,
            expected(&[("b", "x")])
        );
        assert_eq!(
            labels(sorted(left())).await,
            expected(&[("a", "x"), ("b", "x")])
        );
    }

    #[test]
    fn deps_arguments_take_an_expression_and_an_optional_depth() {
        let parse = |source| crate::query_syntax::parse(source).unwrap().inner;
        let Expr::Function(_, args) = parse("deps(//:a, 2)") else {
            unreachable!()
        };
        assert_eq!(deps_arguments(&args), Ok((&Expr::String("//:a"), Some(2))));
        for (source, error) in [
            ("deps()", "deps() expects one or two arguments"),
            ("deps(//:a, 1, 2)", "deps() expects one or two arguments"),
            (
                "deps(//:a, many)",
                "deps() depth must be a non-negative integer",
            ),
            (
                "deps(//:a, //:b)",
                "deps() depth must be a non-negative integer",
            ),
            (
                "deps(//:a, deps(//:b))",
                "deps() depth must be a non-negative integer",
            ),
        ] {
            let Expr::Function(_, args) = parse(source) else {
                unreachable!()
            };
            assert_eq!(deps_arguments(&args), Err(error.to_owned()), "{source}");
        }
    }

    #[tokio::test]
    async fn some_path_finds_the_first_path_that_completes() {
        // `broken` has no entry, so resolving its dependencies fails.
        let edges = HashMap::from([
            ("a", vec!["b", "c"]),
            ("b", vec!["d"]),
            ("c", vec!["d", "e"]),
            ("d", vec!["cycle"]),
            ("cycle", vec!["c"]),
            ("e", vec!["broken"]),
            ("leaf", vec![]),
        ]);
        // An argument, whose `error` stands for an error, and whose results each take `delay`
        // polls to arrive.
        let argument = |names: &[&'static str], delay: usize| {
            stream::iter(names.to_vec())
                .then(move |name| async move {
                    for _ in 0..delay {
                        tokio::task::yield_now().await;
                    }
                    match name {
                        "error" => Err("error".to_owned()),
                        name => Ok(name),
                    }
                })
                .boxed()
        };
        let search_with =
            |roots: &[&'static str], ends: &[&'static str], delays: (usize, usize)| {
                let edges = edges.clone();
                some_path(
                    argument(roots, delays.0),
                    argument(ends, delays.1),
                    |name: &&'static str| *name,
                    move |name| {
                        let dependencies = edges.get(name).cloned();
                        async move {
                            dependencies.ok_or_else(|| anyhow::anyhow!("cannot resolve `{name}`"))
                        }
                        .boxed()
                    },
                )
                .collect::<Vec<_>>()
            };
        let search =
            |roots: &[&'static str], ends: &[&'static str]| search_with(roots, ends, (0, 0));
        let path = |names: &[&'static str]| names.iter().map(|name| Ok(*name)).collect::<Vec<_>>();
        let failed = |error: &str| vec![Err(error.to_owned())];

        // Of the two shortest paths, the one through the first dependency wins, and so does the
        // end that the search reaches first.
        assert_eq!(search(&["a"], &["d"]).await, path(&["a", "b", "d"]));
        assert_eq!(search(&["a"], &["e", "d"]).await, path(&["a", "b", "d"]));
        assert_eq!(search(&["a"], &["e"]).await, path(&["a", "c", "e"]));
        // The path is in dependency order, through a cycle.
        assert_eq!(
            search(&["b"], &["c"]).await,
            path(&["b", "d", "cycle", "c"])
        );
        // Like Bazel, a root that is an end is a path by itself, even if another root leads to it.
        assert_eq!(search(&["a"], &["a"]).await, path(&["a"]));
        assert_eq!(search(&["b", "d"], &["d"]).await, path(&["d"]));
        // An end read after the search reached it completes a path too. A nearer end read after
        // the search completes a path loses to it.
        assert_eq!(
            search(&["a"], &["x", "x", "x", "b"]).await,
            path(&["a", "b"])
        );
        let late = ["cycle", "x", "x", "x", "x", "x", "b"];
        assert_eq!(search(&["a"], &late).await, path(&["a", "b", "d", "cycle"]));

        // With no path, the search covers the whole closure, through cycles, and fails if any of
        // it does, but not if there are no ends.
        assert_eq!(search(&["leaf"], &["a"]).await, path(&[]));
        assert_eq!(
            search(&["d"], &["a"]).await,
            failed("cannot resolve `broken`")
        );
        assert_eq!(search(&["error"], &[]).await, path(&[]));
        // A path succeeds without resolving any more of the closure, here the end's dependencies,
        // or reading the rest of either argument, and so without their errors.
        assert_eq!(
            search(&["a"], &["broken"]).await,
            path(&["a", "c", "e", "broken"])
        );
        assert_eq!(search(&["a", "error"], &["a"]).await, path(&["a"]));
        assert_eq!(search(&["a"], &["a", "error"]).await, path(&["a"]));
        assert_eq!(search(&["error", "a"], &["a"]).await, failed("error"));
        assert_eq!(search(&["a"], &["error", "a"]).await, failed("error"));

        // Which argument is quicker doesn't change the result.
        for delays in [(0, 3), (3, 0)] {
            assert_eq!(
                search_with(&["a"], &late, delays).await,
                path(&["a", "b", "d", "cycle"])
            );
            assert_eq!(
                search_with(&["a", "error"], &["a"], delays).await,
                path(&["a"])
            );
            assert_eq!(
                search_with(&["a"], &["error", "a"], delays).await,
                failed("error")
            );
        }
    }

    #[test]
    fn long_paths_drop_without_deep_recursion() {
        let extend = |previous, target| Some(Arc::new(PathStep { target, previous }));
        // Two paths that share their first 100,000 steps.
        let mut shared = None;
        for target in 0..100_000 {
            shared = extend(shared, target);
        }
        let kept = extend(shared.clone(), -1);
        let mut dropped = shared;
        for target in 100_000..200_000 {
            dropped = extend(dropped, target);
        }
        // Dropping a path recursively would overflow this stack.
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || drop(dropped))
            .unwrap()
            .join()
            .unwrap();

        // Steps that another path shares stay.
        let mut targets = Vec::new();
        let mut at = kept.as_deref();
        while let Some(step) = at {
            targets.push(step.target);
            at = step.previous.as_deref();
        }
        assert!(
            targets
                .into_iter()
                .eq([-1].into_iter().chain((0..100_000).rev()))
        );
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || drop(kept))
            .unwrap()
            .join()
            .unwrap();
    }

    #[tokio::test]
    async fn breadth_first_finds_each_target_at_its_minimum_depth() {
        let edges = HashMap::from([
            ("a", vec!["b", "c"]),
            ("c", vec!["b", "d"]),
            ("x", vec!["a"]),
        ]);
        let traverse = |roots: &[&'static str], max_depth| {
            let edges = edges.clone();
            breadth_first(
                stream::iter(roots.iter().map(|root| Ok(*root)).collect::<Vec<_>>()).boxed(),
                max_depth,
                |name: &&'static str| *name,
                move |name| {
                    let dependencies = edges.get(name).cloned().unwrap_or_default();
                    async move { Ok(dependencies) }.boxed()
                },
            )
            .map(|result| result.unwrap())
            .collect::<Vec<_>>()
        };
        // `b` is found through `a` before `c`, although `c` also depends on it.
        assert_eq!(traverse(&["a"], None).await, ["a", "b", "c", "d"]);
        assert_eq!(traverse(&["a"], Some(0)).await, ["a"]);
        // Depth counts from the nearest root, including a root found earlier as a dependency.
        assert_eq!(
            traverse(&["x", "c"], Some(1)).await,
            ["x", "c", "a", "b", "d"]
        );
        assert_eq!(traverse(&["x", "a"], Some(1)).await, ["x", "a", "b", "c"]);
    }
}
