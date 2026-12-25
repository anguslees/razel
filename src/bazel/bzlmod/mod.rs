//! Bazel modules: resolution of the modules that a workspace depends on.
//!
//! A module is a project with a `MODULE.bazel` file, which gives its name, its version and the
//! modules it depends on. Registries have the `MODULE.bazel` file of each version of a module,
//! and say where its sources are. Resolution reads these files from the root module down, then
//! selects one version of each module. Each module that remains is a repository.
//!
//! Resolution only reads this metadata. It doesn't fetch any repository.
//!
//! * [`module_file`] evaluates a `MODULE.bazel` file.
//! * [`registry`] reads registries.
//! * [`resolution`] discovers the modules and selects their versions.
//! * [`graph`] is the result: the modules, and how their repositories are named.
//!
//! See <https://bazel.build/external/module>.

use std::fmt;

pub(crate) mod graph;
pub(crate) mod module_file;
pub(crate) mod registry;
pub(crate) mod resolution;
pub(crate) mod version;

pub(crate) use graph::ModuleGraph;
pub(crate) use version::Version;

/// The version of Bazel that razel is compatible with: the Bazel release that razel's
/// `@bazel_tools` is from. It is the version that modules check their `bazel_compatibility`
/// against.
pub(crate) const BAZEL_VERSION: &str = crate::bazel::bazel_tools::BAZEL_VERSION;

/// The module that Bazel has built in. Every other module depends on it without declaring it.
///
/// Like Bazel's, it isn't from a registry, so it has no version: its files, with its
/// `MODULE.bazel` file among them, are those of the Bazel release that razel is compatible
/// with, which razel embeds. See [`crate::bazel::bazel_tools`].
pub(crate) const BAZEL_TOOLS: &str = "bazel_tools";

/// Identifies a module in the dependency graph: a version of a module.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleKey {
    pub name: String,
    pub version: Version,
}

impl ModuleKey {
    /// The key of the root module, whatever name and version it declares.
    pub const ROOT: ModuleKey = ModuleKey {
        name: String::new(),
        version: Version::EMPTY,
    };

    /// The key of [`BAZEL_TOOLS`], the module that Bazel has built in.
    pub fn bazel_tools() -> Self {
        Self::new(BAZEL_TOOLS, Version::EMPTY)
    }

    pub fn new(name: impl Into<String>, version: Version) -> Self {
        Self {
            name: name.into(),
            version,
        }
    }

    pub fn is_root(&self) -> bool {
        self.name.is_empty()
    }

    /// The canonical name of the repository of this module.
    ///
    /// It has the module's version only if the dependency graph has several versions of the
    /// module, which takes a `multiple_version_override`.
    pub fn canonical_repo_name(&self, with_version: bool) -> String {
        // Bazel gives these modules repositories of the same name.
        if self.name == BAZEL_TOOLS || self.name == "platforms" {
            return self.name.clone();
        }
        if self.is_root() {
            return String::new();
        }
        if with_version {
            format!("{}+{}", self.name, self.version)
        } else {
            format!("{}+", self.name)
        }
    }
}

impl fmt::Display for ModuleKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_root() {
            formatter.write_str("<root>")
        } else {
            write!(formatter, "{}@{}", self.name, self.version.or_underscore())
        }
    }
}

/// A module that another module asks for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DepSpec {
    pub name: String,
    pub version: Version,
}

impl DepSpec {
    pub fn key(&self) -> ModuleKey {
        ModuleKey::new(self.name.clone(), self.version.clone())
    }
}

/// The value of an attribute of a repository rule or of a module extension's tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrValue {
    None,
    Bool(bool),
    Int(i64),
    String(String),
    List(Vec<AttrValue>),
    /// The entries in their order.
    Dict(Vec<(AttrValue, AttrValue)>),
}

impl AttrValue {
    pub fn string(value: impl Into<String>) -> Self {
        Self::String(value.into())
    }

    pub fn strings<S: Into<String>>(values: impl IntoIterator<Item = S>) -> Self {
        Self::List(values.into_iter().map(Self::string).collect())
    }
}

/// Formats the value as Starlark's `repr()` does.
impl fmt::Display for AttrValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => formatter.write_str("None"),
            Self::Bool(true) => formatter.write_str("True"),
            Self::Bool(false) => formatter.write_str("False"),
            Self::Int(value) => write!(formatter, "{value}"),
            Self::String(value) => {
                formatter.write_str("\"")?;
                for c in value.chars() {
                    match c {
                        '"' => formatter.write_str("\\\"")?,
                        '\\' => formatter.write_str("\\\\")?,
                        '\n' => formatter.write_str("\\n")?,
                        '\r' => formatter.write_str("\\r")?,
                        '\t' => formatter.write_str("\\t")?,
                        c if c < ' ' => write!(formatter, "\\x{:02x}", c as u32)?,
                        c => write!(formatter, "{c}")?,
                    }
                }
                formatter.write_str("\"")
            }
            Self::List(values) => {
                formatter.write_str("[")?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{value}")?;
                }
                formatter.write_str("]")
            }
            Self::Dict(entries) => {
                formatter.write_str("{")?;
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{key}: {value}")?;
                }
                formatter.write_str("}")
            }
        }
    }
}

/// How to define a repository: a repository rule and its attributes, without the name.
///
/// Fetching the repository takes running the rule, which razel can't do yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSpec {
    /// The canonical label of the `.bzl` file that defines the rule.
    pub bzl_file: String,
    pub rule: String,
    /// The attributes in the order that Bazel shows them.
    pub attributes: Vec<(String, AttrValue)>,
}

impl RepoSpec {
    pub fn attribute(&self, name: &str) -> Option<&AttrValue> {
        self.attributes
            .iter()
            .find(|(attribute, _)| attribute == name)
            .map(|(_, value)| value)
    }
}

/// Bazel's repository rules, which registries and overrides use.
pub(crate) mod repo_rules {
    pub(crate) const HTTP_BZL: &str = "@@bazel_tools//tools/build_defs/repo:http.bzl";
    pub(crate) const GIT_BZL: &str = "@@bazel_tools//tools/build_defs/repo:git.bzl";
    pub(crate) const LOCAL_BZL: &str = "@@bazel_tools//tools/build_defs/repo:local.bzl";
    pub(crate) const HTTP_ARCHIVE: &str = "http_archive";
    pub(crate) const GIT_REPOSITORY: &str = "git_repository";
    pub(crate) const LOCAL_REPOSITORY: &str = "local_repository";
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str, version: &str) -> ModuleKey {
        ModuleKey::new(name, Version::parse(version).unwrap())
    }

    #[test]
    fn module_keys_display_like_bazel() {
        assert_eq!(ModuleKey::ROOT.to_string(), "<root>");
        assert_eq!(key("rules_cc", "0.2.25").to_string(), "rules_cc@0.2.25");
        assert_eq!(key("bazel_tools", "").to_string(), "bazel_tools@_");
        assert_eq!(key("zlib", "1.3.1+build").to_string(), "zlib@1.3.1");
    }

    #[test]
    fn module_keys_order_by_name_then_version() {
        let mut keys = [
            key("b", "1.0"),
            key("a", ""),
            key("a", "1.10"),
            ModuleKey::ROOT,
            key("a", "1.9"),
        ];
        keys.sort();
        assert_eq!(
            keys.map(|key| key.to_string()),
            ["<root>", "a@1.9", "a@1.10", "a@_", "b@1.0"]
        );
    }

    #[test]
    fn canonical_repo_names() {
        assert_eq!(ModuleKey::ROOT.canonical_repo_name(false), "");
        assert_eq!(
            key("rules_cc", "0.2.25").canonical_repo_name(false),
            "rules_cc+"
        );
        assert_eq!(
            key("rules_cc", "0.2.25").canonical_repo_name(true),
            "rules_cc+0.2.25"
        );
        assert_eq!(key("local", "").canonical_repo_name(false), "local+");
        for with_version in [false, true] {
            assert_eq!(
                key("platforms", "1.1.0").canonical_repo_name(with_version),
                "platforms"
            );
            assert_eq!(
                key("bazel_tools", "").canonical_repo_name(with_version),
                "bazel_tools"
            );
        }
    }

    #[test]
    fn attribute_values_display_as_starlark() {
        let value = AttrValue::Dict(vec![
            (AttrValue::string("urls"), AttrValue::strings(["a", "b"])),
            (AttrValue::string("strip"), AttrValue::Int(1)),
            (AttrValue::string("flag"), AttrValue::Bool(true)),
            (AttrValue::string("none"), AttrValue::None),
            (AttrValue::string("empty"), AttrValue::Dict(Vec::new())),
        ]);
        assert_eq!(
            value.to_string(),
            r#"{"urls": ["a", "b"], "strip": 1, "flag": True, "none": None, "empty": {}}"#
        );
        assert_eq!(
            AttrValue::string("quote \" slash \\ line\n tab\t bell\u{7}").to_string(),
            r#""quote \" slash \\ line\n tab\t bell\x07""#
        );
        assert_eq!(AttrValue::List(Vec::new()).to_string(), "[]");
        assert_eq!(AttrValue::Bool(false).to_string(), "False");
    }

    #[test]
    fn bazel_tools_has_no_version() {
        let key = ModuleKey::bazel_tools();
        assert_eq!(key.to_string(), "bazel_tools@_");
        assert!(!key.is_root());
    }

    /// `.bazelversion` is the Bazel that razel's own tests compare it with.
    #[cfg(not(bazel))]
    #[test]
    fn bazel_version_matches_bazelversion_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/.bazelversion");
        assert_eq!(std::fs::read_to_string(path).unwrap().trim(), BAZEL_VERSION);
    }
}
