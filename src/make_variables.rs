//! Expansion of "Make" variables and functions, such as `$(SRCS)` and `$(location //:file)`, in
//! rule attributes, as Bazel's `TemplateExpander` and `LocationExpander` do.
//!
//! See <https://bazel.build/reference/be/make-variables>.

use crate::actions::{Artifact, shell_escape};
use crate::bazel::label::CanonicalLabel;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

/// What the variables and functions of a template expand to.
pub(crate) trait TemplateContext {
    /// The value of variable `name`, which is expanded in turn.
    fn lookup_variable(&self, name: &str) -> Result<Cow<'_, str>, String>;

    /// The value of function `name` applied to `param`, which is not expanded further.
    fn lookup_function(&self, name: &str, param: &str) -> Result<String, String>;
}

/// The deepest that variables can expand to further variables, like Bazel's limit.
const MAX_DEPTH: usize = 10;

/// Expands the variables and functions of `template`.
///
/// `$$` is a literal `$`, `$(NAME)` and the single-character `$@`, `$<` and `$^` are variables,
/// and `$(name param)` applies function `name` to `param`. Each variable's value is expanded in
/// turn, like Make's `:=`, unless it is just the variable's name.
pub(crate) fn expand(template: &str, context: &impl TemplateContext) -> Result<String, String> {
    expand_at_depth(template, context, 0)
}

fn expand_at_depth(
    template: &str,
    context: &impl TemplateContext,
    depth: usize,
) -> Result<String, String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "potentially unbounded recursion during expansion of '{template}'"
        ));
    }
    let mut result = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('$') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let (reference, remainder) = scan_reference(after)?;
        match reference {
            Reference::Dollar => result.push('$'),
            Reference::Variable(name) => {
                let value = context.lookup_variable(name)?;
                // A value that is the variable's own name is left alone, so that the shell can
                // expand it.
                if value == name {
                    result.push_str(&value);
                } else {
                    result.push_str(&expand_at_depth(&value, context, depth + 1)?);
                }
            }
            Reference::Function(name, param) => {
                result.push_str(&context.lookup_function(name, param)?);
            }
        }
        rest = remainder;
    }
    result.push_str(rest);
    Ok(result)
}

enum Reference<'t> {
    Dollar,
    Variable(&'t str),
    Function(&'t str, &'t str),
}

/// Scans the reference after a `$`, returning it and the text after it.
fn scan_reference(text: &str) -> Result<(Reference<'_>, &str), String> {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return Err("unterminated $".to_owned());
    };
    let after_first = &text[first.len_utf8()..];
    match first {
        '$' => Ok((Reference::Dollar, after_first)),
        '(' => {
            let end = after_first
                .find(')')
                .ok_or_else(|| "unterminated variable reference".to_owned())?;
            let reference = &after_first[..end];
            let remainder = &after_first[end + 1..];
            Ok(match reference.split_once(' ') {
                None => (Reference::Variable(reference), remainder),
                // Like Java's `String.trim()`, which removes control characters too.
                Some((name, param)) => (
                    Reference::Function(name, param.trim_matches(|c| c <= ' ')),
                    remainder,
                ),
            })
        }
        '@' | '<' | '^' => Ok((Reference::Variable(&text[..1]), after_first)),
        // Bazel only recognizes `${NAME}` to explain that it isn't supported.
        '{' => {
            let end = after_first
                .find('}')
                .ok_or_else(|| "unterminated variable reference".to_owned())?;
            Err(unsupported_syntax(
                &format!("{{{}}}", &after_first[..end]),
                &after_first[..end],
            ))
        }
        _ => {
            // The name runs on through the characters that can continue a Java identifier.
            let length = after_first
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(after_first.len());
            let name = &text[..first.len_utf8() + length];
            Err(unsupported_syntax(name, name))
        }
    }
}

fn unsupported_syntax(reference: &str, name: &str) -> String {
    format!(
        "'${reference}' syntax is not supported; use '$({name})' instead for \"Make\" variables, \
         or escape the '$' as '$$' if you intended this for the shell"
    )
}

/// The path of a file that a location function gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathType {
    /// The path from the execution root, as `$(execpath)`.
    Exec,
    /// The path in the runfiles tree, relative to the workspace's runfiles, as `$(rootpath)`.
    Runfiles,
    /// The path for the runfiles library's `Rlocation`, as `$(rlocationpath)`.
    Rlocation,
}

/// Bazel's location functions. `location` is `rootpath` outside of commands, but rules that run
/// commands, like `genrule`, use exec paths.
const LOCATION_FUNCTIONS: &[(&str, PathType)] = &[
    ("location", PathType::Exec),
    ("execpath", PathType::Exec),
    ("rootpath", PathType::Runfiles),
    ("rlocationpath", PathType::Rlocation),
];

/// The most files that an error for a location function with many files lists.
const MAX_PATHS_SHOWN: usize = 5;

/// The files that location functions such as `$(location label)` can name: those of the rule's
/// prerequisites and outputs, by label.
#[derive(Default)]
pub(crate) struct LocationMap {
    files: HashMap<CanonicalLabel<'static>, Vec<Artifact>>,
}

impl LocationMap {
    /// Adds `files` to those of `label`. A file may be added more than once; location functions
    /// give each path once.
    pub(crate) fn add(
        &mut self,
        label: CanonicalLabel<'static>,
        files: impl IntoIterator<Item = Artifact>,
    ) {
        self.files.entry(label).or_default().extend(files);
    }

    /// Applies location function `name` to `param`, a label whose package and repository mapping
    /// `resolve` resolves it with. Returns `None` if `name` is not a location function.
    pub(crate) fn lookup_function(
        &self,
        name: &str,
        param: &str,
        resolve: impl FnOnce(&str) -> Result<CanonicalLabel<'static>, String>,
    ) -> Option<Result<String, String>> {
        let (singular, multiple) = match name.strip_suffix('s') {
            Some(singular) => (singular, true),
            None => (name, false),
        };
        let &(_, path_type) = LOCATION_FUNCTIONS
            .iter()
            .find(|(function, _)| *function == singular)?;
        Some(self.locations(name, singular, multiple, path_type, param, resolve))
    }

    fn locations(
        &self,
        name: &str,
        singular: &str,
        multiple: bool,
        path_type: PathType,
        param: &str,
        resolve: impl FnOnce(&str) -> Result<CanonicalLabel<'static>, String>,
    ) -> Result<String, String> {
        let label = resolve(param)
            .map_err(|error| format!("invalid label in $({name}) expression: {error}"))?;
        let files = self.files.get(&label).ok_or_else(|| {
            format!("label '{label}' in $({name}) expression is not a declared prerequisite of this rule")
        })?;
        // Like Bazel, sorted and without duplicates.
        let paths = files
            .iter()
            .map(|file| {
                callable(match path_type {
                    PathType::Exec => Cow::Borrowed(file.exec_path()),
                    PathType::Runfiles => Cow::Owned(file.runfiles_path()),
                    PathType::Rlocation => Cow::Owned(file.rlocation_path()),
                })
            })
            .collect::<BTreeSet<_>>();
        if paths.is_empty() {
            return Err(format!(
                "label '{label}' in $({name}) expression expands to no files"
            ));
        }
        if !multiple && paths.len() > 1 {
            let shown = paths
                .iter()
                .take(MAX_PATHS_SHOWN)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "label '{label}' in $({name}) expression expands to more than one file, please \
                 use $({singular}s {label}) instead.  Files (at most {MAX_PATHS_SHOWN} shown) \
                 are: [{shown}]"
            ));
        }
        Ok(paths
            .iter()
            .map(|path| shell_escape(path))
            .collect::<Vec<_>>()
            .join(" "))
    }
}

/// A relative path as a command can run it: with `./` before a path of one segment, which the
/// shell would otherwise look for on the `PATH`.
fn callable(path: Cow<'_, str>) -> String {
    if path.is_empty() {
        ".".to_owned()
    } else if path.starts_with('/') || path.contains('/') {
        path.into_owned()
    } else {
        format!("./{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bazel::label::MAIN_REPO;

    struct Variables(HashMap<&'static str, &'static str>);

    impl TemplateContext for Variables {
        fn lookup_variable(&self, name: &str) -> Result<Cow<'_, str>, String> {
            self.0
                .get(name)
                .map(|value| Cow::Borrowed(*value))
                .ok_or_else(|| format!("$({name}) not defined"))
        }

        fn lookup_function(&self, name: &str, param: &str) -> Result<String, String> {
            match name {
                "upper" => Ok(param.to_uppercase()),
                _ => Err(format!("$({name}) not defined")),
            }
        }
    }

    fn variables() -> Variables {
        Variables(HashMap::from([
            ("@", "out.txt"),
            ("<", "in.txt"),
            ("NAME", "value"),
            ("NESTED", "[$(NAME)]"),
            ("HOME", "HOME"),
            ("LOOP", "$(LOOP)"),
        ]))
    }

    #[test]
    fn expansion_follows_bazel_template_syntax() {
        let expand = |template| expand(template, &variables());
        assert_eq!(
            expand("cp $< $@ && echo $(NAME) $(NESTED) $$HOME $(HOME) $(upper  abc )"),
            Ok("cp in.txt out.txt && echo value [value] $HOME HOME ABC".to_owned())
        );
        assert_eq!(expand("no variables"), Ok("no variables".to_owned()));
        for (template, error) in [
            ("echo $", "unterminated $"),
            ("echo $(NAME", "unterminated variable reference"),
            ("echo ${NAME", "unterminated variable reference"),
            ("$(MISSING)", "$(MISSING) not defined"),
            ("$(missing function)", "$(missing) not defined"),
            (
                "$(LOOP)",
                "potentially unbounded recursion during expansion of '$(LOOP)'",
            ),
            (
                "echo $HOME_1$x/y",
                "'$HOME_1$x' syntax is not supported; use '$(HOME_1$x)' instead for \"Make\" \
                 variables, or escape the '$' as '$$' if you intended this for the shell",
            ),
            (
                "echo ${HOME}",
                "'${HOME}' syntax is not supported; use '$(HOME)' instead for \"Make\" \
                 variables, or escape the '$' as '$$' if you intended this for the shell",
            ),
        ] {
            assert_eq!(expand(template), Err(error.to_owned()), "{template}");
        }
    }

    #[test]
    fn location_functions_give_sorted_escaped_paths() {
        let label = |name: &str| CanonicalLabel::new(MAIN_REPO, "pkg", name.to_owned());
        let mut map = LocationMap::default();
        map.add(
            label("files"),
            [
                Artifact::source(&label("b c.txt")),
                Artifact::source(&label("a.txt")),
            ],
        );
        // A file added again is still one file.
        map.add(label("one"), [Artifact::source(&label("one.txt"))]);
        map.add(label("one"), [Artifact::source(&label("one.txt"))]);
        map.add(label("none"), []);
        let lookup = |name: &str, param: &str| {
            map.lookup_function(name, param, |text| Ok(label(text.trim_start_matches(':'))))
        };
        assert_eq!(
            lookup("locations", ":files"),
            Some(Ok("pkg/a.txt 'pkg/b c.txt'".to_owned()))
        );
        assert_eq!(
            lookup("rootpath", ":one"),
            Some(Ok("pkg/one.txt".to_owned()))
        );
        assert_eq!(
            lookup("rlocationpaths", ":one"),
            Some(Ok("_main/pkg/one.txt".to_owned()))
        );
        assert_eq!(lookup("other", ":one"), None);
        assert_eq!(
            lookup("execpath", ":files"),
            Some(Err(
                "label '@@//pkg:files' in $(execpath) expression expands to more than one \
                      file, please use $(execpaths @@//pkg:files) instead.  Files (at most 5 \
                      shown) are: [pkg/a.txt, pkg/b c.txt]"
                    .to_owned()
            ))
        );
        assert_eq!(
            lookup("location", ":none"),
            Some(Err(
                "label '@@//pkg:none' in $(location) expression expands to no files".to_owned()
            ))
        );
        assert_eq!(
            lookup("location", ":missing"),
            Some(Err(
                "label '@@//pkg:missing' in $(location) expression is not a declared \
                      prerequisite of this rule"
                    .to_owned()
            ))
        );
        assert_eq!(
            map.lookup_function("location", "::", |_| Err("bad label".to_owned())),
            Some(Err(
                "invalid label in $(location) expression: bad label".to_owned()
            ))
        );
    }

    #[test]
    fn single_segment_paths_are_callable() {
        assert_eq!(callable(Cow::Borrowed("tool.sh")), "./tool.sh");
        assert_eq!(callable(Cow::Borrowed("pkg/tool.sh")), "pkg/tool.sh");
        assert_eq!(callable(Cow::Borrowed("/bin/sh")), "/bin/sh");
        assert_eq!(callable(Cow::Borrowed("")), ".");
    }
}
