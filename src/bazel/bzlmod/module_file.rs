//! `MODULE.bazel` files: what a module declares.
//!
//! See <https://bazel.build/rules/lib/globals/module>.

use super::{DepSpec, ModuleKey, RepoSpec, Version};
use crate::bazel::label::{Label, MAIN_REPO_ROOT, parse_label};
use crate::bazel::package::{BoxFileStore, File, FileStore};
use crate::starlark::globals::module::{MODULE_GLOBALS, ModuleContext};
use anyhow::Context;
use indexmap::IndexMap;
use starlark::environment::Module as StarlarkModule;
use starlark::eval::Evaluator;
use starlark::syntax::ast::{Argument, AstExpr, AstLiteral, AstStmt, Expr, Stmt};
use starlark::syntax::{AstModule, Dialect};
use std::collections::{HashMap, VecDeque};
use tokio::io::AsyncReadExt;

/// What a `MODULE.bazel` file declares, with the files that it includes.
#[derive(Clone, Debug)]
pub struct ModuleFile {
    /// The module's name, which is empty if the file doesn't call `module()`.
    pub name: String,
    pub version: Version,
    /// The name that the module's repository has within the module.
    pub repo_name: String,
    /// The versions of Bazel that the module works with, such as `>=7.0.0`.
    pub bazel_compatibility: Vec<String>,
    /// The modules that the module depends on, in the order it declares them, by the name that
    /// each one's repository has within the module.
    pub deps: IndexMap<String, DepSpec>,
    /// The dependencies with `repo_name = None`. They only set the least version of a module
    /// that something else depends on.
    pub nodep_deps: Vec<DepSpec>,
    /// The patterns of the toolchains that the module registers, in order.
    #[allow(dead_code)] // for now
    pub toolchains: Vec<String>,
    /// The patterns of the execution platforms that the module registers, in order.
    #[allow(dead_code)] // for now
    pub execution_platforms: Vec<String>,
    pub extension_usages: Vec<ExtensionUsage>,
    /// Labels of Starlark flags, by the native flags that name them.
    #[allow(dead_code)] // for now
    pub flag_aliases: IndexMap<String, Label<'static>>,
    /// The overrides by the name of the module they override. Only the root module's are in
    /// effect.
    pub overrides: IndexMap<String, Override>,
    /// What Bazel warns about the file.
    pub warnings: Vec<String>,
}

/// How a module uses a module extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionUsage {
    /// The `.bzl` file that defines the extension. The module names its repository by a name
    /// that the repository has within the module, or by its canonical name. For a repository
    /// rule, the file is [`Self::INNATE_BZL_FILE`].
    pub bzl_file: Label<'static>,
    /// The name of the extension. For a repository rule, it is the label of the rule's `.bzl`
    /// file as the module wrote it, a space, and the name of the rule.
    pub extension_name: String,
    pub tags: Vec<Tag>,
    /// The names of the repositories that the extension generates, by the names they have
    /// within the module.
    pub imports: IndexMap<String, String>,
    /// The overrides by the name that the extension gives the repository they override.
    pub repo_overrides: IndexMap<String, RepoOverride>,
    /// Where the module first uses the extension.
    pub location: String,
}

impl ExtensionUsage {
    /// The label, as a module would write it, of the `.bzl` file of the extension that stands
    /// for a repository rule that the module uses with `use_repo_rule()`: like Bazel, the
    /// module's own `MODULE.bazel` file.
    pub const INNATE_BZL_FILE: &'static str = "//:MODULE.bazel";
}

/// A call of a tag of a module extension, or of a repository rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    /// The name of the tag, which is `repo` for a repository rule.
    pub name: String,
    pub attributes: Vec<(String, super::AttrValue)>,
    pub dev_dependency: bool,
    pub location: String,
}

/// `override_repo()` or `inject_repo()`: a repository that takes the place of one that an
/// extension generates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoOverride {
    /// The name that the replacement has within the module.
    pub overriding_repo_name: String,
    /// The extension must generate the repository that is replaced, as with `override_repo()`.
    pub must_exist: bool,
    pub location: String,
}

/// How the root module changes where a module comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Override {
    /// The module comes from a registry, at this version unless it is empty.
    SingleVersion {
        version: Version,
        /// The registry to use instead of the usual ones, unless it is empty.
        registry: String,
        patches: Vec<String>,
        patch_cmds: Vec<String>,
        patch_strip: i32,
    },
    /// The dependency graph may have each of these versions of the module.
    MultipleVersion {
        versions: Vec<Version>,
        registry: String,
    },
    /// The module comes from this repository, not from a registry.
    NonRegistry(RepoSpec),
}

impl Override {
    /// The registry that the override says the module comes from.
    pub fn registry(&self) -> Option<&str> {
        match self {
            Self::SingleVersion { registry, .. } | Self::MultipleVersion { registry, .. } => {
                Some(registry.as_str()).filter(|registry| !registry.is_empty())
            }
            Self::NonRegistry(_) => None,
        }
    }
}

/// Checks the name of a module.
pub(crate) fn validate_module_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    let valid = bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes
            .last()
            .is_some_and(|last| last.is_ascii_lowercase() || last.is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(byte)
        });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid module name '{name}': valid names must 1) only contain lowercase letters \
             (a-z), digits (0-9), dots (.), hyphens (-), and underscores (_); 2) begin with a \
             lowercase letter; 3) end with a lowercase letter or digit."
        ))
    }
}

/// Checks a name that a module gives a repository.
pub(crate) fn validate_user_repo_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    let valid = bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(byte));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid user-provided repo name '{name}': valid names may contain only A-Z, a-z, \
             0-9, '-', '_', '.', and must start with a letter or a number"
        ))
    }
}

/// A `MODULE.bazel` file to evaluate.
pub(crate) struct ModuleFileSource<'a> {
    /// What messages call the file: its path, or its URL.
    pub display_name: &'a str,
    pub content: String,
    /// The files of the module's repository, from which the file includes others. A module from
    /// a registry has none, as it may not include files.
    pub files: Option<&'a BoxFileStore<'static>>,
}

/// The syntax of `MODULE.bazel` files. The parser accepts what Bazel rejects with messages of
/// its own, which [`check_syntax`] gives.
const DIALECT: Dialect = Dialect {
    enable_top_level_stmt: true,
    ..Dialect::Standard
};

/// An `include()` directive.
struct Include {
    label: String,
    dev_dependency: bool,
    location: String,
}

fn location(ast: &AstModule, span: starlark::codemap::Span) -> String {
    let span = ast.file_span(span).resolve();
    format!(
        "{}:{}:{}",
        span.file,
        span.span.begin.line + 1,
        span.span.begin.column + 1
    )
}

const INCLUDE_FORM: &str = "the `include` directive MUST be called with one positional string \
                            literal argument and, optionally, `dev_dependency` as a boolean \
                            literal";

/// The `include()` directive that a top-level statement is, if it is one.
fn include_directive(ast: &AstModule, statement: &AstStmt) -> Result<Option<Include>, String> {
    let Stmt::Expression(expression) = &statement.node else {
        return Ok(None);
    };
    let Expr::Call(function, arguments) = &expression.node else {
        return Ok(None);
    };
    if !matches!(&function.node, Expr::Identifier(name) if name.node.ident == "include") {
        return Ok(None);
    }
    let malformed = || format!("{}: {INCLUDE_FORM}", location(ast, expression.span));
    let mut arguments = arguments.args.iter();
    let label = match arguments.next().map(|argument| &argument.node) {
        Some(Argument::Positional(label)) => match &label.node {
            Expr::Literal(AstLiteral::String(label)) => label.node.clone(),
            _ => return Err(malformed()),
        },
        _ => return Err(malformed()),
    };
    let dev_dependency = match arguments.next().map(|argument| &argument.node) {
        None => false,
        Some(Argument::Named(name, value)) if name.node == "dev_dependency" => match &value.node {
            Expr::Identifier(value) if value.node.ident == "True" => true,
            Expr::Identifier(value) if value.node.ident == "False" => false,
            _ => return Err(malformed()),
        },
        Some(_) => return Err(malformed()),
    };
    if arguments.next().is_some() {
        return Err(malformed());
    }
    Ok(Some(Include {
        label,
        dev_dependency,
        location: location(ast, expression.span),
    }))
}

/// Rejects the statements that `MODULE.bazel` files may not have, in `statement` and the
/// statements within it.
fn check_statement(ast: &AstModule, statement: &AstStmt) -> Result<(), String> {
    let message = match &statement.node {
        Stmt::Load(_) => Some("`load` statements may not be used in MODULE.bazel files"),
        Stmt::Def(_) => Some("functions may not be defined in MODULE.bazel files."),
        Stmt::For(_) => Some(
            "`for` statements are not allowed in MODULE.bazel files. You may inline the loop or \
             as a last resort use a list comprehension.",
        ),
        Stmt::If(..) | Stmt::IfElse(..) => Some(
            "`if` statements are not allowed in MODULE.bazel files. You may use an `if` \
             expression for simple cases.",
        ),
        _ => None,
    };
    if let Some(message) = message {
        return Err(format!("{}: {message}", location(ast, statement.span)));
    }
    let mut result = Ok(());
    statement.node.visit_stmt(|child| {
        if result.is_ok() {
            result = check_statement(ast, child);
        }
    });
    result
}

/// Rejects the expressions that `MODULE.bazel` files may not have, in `expression` and the
/// expressions within it.
fn check_expression(ast: &AstModule, expression: &AstExpr) -> Result<(), String> {
    let fail = |message: &str| Err(format!("{}: {message}", location(ast, expression.span)));
    match &expression.node {
        Expr::Lambda(_) => return fail("functions may not be defined in MODULE.bazel files."),
        Expr::Identifier(name) if name.node.ident == "include" => {
            return fail("the `include` directive MUST be called directly at the top-level");
        }
        Expr::Call(_, arguments) => {
            for argument in &arguments.args {
                match &argument.node {
                    Argument::Args(_) => {
                        return fail(
                            "*args arguments are not allowed in MODULE.bazel files. Pass the \
                             arguments in explicitly.",
                        );
                    }
                    Argument::KwArgs(value) if !matches!(value.node, Expr::Dict(_)) => {
                        return fail(
                            "**kwargs arguments must be a literal dict in MODULE.bazel files.",
                        );
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let mut result = Ok(());
    expression.node.visit_expr(|child| {
        if result.is_ok() {
            result = check_expression(ast, child);
        }
    });
    result
}

/// Checks that `ast` is a `MODULE.bazel` file as Bazel accepts them, and returns the files that
/// it includes.
fn check_syntax(ast: &AstModule) -> Result<Vec<Include>, String> {
    let statements = match &ast.statement().node {
        Stmt::Statements(statements) => statements.iter().collect(),
        _ => vec![ast.statement()],
    };
    let mut includes = Vec::new();
    for statement in statements {
        if let Some(include) = include_directive(ast, statement)? {
            includes.push(include);
            continue;
        }
        check_statement(ast, statement)?;
        let mut result = Ok(());
        statement.node.visit_expr(|expression| {
            if result.is_ok() {
                result = check_expression(ast, expression);
            }
        });
        result?;
    }
    Ok(includes)
}

fn parse(display_name: &str, content: String) -> anyhow::Result<(AstModule, Vec<Include>)> {
    let ast = AstModule::parse(display_name, content, &DIALECT).map_err(|err| err.into_anyhow())?;
    let includes = check_syntax(&ast).map_err(anyhow::Error::msg)?;
    Ok((ast, includes))
}

/// The path, within the module's repository, of the file that `include()` names.
fn include_path(include: &Include) -> anyhow::Result<String> {
    let bad = |reason: &str| {
        anyhow::anyhow!(
            "bad include label '{}' at {}: {reason}",
            include.label,
            include.location
        )
    };
    if !include.label.starts_with("//") {
        return Err(bad(
            "include() must be called with repo-relative labels (starting with double slashes)",
        ));
    }
    let label =
        parse_label(&include.label, &MAIN_REPO_ROOT).map_err(|err| bad(&err.to_string()))?;
    let name = label.name();
    let file_name = name.rsplit('/').next().unwrap_or(name);
    if !file_name.ends_with(".MODULE.bazel") {
        return Err(bad(
            "the file to be included must have a name ending in '.MODULE.bazel'",
        ));
    }
    if file_name.starts_with('.') {
        return Err(bad(
            "the name of the file to be included must not start with '.'",
        ));
    }
    Ok(crate::starlark::eval::repository_path(
        label.package(),
        name,
    ))
}

async fn read(files: &BoxFileStore<'static>, path: &str) -> std::io::Result<String> {
    let file = files.read_file(path).await?;
    let mut content = String::new();
    (*file).open().await?.read_to_string(&mut content).await?;
    Ok(content)
}

/// Parses the files that `includes` name and the files that those include, each one once.
async fn load_includes(
    source: &ModuleFileSource<'_>,
    includes: Vec<Include>,
    ignore_dev_deps: bool,
) -> anyhow::Result<HashMap<String, AstModule>> {
    let mut loaded = HashMap::new();
    let mut pending = VecDeque::from(includes);
    while let Some(include) = pending.pop_front() {
        if (ignore_dev_deps && include.dev_dependency) || loaded.contains_key(&include.label) {
            continue;
        }
        let Some(files) = source.files else {
            anyhow::bail!(
                "include() directive found at {}, but it can only be used in the root module or \
                 in modules with non-registry overrides",
                include.location
            );
        };
        let path = include_path(&include)?;
        let content = read(files, &path).await.map_err(|err| {
            anyhow::anyhow!(
                "error reading '{}' included at {}: {err}",
                include.label,
                include.location
            )
        })?;
        let display_name = files
            .local_path(&path)
            .map_or_else(|| path.clone(), |path| path.display().to_string());
        let (ast, nested) = parse(&display_name, content)?;
        pending.extend(nested);
        loaded.insert(include.label, ast);
    }
    Ok(loaded)
}

/// Evaluates the `MODULE.bazel` file of the module `key`, which is [`ModuleKey::ROOT`] for the
/// root module.
///
/// With `ignore_dev_deps`, the file's dev dependencies and its overrides have no effect. Bazel
/// ignores them in every module but the root module.
pub(crate) async fn eval_module_file(
    key: &ModuleKey,
    source: ModuleFileSource<'_>,
    ignore_dev_deps: bool,
) -> anyhow::Result<ModuleFile> {
    let syntax_error = || format!("syntax error in MODULE.bazel file for {key}");
    let (ast, includes) =
        parse(source.display_name, source.content.clone()).with_context(syntax_error)?;
    let includes = load_includes(&source, includes, ignore_dev_deps)
        .await
        .with_context(syntax_error)?;

    // Like Bazel, only a module that isn't from a registry may print.
    let context = ModuleContext::new(
        key.clone(),
        ignore_dev_deps,
        source.files.is_some(),
        includes,
    );
    StarlarkModule::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.extra = Some(&context);
        eval.set_print_handler(context.print_handler());
        eval.eval_module(ast, &MODULE_GLOBALS).map(|_| ())
    })
    .map_err(|err| err.into_anyhow())
    .and_then(|()| context.finish())
    .with_context(|| format!("error executing MODULE.bazel file for {key}"))
}

/// Evaluates the `MODULE.bazel` file of `bazel_tools`, the module that Bazel has built in, which
/// is among `files`, the files of `@bazel_tools`.
///
/// Like Bazel, it is evaluated as the file of a module that isn't from a registry, which may
/// include files and print, but has no dev dependencies.
pub(crate) async fn eval_bazel_tools_module_file(
    files: &BoxFileStore<'static>,
) -> anyhow::Result<ModuleFile> {
    let key = ModuleKey::bazel_tools();
    let display_name = "@bazel_tools//:MODULE.bazel";
    let content = read(files, "MODULE.bazel")
        .await
        .map_err(|error| anyhow::anyhow!("error reading {display_name}: {error}"))?;
    let source = ModuleFileSource {
        display_name,
        content,
        files: Some(files),
    };
    eval_module_file(&key, source, true).await
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::bazel::package::{DynFileStore, TypeErasingFileStore};
    use crate::bazel::repo::InMemoryFileStore;

    pub(crate) fn file_store<'a>(
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> BoxFileStore<'static> {
        let files = files
            .into_iter()
            .map(|(path, content)| (path.to_owned(), content.as_bytes().to_vec()))
            .collect();
        std::sync::Arc::from(DynFileStore::new_box(Box::new(TypeErasingFileStore(
            InMemoryFileStore::new(files),
        ))))
    }

    /// Evaluates `content` as the `MODULE.bazel` file of the root module.
    pub(crate) async fn eval_root(content: &str) -> anyhow::Result<ModuleFile> {
        eval_with_files(&ModuleKey::ROOT, content, [], false).await
    }

    pub(crate) async fn eval_with_files<'a>(
        key: &ModuleKey,
        content: &str,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
        ignore_dev_deps: bool,
    ) -> anyhow::Result<ModuleFile> {
        let files = file_store(files);
        let source = ModuleFileSource {
            display_name: "/ws/MODULE.bazel",
            content: content.to_owned(),
            files: Some(&files),
        };
        eval_module_file(key, source, ignore_dev_deps).await
    }

    /// A `bazel_tools`, the module that Bazel has built in, whose `MODULE.bazel` file declares
    /// the module and then has `content`.
    pub(crate) async fn bazel_tools(content: &str) -> std::sync::Arc<ModuleFile> {
        let content = format!("module(name = 'bazel_tools')\n{content}");
        let files = file_store([("MODULE.bazel", content.as_str())]);
        std::sync::Arc::new(eval_bazel_tools_module_file(&files).await.unwrap())
    }

    /// Evaluates `content` as the `MODULE.bazel` file that a registry has for `key`.
    pub(crate) async fn eval_registry(
        key: &ModuleKey,
        content: &str,
    ) -> anyhow::Result<ModuleFile> {
        let source = ModuleFileSource {
            display_name: "https://registry.example/MODULE.bazel",
            content: content.to_owned(),
            files: None,
        };
        eval_module_file(key, source, true).await
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::bazel::bzlmod::AttrValue;
    use crate::bazel::label::{ApparentRepo, CanonicalRepo, Repo};

    fn version(version: &str) -> Version {
        Version::parse(version).unwrap()
    }

    fn dep(name: &str, version_text: &str) -> DepSpec {
        DepSpec {
            name: name.to_owned(),
            version: version(version_text),
        }
    }

    async fn error(content: &str) -> String {
        format!("{:#}", eval_root(content).await.unwrap_err())
    }

    /// The extensions that the module uses: the label of each one's `.bzl` file, and its name.
    fn extensions(module: &ModuleFile) -> Vec<(String, &str)> {
        module
            .extension_usages
            .iter()
            .map(|usage| (usage.bzl_file.to_string(), usage.extension_name.as_str()))
            .collect()
    }

    fn deps(module: &ModuleFile) -> Vec<(&str, String)> {
        module
            .deps
            .iter()
            .map(|(repo, dep)| (repo.as_str(), format!("{}@{}", dep.name, dep.version)))
            .collect()
    }

    #[tokio::test]
    async fn declares_module_and_dependencies() {
        let module = eval_root(
            r#"
module(name = "root", version = "1.2.3", bazel_compatibility = [">=7.0.0", "-8.0.0"])
bazel_dep(name = "rules_cc", version = "0.2.17")
bazel_dep(name = "protobuf", version = "33.4", repo_name = "com_google_protobuf")
bazel_dep(name = "abseil-cpp", version = "20250814.1", repo_name = None)
bazel_dep(name = "local")
register_toolchains("//:toolchain", "@rules_cc//cc:all")
register_execution_platforms("//:platform")
flag_alias(name = "copt", starlark_flag = "//flags:copt")
"#,
        )
        .await
        .unwrap();
        assert_eq!(module.name, "root");
        assert_eq!(module.version, version("1.2.3"));
        assert_eq!(module.repo_name, "root");
        assert_eq!(module.bazel_compatibility, [">=7.0.0", "-8.0.0"]);
        assert_eq!(
            deps(&module),
            [
                ("rules_cc", "rules_cc@0.2.17".to_owned()),
                ("com_google_protobuf", "protobuf@33.4".to_owned()),
                ("local", "local@".to_owned()),
                // Every module depends on `bazel_tools`, which has no version.
                ("bazel_tools", "bazel_tools@".to_owned()),
            ]
        );
        assert_eq!(module.nodep_deps, [dep("abseil-cpp", "20250814.1")]);
        assert_eq!(module.toolchains, ["//:toolchain", "@rules_cc//cc:all"]);
        assert_eq!(module.execution_platforms, ["//:platform"]);
        assert_eq!(module.flag_aliases["copt"].to_string(), "@root//flags:copt");
        assert!(module.overrides.is_empty());
        assert!(module.warnings.is_empty());
    }

    #[tokio::test]
    async fn module_is_optional_and_bazel_tools_depends_on_nothing_implicit() {
        let module = eval_root("").await.unwrap();
        assert_eq!(module.name, "");
        assert_eq!(module.version, Version::EMPTY);
        assert_eq!(module.repo_name, "");
        assert_eq!(deps(&module).len(), 1);

        let tools = bazel_tools("bazel_dep(name = 'a', version = '1')").await;
        assert_eq!(tools.name, "bazel_tools");
        assert_eq!(tools.version, Version::EMPTY);
        assert_eq!(deps(&tools), [("a", "a@1".to_owned())]);
    }

    #[tokio::test]
    async fn bazel_tools_is_a_module_that_is_not_from_a_registry() {
        // It may include files, but has no dev dependencies.
        let files = file_store([
            (
                "MODULE.bazel",
                "module(name = 'bazel_tools')\ninclude('//:more.MODULE.bazel')\n\
                 bazel_dep(name = 'dev', version = '1', dev_dependency = True)",
            ),
            ("more.MODULE.bazel", "bazel_dep(name = 'a', version = '1')"),
        ]);
        let tools = eval_bazel_tools_module_file(&files).await.unwrap();
        assert_eq!(deps(&tools), [("a", "a@1".to_owned())]);

        let error = eval_bazel_tools_module_file(&file_store([]))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("error reading @bazel_tools//:MODULE.bazel: "),
            "{error}"
        );
        let files = file_store([("MODULE.bazel", "fail('boom')")]);
        let error = eval_bazel_tools_module_file(&files).await.unwrap_err();
        assert!(
            format!("{error:#}").starts_with("error executing MODULE.bazel file for bazel_tools@_"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn module_must_come_first_and_once() {
        assert!(
            error("module(name = 'a')\nmodule(name = 'b')")
                .await
                .contains("the module() directive can only be called once")
        );
        assert!(
            error("bazel_dep(name = 'a', version = '1')\nmodule(name = 'b')")
                .await
                .contains("if module() is called, it must be called before any other functions")
        );
        // Statements that aren't directives may come first.
        eval_root("X = 1\nprint(X)\nmodule(name = 'a')")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn validates_names_and_versions() {
        for (content, message) in [
            ("module(name = 'Bad')", "invalid module name 'Bad'"),
            ("module(name = 'a-')", "invalid module name 'a-'"),
            (
                "module(name = 'a', repo_name = '+a')",
                "invalid user-provided repo name '+a'",
            ),
            (
                "module(name = 'a', version = '1_0')",
                "Invalid version in module(): bad version",
            ),
            (
                "module(bazel_compatibility = ['7.0.0'])",
                "invalid version argument '7.0.0'",
            ),
            (
                "module(bazel_compatibility = ['>=7.0'])",
                "invalid version argument '>=7.0'",
            ),
            (
                "bazel_dep(name = 'a', version = '1..0')",
                "Invalid version in bazel_dep()",
            ),
            (
                "bazel_dep(name = '1a', version = '1')",
                "invalid module name '1a'",
            ),
            (
                "bazel_dep(name = 'a', repo_name = 'a/b')",
                "invalid user-provided repo name 'a/b'",
            ),
            (
                "register_toolchains(':all')",
                "Expected absolute target patterns",
            ),
            (
                "use_extension('//:e.bzl', 'not an identifier')",
                "extension name is not a valid identifier",
            ),
            (
                "use_extension('//:e.bzl', 'e', isolate = True)",
                "parameter 'isolate' is experimental",
            ),
            (
                "multiple_version_override(module_name = 'a', versions = ['1'])",
                "must specify at least 2 versions",
            ),
        ] {
            let error = error(content).await;
            assert!(error.contains(message), "{content}: {error}");
            assert!(
                error.starts_with("error executing MODULE.bazel file for <root>"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn repo_names_must_be_distinct() {
        let error = error(
            "module(name = 'root')\nbazel_dep(name = 'a', version = '1', repo_name = 'root')",
        )
        .await;
        assert!(
            error.contains(
                "The repo name 'root' cannot be defined by a bazel_dep at /ws/MODULE.bazel:2:1 \
                 as it is already defined as the current module name at /ws/MODULE.bazel:1:1"
            ),
            "{error}"
        );

        let error = self::error(
            "bazel_dep(name = 'a', version = '1')\nbazel_dep(name = 'b', version = '1', repo_name = 'a')",
        )
        .await;
        assert!(
            error.contains("as it is already defined by a bazel_dep at"),
            "{error}"
        );

        let error = self::error("bazel_dep(name = 'bazel_tools', version = '1')").await;
        assert!(
            error.contains(
                "'bazel_tools' is a built-in dependency and cannot be used by any 'bazel_dep' or \
                 'use_repo' directive"
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn rejects_syntax_that_bazel_rejects() {
        for (content, message) in [
            ("load('//:a.bzl', 'a')", "`load` statements may not be used"),
            ("def f():\n  pass", "functions may not be defined"),
            ("f = lambda: 1", "functions may not be defined"),
            ("for x in []:\n  pass", "`for` statements are not allowed"),
            ("if True:\n  pass", "`if` statements are not allowed"),
            ("print(*[1])", "*args arguments are not allowed"),
            (
                "X = {}\nprint(**X)",
                "**kwargs arguments must be a literal dict",
            ),
            (
                "include('//:a.MODULE.bazel', True)",
                "MUST be called with one positional string",
            ),
            (
                "include('//:a' + '.MODULE.bazel')",
                "MUST be called with one positional string",
            ),
            (
                "X = [include('//:a.MODULE.bazel')]",
                "MUST be called directly at the top-level",
            ),
            ("X = include", "MUST be called directly at the top-level"),
        ] {
            let error = error(content).await;
            assert!(error.contains(message), "{content}: {error}");
            assert!(
                error.starts_with("syntax error in MODULE.bazel file for <root>"),
                "{error}"
            );
        }

        // Comprehensions, conditional expressions and literal keyword dicts are fine.
        let module = eval_root(
            r#"
[bazel_dep(name = name, version = "1" if name == "a" else "2") for name in ["a", "b"]]
bazel_dep(**{"name": "c", "version": "3"})
"#,
        )
        .await
        .unwrap();
        assert_eq!(
            deps(&module)[..3],
            [
                ("a", "a@1".to_owned()),
                ("b", "b@2".to_owned()),
                ("c", "c@3".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn dev_dependencies_are_for_the_root_module_alone() {
        let content = r#"
module(name = "m", version = "1")
bazel_dep(name = "normal", version = "1")
bazel_dep(name = "dev", version = "1", dev_dependency = True)
bazel_dep(name = "nodep", version = "1", dev_dependency = True, repo_name = None)
register_toolchains("//:dev", dev_dependency = True)
register_execution_platforms("//:dev", dev_dependency = True)
ext = use_extension("//:ext.bzl", "ext", dev_dependency = True)
ext.tag(a = 1)
use_repo(ext, "dev_repo")
rule = use_repo_rule("//:rule.bzl", "rule")
rule(name = "dev_rule_repo", dev_dependency = True)
single_version_override(module_name = "normal", version = "2")
"#;
        let root = eval_root(content).await.unwrap();
        assert_eq!(
            root.deps.keys().collect::<Vec<_>>(),
            ["normal", "dev", "bazel_tools"]
        );
        assert_eq!(root.nodep_deps.len(), 1);
        assert_eq!(root.toolchains, ["//:dev"]);
        assert_eq!(root.execution_platforms, ["//:dev"]);
        assert_eq!(root.extension_usages.len(), 2);
        assert_eq!(root.overrides.len(), 1);

        // Bazel ignores dev dependencies and overrides in every module but the root, and in the
        // root module with --ignore_dev_dependency.
        let key = ModuleKey::new("m", version("1"));
        for module in [
            eval_with_files(&ModuleKey::ROOT, content, [], true)
                .await
                .unwrap(),
            eval_registry(&key, content).await.unwrap(),
        ] {
            assert_eq!(
                module.deps.keys().collect::<Vec<_>>(),
                ["normal", "bazel_tools"]
            );
            assert!(module.nodep_deps.is_empty());
            assert!(module.toolchains.is_empty());
            assert!(module.execution_platforms.is_empty());
            assert!(module.extension_usages.is_empty());
            assert!(module.overrides.is_empty());
        }

        // An ignored dependency still takes its name.
        let error = format!(
            "{:#}",
            eval_registry(
                &key,
                "bazel_dep(name = 'a', version = '1', dev_dependency = True)\n\
                 bazel_dep(name = 'b', version = '1', repo_name = 'a')",
            )
            .await
            .unwrap_err()
        );
        assert!(
            error.contains("The repo name 'a' cannot be defined"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn records_extension_usages() {
        let module = eval_root(
            r#"
module(name = "root", version = "1.0")
bazel_dep(name = "rules", version = "1")
ext = use_extension("@rules//pkg:ext.bzl", "ext")
ext.install(name = "a", urls = ["u1", "u2"], strip = 1, flags = {"k": True}, nothing = None)
use_repo(ext, "repo_a", local_b = "repo_b", named = "{name}_{version}")
same = use_extension("@rules//pkg:ext.bzl", "ext")
same.other()
use_repo(same, "repo_c")
own = use_extension("//:own.bzl", "own")
main = use_extension("@//:own.bzl", "own")
other = use_extension(":other.bzl", "own")
"#,
        )
        .await
        .unwrap();
        let usages = &module.extension_usages;
        assert_eq!(
            extensions(&module),
            [
                ("@rules//pkg:ext.bzl".to_owned(), "ext"),
                // The root module's own repository is the main repository.
                ("@root//:own.bzl".to_owned(), "own"),
                ("@root//:other.bzl".to_owned(), "own"),
            ]
        );
        let ext = &usages[0];
        assert_eq!(ext.location, "/ws/MODULE.bazel:4:7");
        assert_eq!(
            ext.tags
                .iter()
                .map(|tag| tag.name.as_str())
                .collect::<Vec<_>>(),
            ["install", "other"]
        );
        assert_eq!(
            ext.tags[0].attributes,
            [
                ("name".to_owned(), AttrValue::string("a")),
                ("urls".to_owned(), AttrValue::strings(["u1", "u2"])),
                ("strip".to_owned(), AttrValue::Int(1)),
                (
                    "flags".to_owned(),
                    AttrValue::Dict(vec![(AttrValue::string("k"), AttrValue::Bool(true))])
                ),
                ("nothing".to_owned(), AttrValue::None),
            ]
        );
        assert!(!ext.tags[0].dev_dependency);
        assert_eq!(
            ext.imports.iter().collect::<Vec<_>>(),
            [
                (&"repo_a".to_owned(), &"repo_a".to_owned()),
                (&"local_b".to_owned(), &"repo_b".to_owned()),
                (&"named".to_owned(), &"root_1.0".to_owned()),
                (&"repo_c".to_owned(), &"repo_c".to_owned()),
            ]
        );

        // In another module, `@//` is still the main repository.
        let key = ModuleKey::new("dep", version("1"));
        let dep = eval_registry(
            &key,
            "module(name = 'dep', version = '1', repo_name = 'me')\n\
             use_extension('//:a.bzl', 'a')\nuse_extension('@//:a.bzl', 'a')",
        )
        .await
        .unwrap();
        assert_eq!(
            extensions(&dep),
            [
                ("@me//:a.bzl".to_owned(), "a"),
                ("@//:a.bzl".to_owned(), "a")
            ]
        );
    }

    #[tokio::test]
    async fn extension_labels_keep_their_repositories() {
        // A repository by its canonical name stays one: it isn't the repository that the module
        // may have by that name.
        let module = eval_root(
            r#"
module(name = "root")
bazel_dep(name = "rules", version = "1")
use_extension("@rules//:ext.bzl", "ext")
use_extension("@@rules+//:ext.bzl", "ext")
use_extension("@@rules//:ext.bzl", "ext")
flag_alias(name = "copt", starlark_flag = "@@rules+//flags:copt")
"#,
        )
        .await
        .unwrap();
        assert_eq!(
            extensions(&module),
            [
                ("@rules//:ext.bzl".to_owned(), "ext"),
                ("@@rules+//:ext.bzl".to_owned(), "ext"),
                ("@@rules//:ext.bzl".to_owned(), "ext"),
            ]
        );
        let repos = module
            .extension_usages
            .iter()
            .map(|usage| usage.bzl_file.repo().clone())
            .collect::<Vec<_>>();
        assert_eq!(
            repos,
            [
                Repo::Apparent(ApparentRepo::new("rules")),
                Repo::Canonical(CanonicalRepo::new("rules+")),
                Repo::Canonical(CanonicalRepo::new("rules")),
            ]
        );
        assert_eq!(
            module.flag_aliases["copt"].to_string(),
            "@@rules+//flags:copt"
        );

        // Every way that the root module writes the main repository is its own repository,
        // so that the usages are one.
        let module = eval_root(
            r#"
module(name = "root", repo_name = "me")
a = use_extension("//pkg:ext.bzl", "ext")
b = use_extension("@//pkg:ext.bzl", "ext")
c = use_extension("@@//pkg:ext.bzl", "ext")
d = use_extension("@me//pkg:ext.bzl", "ext")
[proxy.tag() for proxy in [a, b, c, d]]
"#,
        )
        .await
        .unwrap();
        assert_eq!(
            extensions(&module),
            [("@me//pkg:ext.bzl".to_owned(), "ext")]
        );
        assert_eq!(module.extension_usages[0].tags.len(), 4);

        // Only the root module's own repository is the main repository.
        let key = ModuleKey::new("dep", version("1"));
        let dep = eval_registry(
            &key,
            "module(name = 'dep', version = '1')
use_extension('@@//:a.bzl', 'a')",
        )
        .await
        .unwrap();
        assert_eq!(extensions(&dep), [("@@//:a.bzl".to_owned(), "a")]);

        let error = error("use_extension('@rules//pkg/:ext.bzl', 'ext')").await;
        assert!(
            error.contains("invalid label \"@rules//pkg/:ext.bzl\""),
            "{error}"
        );
    }

    #[tokio::test]
    async fn use_repo_checks_its_arguments() {
        for (content, message) in [
            ("use_repo('ext', 'a')", "want 'module_extension_proxy'"),
            (
                "E = use_extension('//:e.bzl', 'e')\nuse_repo(E, 1)",
                "at index 0 of args, got element of type int, want string",
            ),
            (
                "E = use_extension('//:e.bzl', 'e')\nuse_repo(E, a = 1)",
                "want dict<string, string>",
            ),
            (
                "E = use_extension('//:e.bzl', 'e')\nuse_repo(E, 'a', b = 'a')",
                "The repo exported as 'a' by module extension 'e' is already imported at /ws/MODULE.bazel:2:1",
            ),
            (
                "E = use_extension('//:e.bzl', 'e')\nuse_repo(E, 'a')\nuse_repo(E, 'a')",
                "The repo name 'a' cannot be defined by a use_repo() call",
            ),
            (
                "E = use_extension('//:e.bzl', 'e')\nuse_repo(E, 'bazel_tools')",
                "'bazel_tools' is a built-in dependency",
            ),
            (
                "E = use_extension('//:e.bzl', 'e')\nE.tag(1)",
                "accepts only keyword arguments",
            ),
            (
                "E = use_extension('//:e.bzl', 'e')\nE.tag(a = 1.5)",
                "unsupported attribute value of type 'float'",
            ),
        ] {
            let error = error(content).await;
            assert!(error.contains(message), "{content}: {error}");
        }
    }

    #[tokio::test]
    async fn records_repo_rules_as_innate_extensions() {
        let module = eval_root(
            r#"
http_archive = use_repo_rule("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
http_archive(name = "a", urls = ["https://example.com/a.zip"])
http_archive(name = "b", dev_dependency = True, sha256 = "00")
http_file = use_repo_rule("@bazel_tools//tools/build_defs/repo:http.bzl", "http_file")
unused = use_repo_rule("//:unused.bzl", "unused")
[http_file(name = "file_" + name) for name in ["x", "y"]]
"#,
        )
        .await
        .unwrap();
        let usages = &module.extension_usages;
        // Each rule is an extension in the module's own `MODULE.bazel` file. The root module
        // has no name here, so that its repository is the main one.
        assert_eq!(
            extensions(&module),
            [
                (
                    "@//:MODULE.bazel".to_owned(),
                    "@bazel_tools//tools/build_defs/repo:http.bzl http_archive"
                ),
                (
                    "@//:MODULE.bazel".to_owned(),
                    "@bazel_tools//tools/build_defs/repo:http.bzl http_file"
                ),
            ]
        );
        assert_eq!(usages[0].imports.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(
            usages[1].imports.keys().collect::<Vec<_>>(),
            ["file_x", "file_y"]
        );
        let tags = &usages[0].tags;
        assert!(tags.iter().all(|tag| tag.name == "repo"));
        assert_eq!(
            tags[0].attributes,
            [
                (
                    "urls".to_owned(),
                    AttrValue::strings(["https://example.com/a.zip"])
                ),
                ("name".to_owned(), AttrValue::string("a")),
            ]
        );
        assert!(!tags[0].dev_dependency && tags[1].dev_dependency);

        let error = error("R = use_repo_rule('//:r.bzl', 'r')\nR(urls = [])").await;
        assert!(
            error.contains("r() missing 1 required named argument: name"),
            "{error}"
        );
        let error =
            self::error("R = use_repo_rule('//:r.bzl', 'r')\nR(name = 'a')\nR(name = 'a')").await;
        assert!(
            error.contains("cannot be defined by a repo rule"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn records_overrides() {
        let module = eval_root(
            r#"
module(name = "root")
single_version_override(
    module_name = "a",
    version = "1.1",
    registry = "https://registry.example",
    patches = ["//:a.patch", "@root//patches:b.patch", "@//:c.patch"],
    patch_cmds = ["true"],
    patch_strip = 1,
)
multiple_version_override(module_name = "b", versions = ["1.0", "2.0"])
archive_override(module_name = "c", urls = ["https://example.com/c.zip"], integrity = "sha256-x")
git_override(module_name = "d", remote = "https://example.com/d.git", commit = "abc")
local_path_override(module_name = "e", path = "../e")
"#,
        )
        .await
        .unwrap();
        assert_eq!(
            module.overrides.keys().collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e"]
        );
        assert_eq!(
            module.overrides["a"],
            Override::SingleVersion {
                version: version("1.1"),
                registry: "https://registry.example".to_owned(),
                patches: vec![
                    "//:a.patch".to_owned(),
                    "@root//patches:b.patch".to_owned(),
                    "@//:c.patch".to_owned()
                ],
                patch_cmds: vec!["true".to_owned()],
                patch_strip: 1,
            }
        );
        assert_eq!(
            module.overrides["a"].registry(),
            Some("https://registry.example")
        );
        assert_eq!(
            module.overrides["b"],
            Override::MultipleVersion {
                versions: vec![version("1.0"), version("2.0")],
                registry: String::new(),
            }
        );
        assert_eq!(module.overrides["b"].registry(), None);
        let Override::NonRegistry(archive) = &module.overrides["c"] else {
            panic!("{:?}", module.overrides["c"]);
        };
        assert_eq!(
            archive.bzl_file,
            "@@bazel_tools//tools/build_defs/repo:http.bzl"
        );
        assert_eq!(archive.rule, "http_archive");
        assert_eq!(
            archive.attribute("urls"),
            Some(&AttrValue::strings(["https://example.com/c.zip"]))
        );
        let Override::NonRegistry(git) = &module.overrides["d"] else {
            panic!("{:?}", module.overrides["d"]);
        };
        assert_eq!(git.rule, "git_repository");
        let Override::NonRegistry(local) = &module.overrides["e"] else {
            panic!("{:?}", module.overrides["e"]);
        };
        assert_eq!(local.rule, "local_repository");
        assert_eq!(local.attribute("path"), Some(&AttrValue::string("../e")));

        for (content, message) in [
            (
                "local_path_override(module_name = 'a', path = 'a')\n\
                 single_version_override(module_name = 'a')",
                "multiple overrides for dep a found",
            ),
            (
                "single_version_override(module_name = 'a', patches = ['@other//:a.patch'])",
                "only patches in the main repository can be applied, not from '@other'",
            ),
            (
                "archive_override(module_name = 'a', patches = ['@other//:a.patch'])",
                "only patches in the main repository can be applied, not from '@other'",
            ),
            (
                "single_version_override(module_name = 'a', version = '1_')",
                "Invalid version in single_version_override()",
            ),
        ] {
            let error = error(content).await;
            assert!(error.contains(message), "{content}: {error}");
        }
    }

    #[tokio::test]
    async fn records_repo_overrides_of_extensions() {
        let module = eval_root(
            r#"
bazel_dep(name = "dep", version = "1")
ext = use_extension("@dep//:ext.bzl", "ext")
use_repo(ext, "generated")
override_repo(ext, "dep", generated = "dep")
inject_repo(ext, injected = "dep")
"#,
        )
        .await
        .unwrap();
        let overrides = &module.extension_usages[0].repo_overrides;
        assert_eq!(
            overrides.keys().collect::<Vec<_>>(),
            ["dep", "generated", "injected"]
        );
        assert!(overrides["generated"].must_exist);
        assert_eq!(overrides["generated"].overriding_repo_name, "dep");
        assert!(!overrides["injected"].must_exist);
        assert_eq!(overrides["injected"].location, "/ws/MODULE.bazel:6:1");

        for (content, message) in [
            (
                "E = use_extension('//:e.bzl', 'e')\noverride_repo(E, a = 'missing')",
                "is overridden with 'missing', but no repo is visible under this name",
            ),
            (
                "bazel_dep(name = 'd', version = '1')\nE = use_extension('//:e.bzl', 'e')\n\
                 override_repo(E, a = 'd')\ninject_repo(E, a = 'd')",
                "is already overridden with 'd' at /ws/MODULE.bazel:3:1",
            ),
            (
                "bazel_dep(name = 'd', version = '1')\nE = use_extension('//:e.bzl', 'e')\n\
                 use_repo(E, 'a')\ninject_repo(E, a = 'd')",
                "Cannot import repo 'a' that has been injected into module extension 'e'",
            ),
        ] {
            let error = error(content).await;
            assert!(error.contains(message), "{content}: {error}");
        }
    }

    /// A module with the dependencies `a` and `b`, the extension `ext` as `ext`, and `content`.
    async fn eval_with_extension(content: &str) -> anyhow::Result<ModuleFile> {
        let module = format!(
            "bazel_dep(name = 'a', version = '1')\nbazel_dep(name = 'b', version = '1')\n\
             ext = use_extension('@a//:ext.bzl', 'ext')\n{content}"
        );
        eval_root(&module).await
    }

    #[tokio::test]
    async fn a_repo_that_replaces_another_cannot_be_replaced() {
        // The messages are Bazel 9.3.3's for these files, but for where the calls are.
        for (content, message) in [
            // A chain: `x` is `y`, which is `b`.
            (
                "use_repo(ext, 'x', 'y')\noverride_repo(ext, x = 'y', y = 'b')",
                "The repo 'y' used as an override for 'x' in module extension 'ext' is itself \
                 overridden with 'b' at /ws/MODULE.bazel:5:1, which is not supported.",
            ),
            // A cycle. Bazel reports whichever of the two its hash map has first.
            (
                "use_repo(ext, 'x', 'y')\noverride_repo(ext, x = 'y', y = 'x')",
                "The repo 'y' used as an override for 'x' in module extension 'ext' is itself \
                 overridden with 'x' at /ws/MODULE.bazel:5:1, which is not supported.",
            ),
            (
                "use_repo(ext, 'x')\noverride_repo(ext, x = 'x')",
                "The repo 'x' used as an override for 'x' in module extension 'ext' is itself \
                 overridden with 'x' at /ws/MODULE.bazel:5:1, which is not supported.",
            ),
            // The replacement is of another extension, and is replaced after it is used.
            (
                "use_repo(ext, 'x')\next2 = use_extension('@b//:ext.bzl', 'ext')\n\
                 use_repo(ext2, 'y')\noverride_repo(ext, x = 'y')\noverride_repo(ext2, y = 'b')",
                "The repo 'y' used as an override for 'x' in module extension 'ext' is itself \
                 overridden with 'b' at /ws/MODULE.bazel:8:1, which is not supported.",
            ),
            // A repository that is injected is replaced too.
            (
                "use_repo(ext, 'y')\noverride_repo(ext, y = 'b')\ninject_repo(ext, z = 'y')",
                "The repo 'y' used as an override for 'z' in module extension 'ext' is itself \
                 overridden with 'b' at /ws/MODULE.bazel:5:1, which is not supported.",
            ),
            // The names are those that the module has for the repositories.
            (
                "use_repo(ext, local_x = 'x', local_y = 'y')\n\
                 override_repo(ext, x = 'local_y', y = 'b')",
                "The repo 'local_y' used as an override for 'x' in module extension 'ext' is \
                 itself overridden with 'b' at /ws/MODULE.bazel:5:1, which is not supported.",
            ),
        ] {
            let error = eval_with_extension(content).await.unwrap_err();
            let error = format!("{error:#}");
            assert!(error.ends_with(message), "{content}: {error}");
        }

        // Bazel accepts these, which have no repository that is both.
        for content in [
            "use_repo(ext, 'x', 'y')\noverride_repo(ext, x = 'b')",
            // A repository may replace several.
            "use_repo(ext, 'x', 'y')\noverride_repo(ext, x = 'b', y = 'b', q = 'a')",
            // `x` replaces a repository that the module doesn't import, and isn't replaced.
            "use_repo(ext, 'x')\noverride_repo(ext, unimported = 'x')",
            // The replacement is of another extension, and isn't replaced.
            "use_repo(ext, 'x')\next2 = use_extension('@b//:ext.bzl', 'ext')\n\
             use_repo(ext2, 'y')\noverride_repo(ext, x = 'y')",
            // The extension's `b` is replaced, which the module doesn't import. The module's
            // `b` is another repository, which may replace one.
            "use_repo(ext, 'x')\noverride_repo(ext, b = 'a', x = 'b')",
        ] {
            let result = eval_with_extension(content).await;
            result.unwrap_or_else(|error| panic!("{content}: {error:#}"));
        }
    }

    #[tokio::test]
    async fn includes_files_in_place() {
        let files = [
            (
                "first.MODULE.bazel",
                "bazel_dep(name = 'b', version = '1')\ninclude('//pkg:nested.MODULE.bazel')",
            ),
            (
                "pkg/nested.MODULE.bazel",
                "bazel_dep(name = 'c', version = '1')\nX = 2",
            ),
            ("dev.MODULE.bazel", "bazel_dep(name = 'dev', version = '1')"),
        ];
        let content = r#"
module(name = "root")
X = 1
bazel_dep(name = "a", version = "1")
include("//:first.MODULE.bazel")
include("//:dev.MODULE.bazel", dev_dependency = True)
bazel_dep(name = "d", version = str(X))
"#;
        let module = eval_with_files(&ModuleKey::ROOT, content, files, false)
            .await
            .unwrap();
        // Directives are in the order of the text, and a file has its own variables.
        assert_eq!(
            module.deps.keys().collect::<Vec<_>>(),
            ["a", "b", "c", "dev", "d", "bazel_tools"]
        );
        assert_eq!(module.deps["d"].version, version("1"));

        let module = eval_with_files(&ModuleKey::ROOT, content, files, true)
            .await
            .unwrap();
        assert_eq!(
            module.deps.keys().collect::<Vec<_>>(),
            ["a", "b", "c", "d", "bazel_tools"]
        );
    }

    #[tokio::test]
    async fn rejects_bad_includes() {
        let files = [
            ("a.MODULE.bazel", "include('//:b.MODULE.bazel')"),
            ("b.MODULE.bazel", "include('//:a.MODULE.bazel')"),
            ("module.MODULE.bazel", "module(name = 'late')"),
            ("syntax.MODULE.bazel", "def f():\n  pass"),
        ];
        for (content, message) in [
            (
                "include('a.MODULE.bazel')",
                "include() must be called with repo-relative labels (starting with double slashes)",
            ),
            (
                "include('@root//:a.MODULE.bazel')",
                "include() must be called with repo-relative labels",
            ),
            (
                "include('//:a.bzl')",
                "the file to be included must have a name ending in '.MODULE.bazel'",
            ),
            (
                "include('//:.MODULE.bazel')",
                "the name of the file to be included must not start with '.'",
            ),
            (
                "include('//:missing.MODULE.bazel')",
                "error reading '//:missing.MODULE.bazel' included at /ws/MODULE.bazel:1:1",
            ),
            (
                "include('//:a.MODULE.bazel')",
                "include() cycle detected: //:a.MODULE.bazel -> //:b.MODULE.bazel -> //:a.MODULE.bazel",
            ),
            (
                "include('//:module.MODULE.bazel')",
                "if module() is called, it must be called before any other functions",
            ),
            (
                "include('//:syntax.MODULE.bazel')",
                "functions may not be defined in MODULE.bazel files",
            ),
        ] {
            let error = eval_with_files(&ModuleKey::ROOT, content, files, false)
                .await
                .unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains(message), "{content}: {error}");
        }

        // A module from a registry may not include files, but for dev dependencies, which it
        // doesn't have.
        let key = ModuleKey::new("dep", version("1"));
        let error = eval_registry(&key, "module(name = 'dep')\ninclude('//:a.MODULE.bazel')")
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(
                "include() directive found at https://registry.example/MODULE.bazel:2:1, but it \
                 can only be used in the root module or in modules with non-registry overrides"
            ),
            "{error:#}"
        );
        eval_registry(&key, "include('//:a.MODULE.bazel', dev_dependency = True)")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn warns_about_attributes_without_effect() {
        let content = "module(name = 'a', compatibility_level = 1)\n\
                       bazel_dep(name = 'b', version = '1', max_compatibility_level = 2)";
        let root = eval_root(content).await.unwrap();
        assert_eq!(root.warnings.len(), 2);
        assert!(root.warnings[0].contains("'compatibility_level' in module() is a no-op"));
        assert!(root.warnings[1].contains("'max_compatibility_level' in bazel_dep() is a no-op"));

        let key = ModuleKey::new("a", Version::EMPTY);
        assert!(
            eval_registry(&key, content)
                .await
                .unwrap()
                .warnings
                .is_empty()
        );
    }

    #[test]
    fn module_and_repo_names() {
        for name in ["a", "rules_cc", "abseil-cpp", "a.b", "a1"] {
            assert!(validate_module_name(name).is_ok(), "{name}");
        }
        for name in ["", "A", "1a", "a_", "a-", "a/b", "é"] {
            assert!(validate_module_name(name).is_err(), "{name}");
        }
        for name in ["a", "A", "1a", "a_", "a-b.c"] {
            assert!(validate_user_repo_name(name).is_ok(), "{name}");
        }
        for name in ["", "_a", "+a", "a+b", "a/b", "@a"] {
            assert!(validate_user_repo_name(name).is_err(), "{name}");
        }
    }
}
