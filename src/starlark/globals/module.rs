//! The functions of `MODULE.bazel` and `REPO.bazel` files.
//!
//! See <https://bazel.build/rules/lib/globals/module>.

use crate::bazel::bzlmod::module_file::{
    ExtensionUsage, ModuleFile, Override, RepoOverride, Tag, validate_module_name,
    validate_user_repo_name,
};
use crate::bazel::bzlmod::repo_rules;
use crate::bazel::bzlmod::{AttrValue, BAZEL_TOOLS, DepSpec, ModuleKey, RepoSpec, Version};
use crate::bazel::label::{ApparentLabel, ApparentRepo, Label, Repo, parse_label};
use allocative::Allocative;
use derive_more::Display;
use indexmap::IndexMap;
use starlark::any::ProvidesStaticType;
use starlark::collections::SmallMap;
use starlark::environment::{Globals, GlobalsBuilder, LibraryExtension, Module as StarlarkModule};
use starlark::eval::{Arguments, Evaluator};
use starlark::syntax::AstModule;
use starlark::values::dict::DictRef;
use starlark::values::function::FUNCTION_TYPE;
use starlark::values::list::{ListRef, UnpackList};
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::tuple::{TupleRef, UnpackTuple};
use starlark::values::{
    Heap, NoSerialize, StarlarkValue, UnpackValue, Value, ValueLike, starlark_value,
};
use starlark::{PrintHandler, starlark_module, starlark_simple_value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::default::Default;
use std::fmt;
use std::sync::{LazyLock, Mutex, MutexGuard};

/// What `MODULE.bazel` files may call. Like Bazel, they have Starlark's own functions and the
/// directives, but nothing that Bazel adds for other files, such as `struct`.
pub(crate) static MODULE_GLOBALS: LazyLock<Globals> = LazyLock::new(|| {
    GlobalsBuilder::extended_by(&[LibraryExtension::Print])
        .with(module_bazel)
        .build()
});

fn error(message: impl fmt::Display) -> starlark::Error {
    starlark::Error::new_native(anyhow::anyhow!(message.to_string()))
}

/// Where the function being called was called from: the file, the line and the column of the
/// start of the call. Bazel gives the column of the call's opening parenthesis instead.
fn location(eval: &Evaluator) -> String {
    eval.call_stack_top_location().map_or_else(
        || "<unknown>".to_owned(),
        |span| {
            let span = span.resolve();
            format!(
                "{}:{}:{}",
                span.file,
                span.span.begin.line + 1,
                span.span.begin.column + 1
            )
        },
    )
}

/// How a module names a repository, for the message when it names another the same.
struct RepoNameUsage {
    how: &'static str,
    location: String,
}

/// A module extension that a module uses, while its `MODULE.bazel` file is evaluated.
struct UsageBuilder {
    usage: ExtensionUsage,
    /// The usage is a dev dependency that is ignored. Its tags are dropped, but the repositories
    /// it imports still take their names.
    detached: bool,
}

struct State {
    key: ModuleKey,
    ignore_dev_deps: bool,
    module_called: bool,
    /// A directive other than `module()` has been called.
    other_called: bool,
    /// The files being included, outermost first.
    include_stack: Vec<String>,
    name: String,
    version: Version,
    repo_name: String,
    bazel_compatibility: Vec<String>,
    deps: IndexMap<String, DepSpec>,
    nodep_deps: Vec<DepSpec>,
    repo_names: HashMap<String, RepoNameUsage>,
    toolchains: Vec<String>,
    execution_platforms: Vec<String>,
    usages: Vec<UsageBuilder>,
    overrides: IndexMap<String, Override>,
    flag_aliases: IndexMap<String, Label<'static>>,
    warnings: Vec<String>,
}

impl State {
    /// Takes `name` as the name of a repository that the module sees.
    fn use_repo_name(
        &mut self,
        name: &str,
        how: &'static str,
        location: String,
    ) -> starlark::Result<()> {
        if let Some(existing) = self.repo_names.get(name) {
            return Err(error(format!(
                "The repo name '{name}' cannot be defined {how} at {location} as it is already \
                 defined {} at {}",
                existing.how, existing.location
            )));
        }
        self.repo_names
            .insert(name.to_owned(), RepoNameUsage { how, location });
        Ok(())
    }

    /// The name that the module's own repository has within the module.
    fn own_repo_name(&self) -> &str {
        if self.repo_name.is_empty() {
            &self.name
        } else {
            &self.repo_name
        }
    }

    /// The label that the module writes as `raw`. A label without a repository is in the
    /// module's own repository, by the name that the module has for it. Like in Bazel, that
    /// makes the labels that a module usually writes for a file equal.
    fn label(&self, raw: &str) -> starlark::Result<Label<'static>> {
        let own = ApparentRepo::new(self.own_repo_name());
        let context = ApparentLabel::new(own.clone(), "", "");
        let label = parse_label(raw, &context)
            .map_err(|err| error(format!("invalid label \"{raw}\": {err}")))?;
        // The main repository is the module's own only for the root module.
        let main = self.key.is_root()
            && match label.repo() {
                Repo::Apparent(repo) => repo.as_str().is_empty(),
                Repo::Canonical(repo) => repo.is_main(),
            };
        let label = if main {
            Label::new(Repo::Apparent(own), label.package, label.target)
        } else {
            label
        };
        Ok(label.into_owned())
    }

    /// The usage of an extension by the directives that aren't ignored.
    fn usage(&mut self, bzl_file: &Label<'static>, extension_name: &str, location: &str) -> usize {
        let existing = self.usages.iter().position(|builder| {
            !builder.detached
                && builder.usage.bzl_file == *bzl_file
                && builder.usage.extension_name == extension_name
        });
        existing
            .unwrap_or_else(|| self.new_usage(bzl_file.clone(), extension_name, location, false))
    }

    fn new_usage(
        &mut self,
        bzl_file: Label<'static>,
        extension_name: &str,
        location: &str,
        detached: bool,
    ) -> usize {
        self.usages.push(UsageBuilder {
            usage: ExtensionUsage {
                bzl_file,
                extension_name: extension_name.to_owned(),
                tags: Vec::new(),
                imports: IndexMap::new(),
                repo_overrides: IndexMap::new(),
                location: location.to_owned(),
            },
            detached,
        });
        self.usages.len() - 1
    }

    /// Makes `local` the name, within the module, of the repository that an extension calls
    /// `exported`.
    fn import(
        &mut self,
        usage: usize,
        local: &str,
        exported: &str,
        how: &'static str,
        location: String,
    ) -> starlark::Result<()> {
        validate_user_repo_name(local).map_err(error)?;
        validate_user_repo_name(exported).map_err(error)?;
        self.use_repo_name(local, how, location)?;
        let imports = &self.usages[usage].usage.imports;
        if let Some((existing, _)) = imports.iter().find(|(_, name)| *name == exported) {
            return Err(error(format!(
                "The repo exported as '{exported}' by module extension '{}' is already imported \
                 at {}",
                self.usages[usage].usage.extension_name, self.repo_names[existing].location
            )));
        }
        self.usages[usage]
            .usage
            .imports
            .insert(local.to_owned(), exported.to_owned());
        Ok(())
    }

    fn add_override(&mut self, module_name: &str, value: Override) -> starlark::Result<()> {
        // Like Bazel, overrides are in effect only where dev dependencies are.
        if self.ignore_dev_deps {
            return Ok(());
        }
        if self.overrides.contains_key(module_name) {
            return Err(error(format!(
                "multiple overrides for dep {module_name} found"
            )));
        }
        self.overrides.insert(module_name.to_owned(), value);
        Ok(())
    }
}

/// The module that a `MODULE.bazel` file declares, while the file is evaluated.
#[derive(ProvidesStaticType)]
pub(crate) struct ModuleContext {
    state: RefCell<State>,
    /// The files that the module may include, by the label that includes them.
    includes: HashMap<String, AstModule>,
    print: ModulePrint,
}

/// Bazel shows what a module prints only if the module isn't from a registry.
pub(crate) struct ModulePrint {
    pub(crate) enabled: bool,
}

impl PrintHandler for ModulePrint {
    fn println(&self, text: &str) -> starlark::Result<()> {
        if self.enabled {
            eprintln!("DEBUG: {text}");
        }
        Ok(())
    }
}

impl ModuleContext {
    /// A context for the module `key`, which is [`ModuleKey::ROOT`] for the root module.
    pub(crate) fn new(
        key: ModuleKey,
        ignore_dev_deps: bool,
        print: bool,
        includes: HashMap<String, AstModule>,
    ) -> Self {
        Self {
            state: RefCell::new(State {
                key,
                ignore_dev_deps,
                module_called: false,
                other_called: false,
                include_stack: Vec::new(),
                name: String::new(),
                version: Version::EMPTY,
                repo_name: String::new(),
                bazel_compatibility: Vec::new(),
                deps: IndexMap::new(),
                nodep_deps: Vec::new(),
                repo_names: HashMap::new(),
                toolchains: Vec::new(),
                execution_platforms: Vec::new(),
                usages: Vec::new(),
                overrides: IndexMap::new(),
                flag_aliases: IndexMap::new(),
                warnings: Vec::new(),
            }),
            includes,
            print: ModulePrint { enabled: print },
        }
    }

    pub(crate) fn print_handler(&self) -> &ModulePrint {
        &self.print
    }

    fn from_eval<'a>(eval: &Evaluator<'_, 'a, '_>, function: &str) -> starlark::Result<&'a Self> {
        eval.extra
            .and_then(|extra| extra.downcast_ref::<Self>())
            .ok_or_else(|| {
                error(format!(
                    "{function}() can only be called from MODULE.bazel and files it includes"
                ))
            })
    }

    /// The state, for a directive other than `module()`.
    fn directive(&self) -> std::cell::RefMut<'_, State> {
        let mut state = self.state.borrow_mut();
        state.other_called = true;
        state
    }

    /// What the file declares, once it has been evaluated. Every module but `bazel_tools`
    /// depends on `bazel_tools`, without declaring it.
    pub(crate) fn finish(self) -> anyhow::Result<ModuleFile> {
        let mut state = self.state.into_inner();
        if state.key.name != BAZEL_TOOLS {
            state
                .use_repo_name(
                    BAZEL_TOOLS,
                    "as a built-in dependency",
                    "<builtin>".to_owned(),
                )
                .map_err(|err| {
                    anyhow::anyhow!(
                        "{}, '{BAZEL_TOOLS}' is a built-in dependency and cannot be used by any \
                         'bazel_dep' or 'use_repo' directive",
                        err.into_anyhow()
                    )
                })?;
            state.deps.insert(
                BAZEL_TOOLS.to_owned(),
                DepSpec {
                    name: BAZEL_TOOLS.to_owned(),
                    version: Version::EMPTY,
                },
            );
        }

        let mut extension_usages = Vec::new();
        // The overrides of repositories, each with the repository that it replaces and the name
        // of its extension, in their order.
        let mut overrides = Vec::new();
        // The overrides of the repositories that the module imports, by the names that the
        // module has for those.
        let mut overridden_imports = HashMap::new();
        for builder in state.usages {
            if builder.detached {
                continue;
            }
            let usage = builder.usage;
            for (overridden, repo_override) in &usage.repo_overrides {
                let overriding = &repo_override.overriding_repo_name;
                if !state.repo_names.contains_key(overriding) {
                    anyhow::bail!(
                        "The repo exported as '{overridden}' by module extension '{}' is \
                         overridden with '{overriding}', but no repo is visible under this name",
                        usage.extension_name
                    );
                }
                let imported_as = usage
                    .imports
                    .iter()
                    .find(|(_, exported)| *exported == overridden)
                    .map(|(local, _)| local);
                if let Some(imported_as) = imported_as {
                    if !repo_override.must_exist {
                        anyhow::bail!(
                            "Cannot import repo '{overridden}' that has been injected into \
                             module extension '{}' at {}. Please refer to {} directly.",
                            usage.extension_name,
                            repo_override.location,
                            ApparentRepo::new(overriding.as_str())
                        );
                    }
                    overridden_imports.insert(imported_as.clone(), repo_override.clone());
                }
                overrides.push((
                    overridden.clone(),
                    usage.extension_name.clone(),
                    repo_override.clone(),
                ));
            }
            extension_usages.push(usage);
        }
        // Like Bazel, a repository that replaces another can't be replaced itself, whichever
        // extensions the two are of. That way a replacement is made in one step, and there is
        // no cycle of them.
        for (overridden, extension_name, repo_override) in &overrides {
            let overriding = &repo_override.overriding_repo_name;
            if let Some(replacement) = overridden_imports.get(overriding) {
                anyhow::bail!(
                    "The repo '{overriding}' used as an override for '{overridden}' in module \
                     extension '{extension_name}' is itself overridden with '{}' at {}, which is \
                     not supported.",
                    replacement.overriding_repo_name,
                    replacement.location
                );
            }
        }

        Ok(ModuleFile {
            name: state.name,
            version: state.version,
            repo_name: state.repo_name,
            bazel_compatibility: state.bazel_compatibility,
            deps: state.deps,
            nodep_deps: state.nodep_deps,
            toolchains: state.toolchains,
            execution_platforms: state.execution_platforms,
            extension_usages,
            flag_aliases: state.flag_aliases,
            overrides: state.overrides,
            warnings: state.warnings,
        })
    }
}

/// Converts the value of an attribute of a tag or of a repository rule.
fn attr_value(value: Value) -> starlark::Result<AttrValue> {
    if value.is_none() {
        return Ok(AttrValue::None);
    }
    if let Some(value) = value.unpack_bool() {
        return Ok(AttrValue::Bool(value));
    }
    if let Some(value) = i64::unpack_value(value)? {
        return Ok(AttrValue::Int(value));
    }
    if let Some(value) = value.unpack_str() {
        return Ok(AttrValue::String(value.to_owned()));
    }
    let list = |values: &mut dyn Iterator<Item = Value>| {
        values
            .map(attr_value)
            .collect::<starlark::Result<Vec<_>>>()
            .map(AttrValue::List)
    };
    if let Some(values) = ListRef::from_value(value) {
        return list(&mut values.iter());
    }
    if let Some(values) = TupleRef::from_value(value) {
        return list(&mut values.iter());
    }
    if let Some(dict) = DictRef::from_value(value) {
        return dict
            .iter()
            .map(|(key, value)| Ok((attr_value(key)?, attr_value(value)?)))
            .collect::<starlark::Result<Vec<_>>>()
            .map(AttrValue::Dict);
    }
    Err(error(format!(
        "unsupported attribute value of type '{}'",
        value.get_type()
    )))
}

/// The keyword arguments of a call that takes nothing else, in their order.
fn keyword_arguments<'v>(
    function: &str,
    args: &Arguments<'v, '_>,
    heap: Heap<'v>,
) -> starlark::Result<Vec<(String, Value<'v>)>> {
    if args.positions(heap)?.next().is_some() {
        return Err(error(format!(
            "{function}() accepts only keyword arguments"
        )));
    }
    Ok(args
        .names_map()?
        .into_iter()
        .map(|(name, value)| (name.as_str().to_owned(), value))
        .collect())
}

fn string_list(function: &str, parameter: &str, value: Value) -> starlark::Result<Vec<String>> {
    let wrong_type = || {
        error(format!(
            "in call to {function}(), parameter '{parameter}' got value of type '{}', want \
             'sequence of strings'",
            value.get_type()
        ))
    };
    let values = match (ListRef::from_value(value), TupleRef::from_value(value)) {
        (Some(list), _) => list.content(),
        (None, Some(tuple)) => tuple.content(),
        (None, None) => return Err(wrong_type()),
    };
    values
        .iter()
        .map(|value| value.unpack_str().map(str::to_owned).ok_or_else(wrong_type))
        .collect()
}

/// Checks a `bazel_compatibility` constraint, which is `>=`, `<=`, `>`, `<` or `-` and then a
/// version of three numbers.
fn validate_bazel_compatibility(constraint: &str) -> Result<(), String> {
    let version = [">=", "<=", ">", "<", "-"]
        .iter()
        .find_map(|operator| constraint.strip_prefix(operator));
    let valid = version.is_some_and(|version| {
        let parts = version.split('.').collect::<Vec<_>>();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid version argument '{constraint}': valid argument must 1) start with \
             (<,<=,>,>=,-); 2) contain a version number in form of X.X.X where X is a number"
        ))
    }
}

/// Checks the labels of the patches of an override, which must be in the main repository.
fn validate_patches(state: &State, patches: &[String]) -> starlark::Result<()> {
    for patch in patches {
        let context = ApparentLabel::new(ApparentRepo::new(""), "", "");
        let label = parse_label(patch, &context)
            .map_err(|err| error(format!("invalid label \"{patch}\" in 'patches': {err}")))?;
        let main = match label.repo() {
            Repo::Canonical(repo) => repo.is_main(),
            // The root module has its own repository, the main one, by these names.
            Repo::Apparent(repo) => {
                ["", state.own_repo_name(), state.name.as_str()].contains(&repo.as_str())
            }
        };
        if !main {
            return Err(error(format!(
                "invalid label in 'patches': only patches in the main repository can be applied, \
                 not from '{}'",
                label.repo()
            )));
        }
    }
    Ok(())
}

/// The result of `use_extension()`, on which the module calls the extension's tags.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<module_extension_proxy>")]
struct ModuleExtensionProxy {
    usage: usize,
    dev_dependency: bool,
}
starlark_simple_value!(ModuleExtensionProxy);

#[starlark_value(type = "module_extension_proxy")]
impl<'v> StarlarkValue<'v> for ModuleExtensionProxy {
    /// Every attribute is a tag, as the tags that the extension has aren't known before it is
    /// loaded.
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc(TagCallable {
            usage: self.usage,
            dev_dependency: self.dev_dependency,
            name: attribute.to_owned(),
        }))
    }

    fn has_attr(&self, _attribute: &str, _heap: Heap<'v>) -> bool {
        true
    }
}

/// A tag of a module extension, which a module calls to add the tag to its usage.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<tag {name}>")]
struct TagCallable {
    usage: usize,
    dev_dependency: bool,
    name: String,
}
starlark_simple_value!(TagCallable);

#[starlark_value(type = FUNCTION_TYPE)]
impl<'v> StarlarkValue<'v> for TagCallable {
    fn name_for_call_stack(&self, _me: Value<'v>) -> String {
        self.name.clone()
    }

    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let context = ModuleContext::from_eval(eval, &self.name)?;
        let attributes = keyword_arguments(&self.name, args, eval.heap())?
            .into_iter()
            .map(|(name, value)| Ok((name, attr_value(value)?)))
            .collect::<starlark::Result<Vec<_>>>()?;
        let location = location(eval);
        let mut state = context.directive();
        state.usages[self.usage].usage.tags.push(Tag {
            name: self.name.clone(),
            attributes,
            dev_dependency: self.dev_dependency,
            location,
        });
        Ok(Value::new_none())
    }
}

/// The result of `use_repo_rule()`, which a module calls to define a repository.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<repo_rule_proxy {rule_name}>")]
struct RepoRuleProxy {
    bzl_file: String,
    rule_name: String,
}
starlark_simple_value!(RepoRuleProxy);

#[starlark_value(type = "repo_rule_proxy")]
impl<'v> StarlarkValue<'v> for RepoRuleProxy {
    fn name_for_call_stack(&self, _me: Value<'v>) -> String {
        self.rule_name.clone()
    }

    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let context = ModuleContext::from_eval(eval, &self.rule_name)?;
        let mut name = None;
        let mut dev_dependency = false;
        let mut attributes = Vec::new();
        for (argument, value) in keyword_arguments(&self.rule_name, args, eval.heap())? {
            match argument.as_str() {
                "name" => {
                    name = Some(value.unpack_str().map(str::to_owned).ok_or_else(|| {
                        error(format!(
                            "in call to {}(), parameter 'name' got value of type '{}', want \
                             'string'",
                            self.rule_name,
                            value.get_type()
                        ))
                    })?);
                }
                "dev_dependency" => {
                    dev_dependency = value.unpack_bool().ok_or_else(|| {
                        error(format!(
                            "in call to {}(), parameter 'dev_dependency' got value of type \
                             '{}', want 'bool'",
                            self.rule_name,
                            value.get_type()
                        ))
                    })?;
                }
                _ => attributes.push((argument, attr_value(value)?)),
            }
        }
        let name = name.ok_or_else(|| {
            error(format!(
                "{}() missing 1 required named argument: name",
                self.rule_name
            ))
        })?;
        validate_user_repo_name(&name).map_err(error)?;
        let location = location(eval);
        let mut state = context.directive();
        if state.ignore_dev_deps && dev_dependency {
            return Ok(Value::new_none());
        }
        attributes.push(("name".to_owned(), AttrValue::String(name.clone())));

        // Like Bazel, each repository rule that a module uses is an extension of its own, which
        // the module's `MODULE.bazel` file stands for.
        let extension_name = format!("{} {}", self.bzl_file, self.rule_name);
        let bzl_file = state.label(ExtensionUsage::INNATE_BZL_FILE)?;
        let usage = state.usage(&bzl_file, &extension_name, &location);
        state.usages[usage].usage.tags.push(Tag {
            name: "repo".to_owned(),
            attributes,
            dev_dependency,
            location: location.clone(),
        });
        state.import(usage, &name, &name, "by a repo rule", location)?;
        Ok(Value::new_none())
    }
}

fn extension_proxy<'v>(
    function: &str,
    value: Value<'v>,
) -> starlark::Result<&'v ModuleExtensionProxy> {
    value.downcast_ref::<ModuleExtensionProxy>().ok_or_else(|| {
        error(format!(
            "in call to {function}(), parameter 'extension_proxy' got value of type '{}', want \
             'module_extension_proxy'",
            value.get_type()
        ))
    })
}

/// The repositories that `use_repo()`, `override_repo()` and `inject_repo()` name: each
/// positional argument names itself, and each keyword argument names its value.
fn repo_arguments<'v>(
    args: &UnpackTuple<Value<'v>>,
    kwargs: &SmallMap<String, Value<'v>>,
) -> starlark::Result<Vec<(String, String)>> {
    let mut repos = Vec::new();
    for (index, arg) in args.items.iter().enumerate() {
        let name = arg.unpack_str().ok_or_else(|| {
            error(format!(
                "at index {index} of args, got element of type {}, want string",
                arg.get_type()
            ))
        })?;
        repos.push((name.to_owned(), name.to_owned()));
    }
    for (key, value) in kwargs {
        let value = value.unpack_str().ok_or_else(|| {
            error(format!(
                "got dict<string, {}> for 'kwargs', want dict<string, string>",
                value.get_type()
            ))
        })?;
        repos.push((key.clone(), value.to_owned()));
    }
    Ok(repos)
}

fn override_repos<'v>(
    function: &str,
    must_exist: bool,
    proxy: Value<'v>,
    args: &UnpackTuple<Value<'v>>,
    kwargs: &SmallMap<String, Value<'v>>,
    eval: &Evaluator<'v, '_, '_>,
) -> starlark::Result<NoneType> {
    let context = ModuleContext::from_eval(eval, function)?;
    let mut state = context.directive();
    if state.ignore_dev_deps {
        return Ok(NoneType);
    }
    let proxy = extension_proxy(function, proxy)?;
    let location = location(eval);
    for (overridden, overriding) in repo_arguments(args, kwargs)? {
        validate_user_repo_name(&overridden).map_err(error)?;
        validate_user_repo_name(&overriding).map_err(error)?;
        let usage = &mut state.usages[proxy.usage].usage;
        if let Some(existing) = usage.repo_overrides.get(&overridden) {
            return Err(error(format!(
                "The repo exported as '{overridden}' by module extension '{}' is already \
                 overridden with '{}' at {}",
                usage.extension_name, existing.overriding_repo_name, existing.location
            )));
        }
        usage.repo_overrides.insert(
            overridden,
            RepoOverride {
                overriding_repo_name: overriding,
                must_exist,
                location: location.clone(),
            },
        );
    }
    Ok(NoneType)
}

fn register<'v>(
    function: &str,
    labels: &UnpackTuple<Value<'v>>,
    dev_dependency: bool,
    eval: &Evaluator<'v, '_, '_>,
    registered: impl FnOnce(&mut State) -> &mut Vec<String>,
) -> starlark::Result<NoneType> {
    let context = ModuleContext::from_eval(eval, function)?;
    let mut state = context.directive();
    if state.ignore_dev_deps && dev_dependency {
        return Ok(NoneType);
    }
    let mut patterns = Vec::new();
    for label in &labels.items {
        let label = label.unpack_str().ok_or_else(|| {
            error(format!(
                "in call to {function}(), got element of type '{}', want 'string'",
                label.get_type()
            ))
        })?;
        if !label.starts_with("//") && !label.starts_with('@') {
            return Err(error(format!(
                "Expected absolute target patterns (must begin with '//' or '@') for \
                 '{function}' argument, but got '{label}' as an argument"
            )));
        }
        patterns.push(label.to_owned());
    }
    registered(&mut state).extend(patterns);
    Ok(NoneType)
}

/// The module that an override names, and an override of it by a repository rule.
fn non_registry_override<'v>(
    function: &str,
    bzl_file: &str,
    rule: &str,
    module_name: &str,
    kwargs: &SmallMap<String, Value<'v>>,
    eval: &Evaluator<'v, '_, '_>,
) -> starlark::Result<NoneType> {
    let context = ModuleContext::from_eval(eval, function)?;
    let mut state = context.directive();
    validate_module_name(module_name).map_err(error)?;
    if let Some(patches) = kwargs.get("patches") {
        let patches = string_list(function, "patches", *patches)?;
        validate_patches(&state, &patches)?;
    }
    let attributes = kwargs
        .iter()
        .map(|(name, value)| Ok((name.clone(), attr_value(*value)?)))
        .collect::<starlark::Result<Vec<_>>>()?;
    state.add_override(
        module_name,
        Override::NonRegistry(RepoSpec {
            bzl_file: bzl_file.to_owned(),
            rule: rule.to_owned(),
            attributes,
        }),
    )?;
    Ok(NoneType)
}

#[starlark_module]
pub(crate) fn module_bazel(builder: &mut GlobalsBuilder) {
    /// Declares the name and the version of the module.
    fn module<'v>(
        #[starlark(require = named, default = "")] name: &str,
        #[starlark(require = named, default = "")] version: &str,
        #[starlark(require = named, default = -1)] compatibility_level: i32,
        #[starlark(require = named, default = "")] repo_name: &str,
        #[starlark(require = named, default = UnpackList::default())]
        bazel_compatibility: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "module")?;
        let location = location(eval);
        let mut state = context.state.borrow_mut();
        if state.module_called {
            return Err(error("the module() directive can only be called once"));
        }
        state.module_called = true;
        if compatibility_level != -1 && state.key.is_root() {
            state.warnings.push(
                "The attribute 'compatibility_level' in module() is a no-op and will be removed \
                 in a future Bazel release. Please remove it from your MODULE.bazel file."
                    .to_owned(),
            );
        }
        if state.other_called {
            return Err(error(
                "if module() is called, it must be called before any other functions",
            ));
        }
        if !name.is_empty() {
            validate_module_name(name).map_err(error)?;
        }
        if repo_name.is_empty() {
            if !name.is_empty() {
                state.use_repo_name(name, "as the current module name", location)?;
            }
        } else {
            validate_user_repo_name(repo_name).map_err(error)?;
            state.use_repo_name(repo_name, "as the module's own repo name", location)?;
        }
        let version = Version::parse(version)
            .map_err(|err| error(format!("Invalid version in module(): {err}")))?;
        for constraint in &bazel_compatibility.items {
            validate_bazel_compatibility(constraint).map_err(error)?;
        }
        state.name = name.to_owned();
        state.version = version;
        state.repo_name = if repo_name.is_empty() {
            name
        } else {
            repo_name
        }
        .to_owned();
        state.bazel_compatibility = bazel_compatibility.items;
        Ok(NoneType)
    }

    /// Declares that the module depends on another module.
    fn bazel_dep<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named, default = "")] version: &str,
        #[starlark(require = named, default = -1)] max_compatibility_level: i32,
        #[starlark(require = named, default = NoneOr::Other(""))] repo_name: NoneOr<&str>,
        #[starlark(require = named, default = false)] dev_dependency: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "bazel_dep")?;
        let location = location(eval);
        let mut state = context.directive();
        validate_module_name(name).map_err(error)?;
        let version = Version::parse(version)
            .map_err(|err| error(format!("Invalid version in bazel_dep(): {err}")))?;
        if max_compatibility_level != -1 && state.key.is_root() {
            state.warnings.push(
                "The attribute 'max_compatibility_level' in bazel_dep() is a no-op and will be \
                 removed in a future Bazel release. Please remove it from your MODULE.bazel file."
                    .to_owned(),
            );
        }
        // With `repo_name = None`, the dependency only takes part in choosing the version.
        let repo_name = match repo_name {
            NoneOr::None => None,
            NoneOr::Other("") => Some(name),
            NoneOr::Other(repo_name) => {
                validate_user_repo_name(repo_name).map_err(error)?;
                Some(repo_name)
            }
        };
        let dep = DepSpec {
            name: name.to_owned(),
            version,
        };
        let ignored = state.ignore_dev_deps && dev_dependency;
        match repo_name {
            Some(repo_name) => {
                if !ignored {
                    state.deps.insert(repo_name.to_owned(), dep);
                }
                // Even an ignored dependency takes its name.
                state.use_repo_name(repo_name, "by a bazel_dep", location)?;
            }
            None if !ignored => state.nodep_deps.push(dep),
            None => {}
        }
        Ok(NoneType)
    }

    /// Registers toolchains for the module to use.
    fn register_toolchains<'v>(
        #[starlark(args)] toolchain_labels: UnpackTuple<Value<'v>>,
        #[starlark(require = named, default = false)] dev_dependency: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        register(
            "register_toolchains",
            &toolchain_labels,
            dev_dependency,
            eval,
            |state| &mut state.toolchains,
        )
    }

    /// Registers execution platforms for the module to use.
    fn register_execution_platforms<'v>(
        #[starlark(args)] platform_labels: UnpackTuple<Value<'v>>,
        #[starlark(require = named, default = false)] dev_dependency: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        register(
            "register_execution_platforms",
            &platform_labels,
            dev_dependency,
            eval,
            |state| &mut state.execution_platforms,
        )
    }

    /// Uses a module extension, and returns a proxy on which to call its tags.
    fn use_extension<'v>(
        #[starlark(require = pos)] extension_bzl_file: &str,
        #[starlark(require = pos)] extension_name: &str,
        #[starlark(require = named, default = false)] dev_dependency: bool,
        #[starlark(require = named, default = false)] isolate: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<ModuleExtensionProxy> {
        let context = ModuleContext::from_eval(eval, "use_extension")?;
        let location = location(eval);
        let mut state = context.directive();
        let mut characters = extension_name.chars();
        let identifier = characters
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && characters.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !identifier {
            return Err(error(format!(
                "extension name is not a valid identifier: {extension_name}"
            )));
        }
        if isolate {
            return Err(error(
                "in call to use_extension(), parameter 'isolate' is experimental and thus \
                 unavailable with the current flags. It may be enabled by setting \
                 --experimental_isolated_extension_usages",
            ));
        }
        let bzl_file = state.label(extension_bzl_file)?;
        let usage = if state.ignore_dev_deps && dev_dependency {
            state.new_usage(bzl_file, extension_name, &location, true)
        } else {
            state.usage(&bzl_file, extension_name, &location)
        };
        Ok(ModuleExtensionProxy {
            usage,
            dev_dependency,
        })
    }

    /// Imports repositories that a module extension generates.
    fn use_repo<'v>(
        #[starlark(require = pos)] extension_proxy: Value<'v>,
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "use_repo")?;
        let location = location(eval);
        let mut state = context.directive();
        let proxy = self::extension_proxy("use_repo", extension_proxy)?;
        let positional = args.items.len();
        for (index, (local, exported)) in repo_arguments(&args, &kwargs)?.into_iter().enumerate() {
            // Only a keyword argument may name the module in the repository it imports.
            let exported = if index < positional {
                exported
            } else {
                exported
                    .replace("{name}", &state.name)
                    .replace("{version}", state.version.as_str())
            };
            state.import(
                proxy.usage,
                &local,
                &exported,
                "by a use_repo() call",
                location.clone(),
            )?;
        }
        Ok(NoneType)
    }

    /// Replaces repositories that a module extension generates with others.
    fn override_repo<'v>(
        #[starlark(require = pos)] extension_proxy: Value<'v>,
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        override_repos("override_repo", true, extension_proxy, &args, &kwargs, eval)
    }

    /// Makes repositories visible to the repositories that a module extension generates.
    fn inject_repo<'v>(
        #[starlark(require = pos)] extension_proxy: Value<'v>,
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        override_repos("inject_repo", false, extension_proxy, &args, &kwargs, eval)
    }

    /// Returns a proxy to call as a repository rule, to define a repository.
    fn use_repo_rule<'v>(
        #[starlark(require = pos)] repo_rule_bzl_file: &str,
        #[starlark(require = pos)] repo_rule_name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<RepoRuleProxy> {
        let context = ModuleContext::from_eval(eval, "use_repo_rule")?;
        drop(context.directive());
        Ok(RepoRuleProxy {
            bzl_file: repo_rule_bzl_file.to_owned(),
            rule_name: repo_rule_name.to_owned(),
        })
    }

    /// Evaluates another file of the module as if its directives were here.
    fn include<'v>(
        #[starlark(require = pos)] label: &str,
        #[starlark(require = named, default = false)] dev_dependency: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "include")?;
        let ast = {
            let mut state = context.directive();
            if state.ignore_dev_deps && dev_dependency {
                return Ok(NoneType);
            }
            if state.include_stack.iter().any(|included| included == label) {
                let cycle = state
                    .include_stack
                    .iter()
                    .map(String::as_str)
                    .chain([label])
                    .collect::<Vec<_>>()
                    .join(" -> ");
                return Err(error(format!("include() cycle detected: {cycle}")));
            }
            let ast = context
                .includes
                .get(label)
                .ok_or_else(|| error(format!("the file '{label}' to include was not loaded")))?;
            state.include_stack.push(label.to_owned());
            ast.clone()
        };
        // The file has its own variables, but declares the same module.
        let result = StarlarkModule::with_temp_heap(|module| {
            let mut included = Evaluator::new(&module);
            included.extra = Some(context);
            included.set_print_handler(context.print_handler());
            included.eval_module(ast, &MODULE_GLOBALS).map(|_| ())
        });
        context.state.borrow_mut().include_stack.pop();
        result?;
        Ok(NoneType)
    }

    /// Makes the module `module_name` come from a version or a registry of the root module's
    /// choice.
    fn single_version_override<'v>(
        #[starlark(require = named)] module_name: &str,
        #[starlark(require = named, default = "")] version: &str,
        #[starlark(require = named, default = "")] registry: &str,
        #[starlark(require = named)] patches: Option<Value<'v>>,
        #[starlark(require = named)] patch_cmds: Option<Value<'v>>,
        #[starlark(require = named, default = 0)] patch_strip: i32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let function = "single_version_override";
        let context = ModuleContext::from_eval(eval, function)?;
        let mut state = context.directive();
        validate_module_name(module_name).map_err(error)?;
        let version = Version::parse(version).map_err(|err| {
            error(format!(
                "Invalid version in single_version_override(): {err}"
            ))
        })?;
        let list = |parameter, value: Option<Value<'v>>| {
            value.map_or(Ok(Vec::new()), |value| {
                string_list(function, parameter, value)
            })
        };
        let patches = list("patches", patches)?;
        let patch_cmds = list("patch_cmds", patch_cmds)?;
        validate_patches(&state, &patches)?;
        state.add_override(
            module_name,
            Override::SingleVersion {
                version,
                registry: registry.to_owned(),
                patches,
                patch_cmds,
                patch_strip,
            },
        )?;
        Ok(NoneType)
    }

    /// Lets several versions of the module `module_name` be in the dependency graph.
    fn multiple_version_override<'v>(
        #[starlark(require = named)] module_name: &str,
        #[starlark(require = named)] versions: UnpackList<String>,
        #[starlark(require = named, default = "")] registry: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "multiple_version_override")?;
        let mut state = context.directive();
        validate_module_name(module_name).map_err(error)?;
        let versions = versions
            .items
            .iter()
            .map(|version| Version::parse(version))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                error(format!(
                    "Invalid version in multiple_version_override(): {err}"
                ))
            })?;
        if versions.len() < 2 {
            return Err(error(
                "multiple_version_override() must specify at least 2 versions",
            ));
        }
        state.add_override(
            module_name,
            Override::MultipleVersion {
                versions,
                registry: registry.to_owned(),
            },
        )?;
        Ok(NoneType)
    }

    /// Makes the module `module_name` come from an archive.
    fn archive_override<'v>(
        #[starlark(require = named)] module_name: &str,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        non_registry_override(
            "archive_override",
            repo_rules::HTTP_BZL,
            repo_rules::HTTP_ARCHIVE,
            module_name,
            &kwargs,
            eval,
        )
    }

    /// Makes the module `module_name` come from a commit of a Git repository.
    fn git_override<'v>(
        #[starlark(require = named)] module_name: &str,
        #[starlark(kwargs)] kwargs: SmallMap<String, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        non_registry_override(
            "git_override",
            repo_rules::GIT_BZL,
            repo_rules::GIT_REPOSITORY,
            module_name,
            &kwargs,
            eval,
        )
    }

    /// Makes the module `module_name` come from a local directory.
    fn local_path_override<'v>(
        #[starlark(require = named)] module_name: &str,
        #[starlark(require = named)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "local_path_override")?;
        let mut state = context.directive();
        validate_module_name(module_name).map_err(error)?;
        state.add_override(
            module_name,
            Override::NonRegistry(RepoSpec {
                bzl_file: repo_rules::LOCAL_BZL.to_owned(),
                rule: repo_rules::LOCAL_REPOSITORY.to_owned(),
                attributes: vec![("path".to_owned(), AttrValue::string(path))],
            }),
        )?;
        Ok(NoneType)
    }

    /// Gives a Starlark flag the name of a native flag.
    fn flag_alias<'v>(
        #[starlark(require = named)] name: &str,
        #[starlark(require = named)] starlark_flag: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<NoneType> {
        let context = ModuleContext::from_eval(eval, "flag_alias")?;
        let mut state = context.directive();
        let label = state.label(starlark_flag)?;
        state.flag_aliases.insert(name.to_owned(), label);
        Ok(NoneType)
    }
}

#[derive(Debug, Default)]
pub(crate) struct RepoBuilder {
    default_metadata: Option<SmallMap<String, String>>,
    ignore_directories: Vec<String>,
}

#[derive(Debug, ProvidesStaticType)]
pub(crate) struct RepoExtra(Mutex<RepoBuilder>);

impl RepoExtra {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self(Mutex::new(RepoBuilder::default()))
    }

    fn from_eval<'a>(eval: &'a Evaluator) -> &'a Self {
        eval.extra.unwrap().downcast_ref::<Self>().unwrap()
    }

    fn builder<'a>(&'a self) -> MutexGuard<'a, RepoBuilder> {
        self.0.lock().unwrap()
    }
}

#[allow(unused)] // for now
#[starlark_module]
pub(crate) fn repo_bazel(builder: &mut GlobalsBuilder) {
    fn ignore_directories(
        mut dirs: UnpackList<String>,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let mut repo = RepoExtra::from_eval(eval).builder();
        repo.ignore_directories.append(&mut dirs.items);
        Ok(NoneType)
    }

    fn repo(
        #[starlark(kwargs)] kwargs: SmallMap<String, String>,
        eval: &mut Evaluator,
    ) -> starlark::Result<NoneType> {
        let mut repo = RepoExtra::from_eval(eval).builder();
        if repo.default_metadata.is_some() {
            return Err(starlark::Error::new_native(anyhow::anyhow!(
                "repo() can only be called once"
            )));
        }
        repo.default_metadata = Some(kwargs);
        Ok(NoneType)
    }
}
