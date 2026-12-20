//! `@bazel_tools`, the repo of tools that Bazel embeds in its binary.
//!
//! Every module sees `@bazel_tools`, whose canonical name is `@@bazel_tools`, without depending on
//! it. Bazel assembles the repo from its own sources when Bazel is built, and extracts it from its
//! binary into its install base, as `embedded_tools`. Likewise, razel embeds the text files of
//! that tree in its binary: `third_party/bazel_tools/update.py` vendors them from a Bazel release
//! into `third_party/bazel_tools/embedded_tools`, applies razel's patches, and generates
//! [`files`], which lists them. They cost no file I/O, and each is only parsed once it is loaded.
//!
//! `@bazel_tools` is also the module `bazel_tools`, which Bazel has built in: no registry has it,
//! and it has no version. Its `MODULE.bazel` file is one of the embedded files, so module
//! resolution reads it from here, like the file of any other module.

use crate::bazel::bzlmod::module_file::{ModuleFile, eval_bazel_tools_module_file};
use crate::bazel::label::{ApparentRepo, BAZEL_TOOLS_REPO, CanonicalRepo};
use crate::bazel::package::{
    BoxFileStore, Digest, DigestFunction, DirEntry, DynFileStore, File, FileStore,
    TypeErasingFileStore,
};
use crate::bazel::repo::Repository;
use crate::workspace::Workspace;
use futures::future::{BoxFuture, FutureExt, ready};
use std::io;
use std::sync::Arc;

/// Embeds vendored files, given their paths in `@bazel_tools`.
macro_rules! embedded_files {
    ($($path:literal),* $(,)?) => {
        &[$((
            $path,
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/third_party/bazel_tools/embedded_tools/",
                $path
            )),
        )),*]
    };
}

mod files;

/// Files, as (path, contents) pairs sorted by path.
type Files = &'static [(&'static str, &'static str)];

const _: () = assert!(
    is_sorted(files::FILES),
    "@bazel_tools files must be sorted by path"
);

const fn is_sorted(files: Files) -> bool {
    let mut index = 1;
    while index < files.len() {
        if !precedes(files[index - 1].0.as_bytes(), files[index].0.as_bytes()) {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether `left` sorts strictly before `right`, like `left < right`, which is not `const`.
const fn precedes(left: &[u8], right: &[u8]) -> bool {
    let mut index = 0;
    while index < left.len() && index < right.len() {
        if left[index] != right[index] {
            return left[index] < right[index];
        }
        index += 1;
    }
    left.len() < right.len()
}

/// The Bazel release that `@bazel_tools` is from. It is the version of Bazel that razel is
/// compatible with, so that the tools are those of the Bazel that razel behaves like.
pub(crate) const BAZEL_VERSION: &str = files::BAZEL_VERSION;

/// The files of `@bazel_tools`.
pub(crate) fn files() -> BoxFileStore<'static> {
    Arc::from(DynFileStore::new_box(Box::new(TypeErasingFileStore(
        EmbeddedFileStore::new(files::FILES),
    ))))
}

/// What the `MODULE.bazel` file of `@bazel_tools` declares.
pub(crate) async fn module_file() -> anyhow::Result<Arc<ModuleFile>> {
    eval_bazel_tools_module_file(&files()).await.map(Arc::new)
}

/// `@bazel_tools`, which razel provides itself rather than fetching.
///
/// It sees the repositories of the modules that its `MODULE.bazel` file depends on, as the
/// workspace's modules name them. It doesn't see the repositories that module extensions define
/// for it, like `@local_config_xcode`: razel doesn't support module extensions yet, and their
/// names depend on the extensions that the modules before `bazel_tools` use.
pub(crate) async fn repository(workspace: &Workspace) -> anyhow::Result<Repository<'static>> {
    let module = module_file().await?;
    let mapping = workspace.bazel_tools_repo_mapping(&module).await?;
    let mut repo_mapping = std::collections::HashMap::with_capacity(mapping.len());
    for (apparent, canonical) in mapping {
        let canonical = CanonicalRepo::new(canonical);
        workspace.add_unavailable_repository(&canonical);
        repo_mapping.insert(ApparentRepo::new(apparent), canonical);
    }
    Ok(Repository::builtin(
        ApparentRepo::new(module.repo_name.clone()),
        BAZEL_TOOLS_REPO,
        repo_mapping,
        files(),
    ))
}

/// Files embedded in razel's binary.
#[derive(Debug, Clone, Copy)]
struct EmbeddedFileStore {
    files: Files,
}

impl EmbeddedFileStore {
    fn new(files: Files) -> Self {
        debug_assert!(is_sorted(files));
        Self { files }
    }

    fn get(&self, path: &str) -> Option<&'static str> {
        self.files
            .binary_search_by(|(file, _)| (*file).cmp(path))
            .ok()
            .map(|index| self.files[index].1)
    }

    /// The entries of a directory, sorted by name, or `None` if it contains no files.
    fn entries(&self, path: &str) -> Option<Vec<DirEntry>> {
        let path = path.trim_end_matches('/');
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        // The files in a directory are adjacent, as are those in each of its subdirectories.
        let start = self
            .files
            .partition_point(|(file, _)| *file < prefix.as_str());
        let mut entries: Vec<DirEntry> = Vec::new();
        for (file, _) in &self.files[start..] {
            let Some(relative) = file.strip_prefix(prefix.as_str()) else {
                break;
            };
            let entry = match relative.split_once('/') {
                Some((directory, _)) => DirEntry::Directory(directory.to_owned()),
                None => DirEntry::File(relative.to_owned()),
            };
            if entries.last() != Some(&entry) {
                entries.push(entry);
            }
        }
        if entries.is_empty() && !path.is_empty() {
            return None;
        }
        entries.sort_by(|left, right| left.name().cmp(right.name()));
        Some(entries)
    }
}

fn not_found(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("File not found: @@bazel_tools//{path}"),
    )
}

impl FileStore for EmbeddedFileStore {
    type File = EmbeddedFile;

    fn read_file(&self, path: &str) -> BoxFuture<'_, io::Result<EmbeddedFile>> {
        ready(
            self.get(path)
                .map(EmbeddedFile)
                .ok_or_else(|| not_found(path)),
        )
        .boxed()
    }

    fn read_dir(&self, path: &str) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        ready(self.entries(path).ok_or_else(|| not_found(path))).boxed()
    }

    fn local_path(&self, _path: &str) -> Option<std::path::PathBuf> {
        None
    }
}

/// The contents of a file embedded in razel's binary.
#[derive(Debug, Clone, Copy)]
struct EmbeddedFile(&'static str);

impl File for EmbeddedFile {
    type AsyncRead = io::Cursor<&'static [u8]>;

    fn open(&self) -> BoxFuture<'_, io::Result<Self::AsyncRead>> {
        ready(Ok(io::Cursor::new(self.0.as_bytes()))).boxed()
    }

    fn digest(&self, digest_function: DigestFunction) -> BoxFuture<'_, io::Result<Digest>> {
        let digest = crate::rbe::digest::digest_of(digest_function, self.0.as_bytes());
        ready(digest.map_err(io::Error::from)).boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_cache::testing::FakeHttp;
    use crate::starlark::eval::DIALECT_BUILD;
    use starlark::syntax::AstModule;
    use tokio::io::AsyncReadExt;

    const TEST_FILES: Files = &[
        ("BUILD", "root"),
        ("tools/BUILD", "tools"),
        ("tools/build_defs.bzl", "defs"),
        ("tools/build_defs/repo/BUILD", "repo"),
        ("tools/build_defs/repo/http.bzl", "http"),
        ("tools/cpp/BUILD", "cpp"),
    ];

    fn names(entries: Vec<DirEntry>) -> Vec<String> {
        entries
            .into_iter()
            .map(|entry| match entry {
                DirEntry::File(name) => name,
                DirEntry::Directory(name) => format!("{name}/"),
                // The embedded tree has no symbolic links.
                DirEntry::DirectoryLink { name, .. } => panic!("unexpected link `{name}`"),
            })
            .collect()
    }

    #[tokio::test]
    async fn embedded_files_are_read_by_path() {
        let store = EmbeddedFileStore::new(TEST_FILES);
        let mut contents = String::new();
        store
            .read_file("tools/build_defs/repo/http.bzl")
            .await
            .unwrap()
            .open()
            .await
            .unwrap()
            .read_to_string(&mut contents)
            .await
            .unwrap();
        assert_eq!(contents, "http");
        for missing in ["tools", "tools/build_defs", "tools/BUILD.bazel", "missing"] {
            let error = store.read_file(missing).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{missing}");
        }
    }

    #[tokio::test]
    async fn embedded_files_have_digests_of_their_contents() {
        use crate::rbe::digest::{SUPPORTED, digest_of};

        let file = EmbeddedFileStore::new(TEST_FILES)
            .read_file("tools/build_defs/repo/http.bzl")
            .await
            .unwrap();
        for function in SUPPORTED {
            assert_eq!(
                file.digest(function).await.unwrap(),
                digest_of(function, b"http").unwrap()
            );
        }
        let error = file.digest(DigestFunction::Vso).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn embedded_directories_list_files_and_subdirectories_by_name() {
        let store = EmbeddedFileStore::new(TEST_FILES);
        assert_eq!(
            names(store.read_dir("").await.unwrap()),
            ["BUILD", "tools/"]
        );
        for path in ["tools", "tools/"] {
            assert_eq!(
                names(store.read_dir(path).await.unwrap()),
                ["BUILD", "build_defs/", "build_defs.bzl", "cpp/"],
                "{path}"
            );
        }
        assert_eq!(
            names(store.read_dir("tools/build_defs/repo").await.unwrap()),
            ["BUILD", "http.bzl"]
        );
        for missing in ["tool", "tools/build", "tools/BUILD", "missing"] {
            let error = store.read_dir(missing).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{missing}");
        }
    }

    #[test]
    fn sorting_compares_bytes() {
        assert!(is_sorted(TEST_FILES));
        assert!(!is_sorted(&[("b", ""), ("a", "")]));
        assert!(!is_sorted(&[("a", ""), ("a", "")]));
        assert!(precedes(b"tools/build_defs.bzl", b"tools/build_defs/BUILD"));
        assert!(precedes(b"BUILD", b"BUILD.bazel"));
        assert!(!precedes(b"tools/cpp", b"tools/BUILD"));
    }

    #[tokio::test]
    async fn module_file_is_the_vendored_one() {
        let module = module_file().await.unwrap();
        assert_eq!(module.name, "bazel_tools");
        // Like Bazel's, the module has no version: it isn't from a registry.
        assert!(module.version.is_empty());
        assert_eq!(module.repo_name, "bazel_tools");
        // It doesn't depend on itself.
        assert!(!module.deps.contains_key("bazel_tools"));
        let dep = |repo_name: &str| module.deps[repo_name].name.as_str();
        assert_eq!(dep("platforms"), "platforms");
        assert_eq!(dep("com_google_protobuf"), "protobuf");
        // Dependencies with `repo_name = None` name no repository.
        assert!(!module.deps.contains_key("bazel_features"));
        assert!(
            module
                .nodep_deps
                .iter()
                .any(|dep| dep.name == "bazel_features")
        );
        // A module that isn't the root module has no overrides.
        assert!(module.overrides.is_empty());
        assert!(!module.toolchains.is_empty());
        assert!(
            module
                .extension_usages
                .iter()
                .any(|usage| usage.imports.contains_key("local_config_xcode"))
        );
    }

    #[test]
    fn bazel_version_is_a_release() {
        let numbers = BAZEL_VERSION.split('.').collect::<Vec<_>>();
        assert_eq!(numbers.len(), 3, "{BAZEL_VERSION}");
        assert!(
            numbers.iter().all(|number| number.parse::<u32>().is_ok()),
            "{BAZEL_VERSION}"
        );
    }

    /// A workspace whose `MODULE.bazel` file is `module`, with what it asks HTTP servers for.
    async fn workspace(module: &str) -> (Arc<Workspace>, Arc<FakeHttp>, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("MODULE.bazel"), module).unwrap();
        let options = Arc::new(crate::bazel::InvocationOptions::default());
        let http = Arc::new(FakeHttp::default());
        let workspace = Workspace::with_http(directory.path(), options, http.clone())
            .await
            .unwrap();
        (workspace, http, directory)
    }

    #[tokio::test]
    async fn repository_reads_vendored_packages() {
        let (workspace, _, _directory) =
            workspace("module(name = \"reads_vendored_packages\")").await;
        let repository = workspace.repository(&BAZEL_TOOLS_REPO).await.unwrap();
        assert_eq!(repository.canonical_name(), &BAZEL_TOOLS_REPO);
        let package = repository.read_package("tools/sh").await.unwrap();
        assert_eq!(package.build_file_name(), "BUILD");
        assert!(repository.read_file("MODULE.bazel").await.is_ok());
    }

    #[tokio::test]
    async fn repository_sees_the_modules_that_bazel_tools_depends_on() {
        let (workspace, http, _directory) = workspace("module(name = \"sees_dependencies\")").await;
        let repository = workspace.repository(&BAZEL_TOOLS_REPO).await.unwrap();
        workspace.main_repo().await.unwrap();
        // The names take the `MODULE.bazel` files of the workspace and of `@bazel_tools` to
        // know, which are both here: nothing is downloaded.
        assert_eq!(http.requests(), Vec::<String>::new());
        let resolve = |name: &str| {
            repository
                .resolve_repo(&ApparentRepo::new(name))
                .map(|repo| repo.to_string())
        };
        assert_eq!(resolve("bazel_tools").as_deref(), Some("@@bazel_tools"));
        assert_eq!(resolve("platforms").as_deref(), Some("@@platforms"));
        assert_eq!(resolve("rules_cc").as_deref(), Some("@@rules_cc+"));
        assert_eq!(
            resolve("com_google_protobuf").as_deref(),
            Some("@@protobuf+")
        );
        // A module sees a dependency by the name that it gives it, not by the module's name.
        assert_eq!(resolve("protobuf"), None);
        assert_eq!(resolve("bazel_features"), None);
        // Like in Bazel, only the root module sees the main repository as `@`, and
        // `@bazel_tools` doesn't see the root module.
        assert_eq!(resolve(""), None);
        assert_eq!(resolve("sees_dependencies"), None);
        // Razel doesn't support module extensions yet.
        assert_eq!(resolve("local_config_xcode"), None);

        // Razel can't fetch the repositories of the other modules yet.
        let error = workspace
            .repository(&CanonicalRepo::new("rules_cc+"))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(
                "razel can't fetch repositories yet, so the repository `@@rules_cc+` is not \
                 available"
            ),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn repository_sees_the_root_module_and_its_overrides() {
        // A workspace that is one of the modules that `bazel_tools` depends on, as the
        // workspace of each of those modules is.
        let (workspace, _, _directory) = workspace(
            "module(name = \"rules_cc\", version = \"9.9.9\")\n\
             local_path_override(module_name = \"platforms\", path = \"../platforms\")\n\
             single_version_override(module_name = \"zlib\", version = \"1.3.1.bcr.5\")\n",
        )
        .await;
        let repository = workspace.repository(&BAZEL_TOOLS_REPO).await.unwrap();
        let resolve = |name: &str| {
            repository
                .resolve_repo(&ApparentRepo::new(name))
                .map(|repo| repo.to_string())
        };
        // The root module is the `rules_cc` that every module depends on.
        assert_eq!(resolve("rules_cc").as_deref(), Some("@@"));
        // Overrides change where a module is from, but not the name of its repository.
        assert_eq!(resolve("platforms").as_deref(), Some("@@platforms"));
        assert_eq!(resolve("zlib").as_deref(), Some("@@zlib+"));
    }

    /// Every vendored Starlark file parses, so loading one only fails on what razel does not
    /// support yet.
    #[test]
    fn vendored_starlark_files_parse() {
        let failures: Vec<String> = files::FILES
            .iter()
            .filter(|(path, _)| {
                let name = path.rsplit_once('/').map_or(*path, |(_, name)| name);
                name.ends_with(".bzl") || name.starts_with("BUILD") || name == "MODULE.bazel"
            })
            .filter_map(|(path, contents)| {
                AstModule::parse(path, (*contents).to_owned(), &DIALECT_BUILD)
                    .err()
                    .map(|error| format!("{path}: {error}"))
            })
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `update.py` lists every vendored file, so none are missing from razel's binary.
    #[cfg(not(bazel))]
    #[test]
    fn every_vendored_file_is_embedded() {
        fn walk(root: &std::path::Path, directory: &std::path::Path, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, files);
                } else {
                    let relative = path.strip_prefix(root).unwrap();
                    files.push(relative.to_str().unwrap().replace('\\', "/"));
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("third_party/bazel_tools/embedded_tools");
        let mut vendored = Vec::new();
        walk(&root, &root, &mut vendored);
        vendored.sort();
        let embedded: Vec<&str> = files::FILES.iter().map(|(path, _)| *path).collect();
        assert_eq!(
            vendored, embedded,
            "rerun third_party/bazel_tools/update.py"
        );
    }
}
