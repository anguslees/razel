//! Registries of Bazel modules.
//!
//! A registry is a directory of files, on an HTTP server or on the local filesystem:
//!
//! * `modules/NAME/VERSION/MODULE.bazel` is the `MODULE.bazel` file of a version of a module.
//! * `modules/NAME/VERSION/source.json` says where the sources of that version are.
//! * `modules/NAME/metadata.json` lists, among others, the versions that were yanked.
//! * `bazel_registry.json` configures the registry.
//!
//! See <https://bazel.build/external/registry>.

use super::{AttrValue, ModuleKey, RepoSpec, Version, repo_rules};
use crate::http_cache::HttpCache;
use anyhow::Context;
use base64::Engine;
use bytes::Bytes;
use indexmap::IndexMap;
use serde::Deserialize;
use sha2::Digest as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

/// The registry that Bazel uses unless `--registry` names others: the Bazel Central Registry.
pub(crate) const DEFAULT_REGISTRY: &str = "https://bcr.bazel.build/";

/// A registry of Bazel modules.
#[derive(Debug)]
pub(crate) struct Registry {
    /// The URL of the registry, as messages show it.
    url: String,
    /// The directory of a registry that is on the local filesystem.
    directory: Option<PathBuf>,
    http: Arc<dyn HttpCache>,
    config: OnceCell<Option<RegistryConfig>>,
}

/// `bazel_registry.json`.
#[derive(Debug, Default, Deserialize)]
struct RegistryConfig {
    /// Servers that have copies of the archives of the registry's modules.
    #[serde(default)]
    mirrors: Vec<String>,
    /// The directory that the paths of `local_path` sources are in.
    module_base_path: Option<String>,
}

/// `source.json`: where the sources of a version of a module are.
#[derive(Debug, Deserialize)]
struct SourceJson {
    #[serde(rename = "type")]
    kind: Option<String>,
    // An archive.
    url: Option<String>,
    #[serde(default)]
    mirror_urls: Vec<String>,
    integrity: Option<String>,
    #[serde(default)]
    strip_prefix: String,
    /// The integrity of each patch, by the name of its file in the registry.
    #[serde(default)]
    patches: IndexMap<String, String>,
    /// The integrity of each file to add to the sources, by its path.
    #[serde(default)]
    overlay: IndexMap<String, String>,
    #[serde(default)]
    patch_strip: i64,
    archive_type: Option<String>,
    // A Git repository.
    remote: Option<String>,
    commit: Option<String>,
    shallow_since: Option<String>,
    tag: Option<String>,
    #[serde(default)]
    init_submodules: bool,
    #[serde(default)]
    verbose: bool,
    // A local directory.
    path: Option<String>,
}

/// `metadata.json`, of which Bazel reads only the yanked versions.
#[derive(Debug, Default, Deserialize)]
struct MetadataJson {
    /// Why each yanked version was yanked.
    #[serde(default)]
    yanked_versions: HashMap<String, String>,
}

/// A `MODULE.bazel` file that a registry has.
#[derive(Clone, Debug)]
pub(crate) struct RegistryModuleFile {
    pub url: String,
    pub content: Bytes,
}

impl RegistryModuleFile {
    /// The checksum of the file, as repository rules take it.
    fn integrity(&self) -> String {
        let digest = sha2::Sha256::digest(&self.content);
        format!(
            "sha256-{}",
            base64::engine::general_purpose::STANDARD.encode(digest)
        )
    }
}

/// Joins the parts of a URL with slashes.
fn join_url(base: &str, parts: &[&str]) -> String {
    let mut url = base.to_owned();
    for part in parts {
        if !url.ends_with('/') {
            url.push('/');
        }
        url.push_str(part.trim_start_matches('/'));
    }
    url
}

/// Whether `byte` may be in the path of a URL as it is. Any other byte has to be escaped, as
/// `%` and its two hexadecimal digits. This is the syntax of Java's `URI`, which Bazel reads
/// registry URLs with: RFC 2396's, but that it lets every byte that isn't ASCII be.
fn is_url_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-_.!~*'():@&=+$,/;".contains(&byte) || !byte.is_ascii()
}

/// The path `path` as the path of a URL.
fn url_path(path: &Path) -> String {
    let mut url = String::new();
    for c in path.to_string_lossy().chars() {
        if c.is_ascii() && !is_url_path_byte(c as u8) {
            url.push_str(&format!("%{:02X}", c as u8));
        } else {
            url.push(c);
        }
    }
    url
}

/// Why a string isn't the path of a URL, and the index in the string of what is wrong.
type UrlPathError = (&'static str, usize);

/// The path that `path`, the path of a URL, stands for: `path` without its escapes.
fn decode_url_path(path: &str) -> Result<String, UrlPathError> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    // Where in `path` each byte of `decoded` is from.
    let mut sources = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        sources.push(index);
        if byte == b'%' {
            let escaped = bytes
                .get(index + 1..index + 3)
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|digits| u8::from_str_radix(digits, 16).ok())
                .ok_or(("Malformed escape pair", index))?;
            decoded.push(escaped);
            index += 3;
        } else if is_url_path_byte(byte) {
            decoded.push(byte);
            index += 1;
        } else {
            return Err(("Illegal character in path", index));
        }
    }
    String::from_utf8(decoded).map_err(|error| {
        let invalid = error.utf8_error().valid_up_to();
        ("Escaped bytes are not UTF-8", sources[invalid])
    })
}

/// The scheme of `url`, and what follows its colon, if `url` has a scheme.
fn split_scheme(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once(':')?;
    let mut bytes = scheme.bytes();
    let valid = bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte));
    valid.then_some((scheme, rest))
}

impl Registry {
    /// The registry at `url`, which is an `http`, `https` or `file` URL. In it, `%workspace%`
    /// stands for the directory of the workspace.
    ///
    /// Like any URL's, the path of a `file` URL has its special characters escaped: the
    /// directory `/my registry` is `file:///my%20registry`. The registry's URL stays as it was
    /// given, for messages and for the URLs of the registry's files.
    pub(crate) fn new(
        url: &str,
        workspace: &Path,
        http: Arc<dyn HttpCache>,
    ) -> anyhow::Result<Self> {
        // Bazel puts the workspace's path in the URL as it is, so that it rejects a workspace
        // whose path has a space.
        let given = url;
        let url = given.replace("%workspace%", &url_path(workspace));
        // These are Bazel's messages, which end with the URL that Bazel tried to read.
        let invalid =
            |reason: &str| anyhow::anyhow!("Invalid registry URL: {given}: {reason}: {url}");
        let Some((scheme, rest)) = split_scheme(&url) else {
            return Err(invalid(
                "Registry URL has no scheme -- supported schemes are: http://, https:// and \
                 file://",
            ));
        };
        let directory = match scheme {
            "http" | "https" => None,
            "file" => {
                // `file://HOST/PATH`, or `file:/PATH`.
                let (host, path) = match rest.strip_prefix("//") {
                    Some(rest) => rest.split_at(rest.find('/').unwrap_or(rest.len())),
                    None => ("", rest),
                };
                if !path.starts_with('/') {
                    return Err(invalid(
                        "Registry URL path is not valid -- did you mean to use file:///foo/bar \
                         or file:///c:/foo/bar for Windows?",
                    ));
                }
                if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                    return Err(invalid("Unsupported non-local file URL"));
                }
                let directory = decode_url_path(path).map_err(|(reason, index)| {
                    let index = url.len() - path.len() + index;
                    invalid(&format!("{reason} at index {index}"))
                })?;
                Some(PathBuf::from(directory))
            }
            _ => return Err(invalid("Unrecognized registry URL protocol")),
        };
        Ok(Self {
            url,
            directory,
            http,
            config: OnceCell::new(),
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// The file of the registry at `parts`, or `None` if the registry has no such file.
    async fn get(&self, parts: &[&str]) -> anyhow::Result<Option<(String, Bytes)>> {
        let url = join_url(&self.url, parts);
        let content = match &self.directory {
            Some(directory) => {
                let path = parts
                    .iter()
                    .fold(directory.clone(), |path, part| path.join(part));
                match tokio::fs::read(&path).await {
                    Ok(content) => Some(Bytes::from(content)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("failed to read {}", path.display()));
                    }
                }
            }
            None => self.http.get(&url).await?,
        };
        Ok(content.map(|content| (url, content)))
    }

    /// The JSON file of the registry at `parts`. Like Bazel, a blank file is no file.
    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        parts: &[&str],
    ) -> anyhow::Result<Option<T>> {
        let Some((url, content)) = self.get(parts).await? else {
            return Ok(None);
        };
        if content.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        serde_json::from_slice(&content)
            .map(Some)
            .with_context(|| format!("Unable to parse json at url {url}"))
    }

    async fn config(&self) -> anyhow::Result<Option<&RegistryConfig>> {
        self.config
            .get_or_try_init(|| self.get_json(&["bazel_registry.json"]))
            .await
            .map(Option::as_ref)
    }

    /// The URL of the `MODULE.bazel` file of the module `key`, whether or not the registry has
    /// that version of the module.
    pub(crate) fn module_file_url(&self, key: &ModuleKey) -> String {
        join_url(&self.url, &Self::module_file_parts(key))
    }

    fn module_file_parts(key: &ModuleKey) -> [&str; 4] {
        ["modules", &key.name, key.version.as_str(), "MODULE.bazel"]
    }

    /// The `MODULE.bazel` file of the module `key`, or `None` if the registry doesn't have that
    /// version of the module.
    pub(crate) async fn module_file(
        &self,
        key: &ModuleKey,
    ) -> anyhow::Result<Option<RegistryModuleFile>> {
        let file = self
            .get(&Self::module_file_parts(key))
            .await
            .with_context(|| format!("Error accessing registry {}", self.url))?;
        Ok(file.map(|(url, content)| RegistryModuleFile { url, content }))
    }

    /// Why each yanked version of the module `name` was yanked.
    pub(crate) async fn yanked_versions(
        &self,
        name: &str,
    ) -> anyhow::Result<HashMap<Version, String>> {
        let metadata: MetadataJson = self
            .get_json(&["modules", name, "metadata.json"])
            .await?
            .unwrap_or_default();
        Ok(metadata
            .yanked_versions
            .into_iter()
            .filter_map(|(version, reason)| Some((Version::parse(&version).ok()?, reason)))
            .collect())
    }

    /// How to define the repository of the module `key`, whose `MODULE.bazel` file is
    /// `module_file`.
    pub(crate) async fn repo_spec(
        &self,
        key: &ModuleKey,
        module_file: &RegistryModuleFile,
    ) -> anyhow::Result<RepoSpec> {
        let version = key.version.as_str();
        let source: SourceJson = self
            .get_json(&["modules", &key.name, version, "source.json"])
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Module {key}'s source.json not found in registry {}",
                    self.url
                )
            })?;

        let registry_file = |directory: &str, file: &str| {
            join_url(&self.url, &["modules", &key.name, version, directory, file])
        };
        let remote_patches = AttrValue::Dict(
            source
                .patches
                .iter()
                .map(|(file, integrity)| {
                    (
                        AttrValue::string(registry_file("patches", file)),
                        AttrValue::string(integrity),
                    )
                })
                .collect(),
        );
        let module_file_attributes = [
            (
                "remote_module_file_urls",
                AttrValue::strings([module_file.url.as_str()]),
            ),
            (
                "remote_module_file_integrity",
                AttrValue::string(module_file.integrity()),
            ),
        ];
        let spec = |bzl_file: &str, rule: &str, attributes: Vec<(&str, AttrValue)>| RepoSpec {
            bzl_file: bzl_file.to_owned(),
            rule: rule.to_owned(),
            attributes: attributes
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        };

        match source.kind.as_deref().unwrap_or("archive") {
            "archive" => {
                let url = source
                    .url
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Missing source URL for module {key}"))?;
                let integrity = source
                    .integrity
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Missing integrity for module {key}"))?;
                // The registry's mirrors come first, each with the host and the path of the URL.
                let mirrors = self
                    .config()
                    .await?
                    .map_or(&[][..], |config| &config.mirrors);
                let host_and_path = url.split_once("://").map_or(url, |(_, rest)| rest);
                let urls = mirrors
                    .iter()
                    .map(|mirror| join_url(mirror, &[host_and_path]))
                    .chain([url.to_owned()])
                    .chain(source.mirror_urls.iter().cloned());
                let overlay = |value: &dyn Fn(&str, &str) -> AttrValue| {
                    AttrValue::Dict(
                        source
                            .overlay
                            .iter()
                            .map(|(path, integrity)| {
                                (AttrValue::string(path), value(path, integrity))
                            })
                            .collect(),
                    )
                };
                let [module_file_urls, module_file_integrity] = module_file_attributes;
                let mut attributes = vec![
                    ("urls", AttrValue::strings(urls)),
                    ("integrity", AttrValue::string(integrity)),
                    ("strip_prefix", AttrValue::string(&source.strip_prefix)),
                    ("remote_patches", remote_patches),
                    (
                        "remote_file_urls",
                        overlay(&|path, _| AttrValue::strings([registry_file("overlay", path)])),
                    ),
                    (
                        "remote_file_integrity",
                        overlay(&|_, integrity| AttrValue::string(integrity)),
                    ),
                    module_file_urls,
                    module_file_integrity,
                    ("remote_patch_strip", AttrValue::Int(source.patch_strip)),
                ];
                if let Some(archive_type) = source.archive_type.filter(|kind| !kind.is_empty()) {
                    attributes.push(("type", AttrValue::String(archive_type)));
                }
                Ok(spec(
                    repo_rules::HTTP_BZL,
                    repo_rules::HTTP_ARCHIVE,
                    attributes,
                ))
            }
            "git_repository" => {
                let mut attributes = Vec::new();
                for (name, value) in [
                    ("remote", &source.remote),
                    ("commit", &source.commit),
                    ("shallow_since", &source.shallow_since),
                    ("tag", &source.tag),
                ] {
                    if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                        attributes.push((name, AttrValue::string(value)));
                    }
                }
                attributes.extend([
                    ("init_submodules", AttrValue::Bool(source.init_submodules)),
                    (
                        "recursive_init_submodules",
                        AttrValue::Bool(source.init_submodules),
                    ),
                    ("verbose", AttrValue::Bool(source.verbose)),
                ]);
                if !source.strip_prefix.is_empty() {
                    attributes.push(("strip_prefix", AttrValue::string(&source.strip_prefix)));
                }
                attributes.extend(module_file_attributes);
                if !source.patches.is_empty() {
                    attributes.push(("remote_patches", remote_patches));
                }
                attributes.push(("remote_patch_strip", AttrValue::Int(source.patch_strip)));
                Ok(spec(
                    repo_rules::GIT_BZL,
                    repo_rules::GIT_REPOSITORY,
                    attributes,
                ))
            }
            "local_path" => {
                let path = source.path.as_deref().unwrap_or_default();
                let path = if Path::new(path).is_absolute() {
                    PathBuf::from(path)
                } else {
                    // The path is in the registry's `module_base_path`, which is in the
                    // registry's directory unless it is absolute.
                    let base = self
                        .config()
                        .await?
                        .and_then(|config| config.module_base_path.as_deref())
                        .unwrap_or_default();
                    let base = match (&self.directory, Path::new(base).is_absolute()) {
                        (_, true) => PathBuf::from(base),
                        (Some(directory), false) => directory.join(base),
                        (None, false) => {
                            anyhow::bail!("Provided non local registry for module {key}")
                        }
                    };
                    base.join(path)
                };
                Ok(spec(
                    repo_rules::LOCAL_BZL,
                    repo_rules::LOCAL_REPOSITORY,
                    vec![("path", AttrValue::string(path.to_string_lossy()))],
                ))
            }
            kind => anyhow::bail!("Invalid source type \"{kind}\" for module {key}"),
        }
    }
}

/// The registries that a resolution reads, each made when it is first asked for.
#[derive(Debug)]
pub(crate) struct Registries {
    workspace: PathBuf,
    http: Arc<dyn HttpCache>,
    registries: Mutex<HashMap<String, Arc<Registry>>>,
}

impl Registries {
    pub(crate) fn new(workspace: &Path, http: Arc<dyn HttpCache>) -> Self {
        Self {
            workspace: workspace.to_owned(),
            http,
            registries: Mutex::default(),
        }
    }

    pub(crate) fn get(&self, url: &str) -> anyhow::Result<Arc<Registry>> {
        let mut registries = self.registries.lock().unwrap();
        if let Some(registry) = registries.get(url) {
            return Ok(registry.clone());
        }
        let registry = Arc::new(Registry::new(url, &self.workspace, self.http.clone())?);
        registries.insert(url.to_owned(), registry.clone());
        Ok(registry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_cache::testing::FakeHttp;
    use assert_fs::prelude::*;

    fn key(name: &str, version: &str) -> ModuleKey {
        ModuleKey::new(name, Version::parse(version).unwrap())
    }

    fn registry<'a>(
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> (Registry, Arc<FakeHttp>) {
        let http = Arc::new(FakeHttp::new(files));
        let registry =
            Registry::new("https://registry.example/", Path::new("/ws"), http.clone()).unwrap();
        (registry, http)
    }

    #[tokio::test]
    async fn reads_module_files() {
        let (registry, http) = registry([(
            "https://registry.example/modules/foo/1.0/MODULE.bazel",
            "module(name = 'foo', version = '1.0')",
        )]);
        assert_eq!(registry.url(), "https://registry.example/");

        // The version in the URL is without its build metadata.
        let file = registry
            .module_file(&key("foo", "1.0+build"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            file.url,
            "https://registry.example/modules/foo/1.0/MODULE.bazel"
        );
        assert_eq!(file.content, "module(name = 'foo', version = '1.0')");
        assert!(
            registry
                .module_file(&key("foo", "2.0"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            registry.module_file_url(&key("foo", "2.0+build")),
            "https://registry.example/modules/foo/2.0/MODULE.bazel"
        );
        assert_eq!(
            http.requests(),
            [
                "https://registry.example/modules/foo/1.0/MODULE.bazel",
                "https://registry.example/modules/foo/2.0/MODULE.bazel",
            ]
        );
    }

    #[tokio::test]
    async fn archive_sources_are_http_archives() {
        let (registry, http) = registry([
            (
                "https://registry.example/modules/foo/1.0/source.json",
                r#"{
                    "url": "https://github.com/foo/foo/releases/download/1.0/foo.tar.gz?x=1",
                    "mirror_urls": ["https://backup.example/foo.tar.gz"],
                    "integrity": "sha256-source",
                    "strip_prefix": "foo-1.0",
                    "patches": {"b.patch": "sha256-b", "a.patch": "sha256-a"},
                    "overlay": {"BUILD.bazel": "sha256-build"},
                    "patch_strip": 1,
                    "archive_type": "tar.gz",
                    "docs_url": "ignored"
                }"#,
            ),
            (
                "https://registry.example/bazel_registry.json",
                r#"{"mirrors": ["https://mirror.example/", "https://other.example/cache"]}"#,
            ),
        ]);
        let module_file = RegistryModuleFile {
            url: "https://registry.example/modules/foo/1.0/MODULE.bazel".to_owned(),
            content: Bytes::from_static(b"hello"),
        };
        let spec = registry
            .repo_spec(&key("foo", "1.0"), &module_file)
            .await
            .unwrap();
        assert_eq!(
            spec.bzl_file,
            "@@bazel_tools//tools/build_defs/repo:http.bzl"
        );
        assert_eq!(spec.rule, "http_archive");
        let attributes = spec
            .attributes
            .iter()
            .map(|(name, value)| format!("{name} = {value}"))
            .collect::<Vec<_>>();
        assert_eq!(
            attributes,
            [
                r#"urls = ["https://mirror.example/github.com/foo/foo/releases/download/1.0/foo.tar.gz?x=1", "https://other.example/cache/github.com/foo/foo/releases/download/1.0/foo.tar.gz?x=1", "https://github.com/foo/foo/releases/download/1.0/foo.tar.gz?x=1", "https://backup.example/foo.tar.gz"]"#,
                r#"integrity = "sha256-source""#,
                r#"strip_prefix = "foo-1.0""#,
                r#"remote_patches = {"https://registry.example/modules/foo/1.0/patches/b.patch": "sha256-b", "https://registry.example/modules/foo/1.0/patches/a.patch": "sha256-a"}"#,
                r#"remote_file_urls = {"BUILD.bazel": ["https://registry.example/modules/foo/1.0/overlay/BUILD.bazel"]}"#,
                r#"remote_file_integrity = {"BUILD.bazel": "sha256-build"}"#,
                r#"remote_module_file_urls = ["https://registry.example/modules/foo/1.0/MODULE.bazel"]"#,
                // The SHA-256 of `hello`.
                r#"remote_module_file_integrity = "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=""#,
                "remote_patch_strip = 1",
                r#"type = "tar.gz""#,
            ]
        );

        // The registry's configuration is read once.
        registry
            .repo_spec(&key("foo", "1.0"), &module_file)
            .await
            .unwrap();
        let config_requests = http
            .requests()
            .iter()
            .filter(|url| url.ends_with("bazel_registry.json"))
            .count();
        assert_eq!(config_requests, 1);
    }

    #[tokio::test]
    async fn minimal_archive_source() {
        let (registry, _) = registry([(
            "https://registry.example/modules/foo/1.0/source.json",
            r#"{"url": "https://example.com/foo.zip", "integrity": "sha256-x"}"#,
        )]);
        let module_file = RegistryModuleFile {
            url: "u".to_owned(),
            content: Bytes::new(),
        };
        let spec = registry
            .repo_spec(&key("foo", "1.0"), &module_file)
            .await
            .unwrap();
        assert_eq!(
            spec.attribute("urls"),
            Some(&AttrValue::strings(["https://example.com/foo.zip"]))
        );
        assert_eq!(spec.attribute("strip_prefix"), Some(&AttrValue::string("")));
        assert_eq!(
            spec.attribute("remote_patches"),
            Some(&AttrValue::Dict(Vec::new()))
        );
        assert_eq!(
            spec.attribute("remote_patch_strip"),
            Some(&AttrValue::Int(0))
        );
        assert_eq!(spec.attribute("type"), None);
    }

    #[tokio::test]
    async fn git_sources_are_git_repositories() {
        let (registry, _) = registry([(
            "https://registry.example/modules/foo/1.0/source.json",
            r#"{
                "type": "git_repository",
                "remote": "https://example.com/foo.git",
                "commit": "abc",
                "init_submodules": true,
                "patches": {"a.patch": "sha256-a"}
            }"#,
        )]);
        let module_file = RegistryModuleFile {
            url: "u".to_owned(),
            content: Bytes::new(),
        };
        let spec = registry
            .repo_spec(&key("foo", "1.0"), &module_file)
            .await
            .unwrap();
        assert_eq!(
            spec.bzl_file,
            "@@bazel_tools//tools/build_defs/repo:git.bzl"
        );
        assert_eq!(spec.rule, "git_repository");
        assert_eq!(
            spec.attributes
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [
                "remote",
                "commit",
                "init_submodules",
                "recursive_init_submodules",
                "verbose",
                "remote_module_file_urls",
                "remote_module_file_integrity",
                "remote_patches",
                "remote_patch_strip",
            ]
        );
        assert_eq!(
            spec.attribute("recursive_init_submodules"),
            Some(&AttrValue::Bool(true))
        );
        assert_eq!(spec.attribute("verbose"), Some(&AttrValue::Bool(false)));
    }

    #[tokio::test]
    async fn reports_bad_sources() {
        let module_file = RegistryModuleFile {
            url: "u".to_owned(),
            content: Bytes::new(),
        };
        for (source, message) in [
            (
                None,
                "Module foo@1.0's source.json not found in registry https://registry.example/",
            ),
            (
                Some(r#"{"integrity": "x"}"#),
                "Missing source URL for module foo@1.0",
            ),
            (
                Some(r#"{"url": "https://e.com/a"}"#),
                "Missing integrity for module foo@1.0",
            ),
            (
                Some(r#"{"type": "svn"}"#),
                "Invalid source type \"svn\" for module foo@1.0",
            ),
            (
                Some("{"),
                "Unable to parse json at url https://registry.example/modules/foo/1.0/source.json",
            ),
            (
                Some(r#"{"type": "local_path", "path": "foo"}"#),
                "Provided non local registry for module foo@1.0",
            ),
        ] {
            let (registry, _) = registry(source.map(|source| {
                (
                    "https://registry.example/modules/foo/1.0/source.json",
                    source,
                )
            }));
            let error = registry
                .repo_spec(&key("foo", "1.0"), &module_file)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
    }

    #[tokio::test]
    async fn reads_yanked_versions() {
        let (registry, _) = registry([
            (
                "https://registry.example/modules/foo/metadata.json",
                r#"{
                    "homepage": "https://example.com",
                    "versions": ["1.0", "1.1"],
                    "yanked_versions": {"1.0": "it is broken", "not a version!": "skipped"}
                }"#,
            ),
            (
                "https://registry.example/modules/blank/metadata.json",
                " \n",
            ),
            (
                "https://registry.example/modules/none/metadata.json",
                r#"{"versions": []}"#,
            ),
        ]);
        let yanked = registry.yanked_versions("foo").await.unwrap();
        assert_eq!(yanked.len(), 1);
        assert_eq!(yanked[&Version::parse("1.0").unwrap()], "it is broken");
        for name in ["blank", "none", "missing"] {
            assert!(
                registry.yanked_versions(name).await.unwrap().is_empty(),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn reads_registries_on_the_local_filesystem() {
        let temp = assert_fs::TempDir::new().unwrap();
        temp.child("registry/modules/foo/1.0/MODULE.bazel")
            .write_str("module(name = 'foo')")
            .unwrap();
        temp.child("registry/modules/foo/1.0/source.json")
            .write_str(r#"{"type": "local_path", "path": "foo"}"#)
            .unwrap();
        temp.child("registry/modules/abs/1.0/source.json")
            .write_str(r#"{"type": "local_path", "path": "/elsewhere/abs"}"#)
            .unwrap();
        temp.child("registry/bazel_registry.json")
            .write_str(r#"{"module_base_path": "sources"}"#)
            .unwrap();

        // `%workspace%` is the directory of the workspace.
        let http = Arc::new(FakeHttp::default());
        let registry =
            Registry::new("file://%workspace%/registry", temp.path(), http.clone()).unwrap();
        let root = temp.path().display();
        assert_eq!(registry.url(), format!("file://{root}/registry"));

        let file = registry
            .module_file(&key("foo", "1.0"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            file.url,
            format!("file://{root}/registry/modules/foo/1.0/MODULE.bazel")
        );
        assert_eq!(file.content, "module(name = 'foo')");
        assert!(
            registry
                .module_file(&key("foo", "2.0"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(registry.yanked_versions("foo").await.unwrap().is_empty());

        let spec = registry.repo_spec(&key("foo", "1.0"), &file).await.unwrap();
        assert_eq!(spec.rule, "local_repository");
        assert_eq!(
            spec.attribute("path"),
            Some(&AttrValue::string(format!("{root}/registry/sources/foo")))
        );
        let spec = registry.repo_spec(&key("abs", "1.0"), &file).await.unwrap();
        assert_eq!(
            spec.attribute("path"),
            Some(&AttrValue::string("/elsewhere/abs"))
        );
        assert!(http.requests().is_empty());
    }

    #[tokio::test]
    async fn file_urls_have_their_paths_escaped() {
        let temp = assert_fs::TempDir::new().unwrap();
        temp.child("my registry/modules/foo/1.0/MODULE.bazel")
            .write_str("module(name = 'foo')")
            .unwrap();
        temp.child("my registry/modules/foo/1.0/source.json")
            .write_str(r#"{"type": "local_path", "path": "foo"}"#)
            .unwrap();
        temp.child("my registry/bazel_registry.json")
            .write_str(r#"{"module_base_path": "sources"}"#)
            .unwrap();
        let root = temp.path().display().to_string();
        let http: Arc<dyn HttpCache> = Arc::new(FakeHttp::default());

        // Like Bazel, the directory is the path without its escapes, and the URLs keep them.
        for url in [
            format!("file://{root}/my%20registry"),
            format!("file://{root}/%6dy%20registry/"),
            format!("file://localhost{root}/my%20registry"),
            format!("file://LOCALHOST{root}/my%20registry"),
            format!("file:{root}/my%20registry"),
        ] {
            let registry = Registry::new(&url, Path::new("/ws"), http.clone()).unwrap();
            assert_eq!(registry.url(), url);
            let file = registry
                .module_file(&key("foo", "1.0"))
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{url} has no foo@1.0"));
            let slash = if url.ends_with('/') { "" } else { "/" };
            assert_eq!(
                file.url,
                format!("{url}{slash}modules/foo/1.0/MODULE.bazel")
            );
            assert_eq!(file.content, "module(name = 'foo')");
            let spec = registry.repo_spec(&key("foo", "1.0"), &file).await.unwrap();
            assert_eq!(
                spec.attribute("path"),
                Some(&AttrValue::string(format!(
                    "{root}/my registry/sources/foo"
                )))
            );
        }

        // An escape isn't a path of its own: this is no directory.
        let url = format!("file://{root}/my%2520registry");
        let registry = Registry::new(&url, Path::new("/ws"), http).unwrap();
        let file = registry.module_file(&key("foo", "1.0")).await.unwrap();
        assert!(file.is_none());
    }

    #[tokio::test]
    async fn workspace_in_a_url_is_escaped() {
        // Bazel rejects `%workspace%` in a workspace with such a path.
        let temp = assert_fs::TempDir::new().unwrap();
        let workspace = temp.child("my ws/100%/caf\u{e9} [a]#?");
        workspace
            .child("registry/modules/foo/1.0/MODULE.bazel")
            .write_str("module(name = 'foo')")
            .unwrap();
        let http: Arc<dyn HttpCache> = Arc::new(FakeHttp::default());
        let registry =
            Registry::new("file://%workspace%/registry", workspace.path(), http).unwrap();
        assert_eq!(
            registry.url(),
            format!(
                "file://{}/my%20ws/100%25/caf\u{e9}%20%5Ba%5D%23%3F/registry",
                temp.path().display()
            )
        );
        let file = registry.module_file(&key("foo", "1.0")).await.unwrap();
        assert_eq!(file.unwrap().content, "module(name = 'foo')");
    }

    #[test]
    fn url_paths_are_escaped_and_unescaped() {
        for (path, url) in [
            ("/plain/path-1_2.3", "/plain/path-1_2.3"),
            ("/a b", "/a%20b"),
            ("/100%", "/100%25"),
            // Like in Bazel, a plus is a plus.
            ("/a+b", "/a+b"),
            ("/~user/(x)!*';:@&=$,", "/~user/(x)!*';:@&=$,"),
            (
                "/q?f#[]{}|\\^`\"<>",
                "/q%3Ff%23%5B%5D%7B%7D%7C%5C%5E%60%22%3C%3E",
            ),
            ("/caf\u{e9}/\u{65e5}\u{672c}", "/caf\u{e9}/\u{65e5}\u{672c}"),
            ("/tab\there", "/tab%09here"),
        ] {
            assert_eq!(url_path(Path::new(path)), url, "{path}");
            assert_eq!(decode_url_path(url).as_deref(), Ok(path), "{url}");
        }
        // Any byte may be escaped, in either case.
        assert_eq!(decode_url_path("/%41%2f%2Fb").as_deref(), Ok("/A//b"));
        assert_eq!(decode_url_path("/caf%C3%A9").as_deref(), Ok("/caf\u{e9}"));
        assert_eq!(decode_url_path("").as_deref(), Ok(""));

        for (url, error) in [
            ("/a b", ("Illegal character in path", 2)),
            ("/a?b", ("Illegal character in path", 2)),
            ("/a#b", ("Illegal character in path", 2)),
            ("/a[b", ("Illegal character in path", 2)),
            ("/a%zzb", ("Malformed escape pair", 2)),
            ("/a%2", ("Malformed escape pair", 2)),
            ("/a%", ("Malformed escape pair", 2)),
            ("/a%+1", ("Malformed escape pair", 2)),
            ("/ab%FF", ("Escaped bytes are not UTF-8", 3)),
            ("/%41%C3%A9%C3(", ("Escaped bytes are not UTF-8", 10)),
        ] {
            assert_eq!(decode_url_path(url), Err(error), "{url}");
        }
    }

    #[test]
    fn rejects_bad_registry_urls() {
        let http: Arc<dyn HttpCache> = Arc::new(FakeHttp::default());
        let no_path = "Registry URL path is not valid -- did you mean to use file:///foo/bar or \
                       file:///c:/foo/bar for Windows?";
        // These are the messages of Bazel 9.3.3, but for the last three, which it accepts or
        // rejects later.
        for (url, reason) in [
            (
                "registry.example",
                "Registry URL has no scheme -- supported schemes are: http://, https:// and \
                 file://",
            ),
            ("/registry", "Registry URL has no scheme"),
            (
                "ftp://registry.example",
                "Unrecognized registry URL protocol",
            ),
            ("FILE:///registry", "Unrecognized registry URL protocol"),
            ("file:relative", no_path),
            ("file://", no_path),
            ("file://localhost", no_path),
            (
                "file:///my registry",
                "Illegal character in path at index 10",
            ),
            (
                "file:///my[registry",
                "Illegal character in path at index 10",
            ),
            ("file:///my%zzregistry", "Malformed escape pair at index 10"),
            ("file://localhost/a/%", "Malformed escape pair at index 19"),
            ("file:/a b", "Illegal character in path at index 7"),
            ("file://relative/path", "Unsupported non-local file URL"),
            (
                "file:///registry?x=1",
                "Illegal character in path at index 16",
            ),
            (
                "file:///registry%FF",
                "Escaped bytes are not UTF-8 at index 16",
            ),
        ] {
            let error = Registry::new(url, Path::new("/ws"), http.clone()).unwrap_err();
            let error = error.to_string();
            assert!(
                error.starts_with(&format!("Invalid registry URL: {url}: {reason}"))
                    && error.ends_with(&format!(": {url}")),
                "{error}"
            );
        }

        // The message ends with the URL that was read, in which the workspace is.
        let error =
            Registry::new("file://%workspace%/a b", Path::new("/my ws"), http.clone()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid registry URL: file://%workspace%/a b: Illegal character in path at index \
             17: file:///my%20ws/a b"
        );

        // Only the path of a `file` URL is read here.
        for url in ["https://registry.example/a b", "http://[::1]:8080/r?x#y"] {
            let registry = Registry::new(url, Path::new("/ws"), http.clone()).unwrap();
            assert_eq!(registry.url(), url);
        }
    }

    #[test]
    fn registries_are_made_once() {
        let registries = Registries::new(Path::new("/ws"), Arc::new(FakeHttp::default()));
        let first = registries.get("https://a.example").unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &registries.get("https://a.example").unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &first,
            &registries.get("https://b.example").unwrap()
        ));
        assert!(registries.get("nope").is_err());
    }

    #[test]
    fn joins_urls() {
        assert_eq!(
            join_url("https://a.example/", &["b", "c.json"]),
            "https://a.example/b/c.json"
        );
        assert_eq!(
            join_url("https://a.example", &["b", "c.json"]),
            "https://a.example/b/c.json"
        );
        assert_eq!(
            join_url("https://a.example/x", &["/b"]),
            "https://a.example/x/b"
        );
    }
}
