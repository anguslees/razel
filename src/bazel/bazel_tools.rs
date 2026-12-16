//! `@bazel_tools`, the repo of tools that Bazel embeds in its binary.
//!
//! Every module sees `@bazel_tools`, whose canonical name is `@@bazel_tools`, without depending on
//! it. Bazel assembles the repo from its own sources when Bazel is built, and extracts it from its
//! binary into its install base, as `embedded_tools`. Likewise, razel embeds the text files of
//! that tree in its binary: `third_party/bazel_tools/update.py` vendors them from a Bazel release
//! into `third_party/bazel_tools/embedded_tools`, applies razel's patches, and generates
//! [`files`], which lists them. They cost no file I/O, and each is only parsed once it is loaded.
//!
//! Its `MODULE.bazel` is not evaluated: `update.py` records its `bazel_dep()`s, which give the
//! repo mapping. Razel does not support module extensions yet, so the repos that they define
//! for `@bazel_tools`, like `@local_config_xcode`, are not mapped.

use crate::bazel::bzlmod::canonical_repo_name;
use crate::bazel::label::{ApparentRepo, BAZEL_TOOLS_REPO, CanonicalRepo, MAIN_REPO};
use crate::bazel::package::{
    BoxFileStore, Digest, DigestFunction, DirEntry, DynFileStore, File, FileStore,
    TypeErasingFileStore,
};
use crate::bazel::repo::Repository;
use futures::future::{BoxFuture, FutureExt, ready};
use std::collections::HashMap;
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

/// A `bazel_dep()` of `@bazel_tools`: the module's name, the version it requires, and the name of
/// its repo, if `@bazel_tools` sees it.
type Dependency = (&'static str, &'static str, Option<&'static str>);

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

/// `@bazel_tools`, which razel provides itself rather than fetching.
pub(crate) fn repository() -> Repository<'static> {
    let files: BoxFileStore<'static> = Arc::from(DynFileStore::new_box(Box::new(
        TypeErasingFileStore(EmbeddedFileStore::new(files::FILES)),
    )));
    Repository::builtin(
        ApparentRepo::new(BAZEL_TOOLS_REPO.into_name()),
        BAZEL_TOOLS_REPO,
        repo_mapping(files::DEPENDENCIES),
        files,
    )
}

fn repo_mapping(
    dependencies: &[Dependency],
) -> HashMap<ApparentRepo<'static>, CanonicalRepo<'static>> {
    let mut mapping = HashMap::with_capacity(dependencies.len() + 2);
    // Like in Bazel, `@//` names the main repo from any repo.
    mapping.insert(ApparentRepo::new(""), MAIN_REPO);
    mapping.insert(
        ApparentRepo::new(BAZEL_TOOLS_REPO.into_name()),
        BAZEL_TOOLS_REPO,
    );
    // Module resolution may pick a later version than @bazel_tools requires, but there is one
    // version of each module, so the version is not part of the repo name.
    for &(name, _version, repo_name) in dependencies {
        if let Some(repo_name) = repo_name {
            mapping.insert(
                ApparentRepo::new(repo_name),
                canonical_repo_name(name, None),
            );
        }
    }
    mapping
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

    #[test]
    fn repo_mapping_follows_module_dependencies() {
        let mapping = repo_mapping(&[
            ("platforms", "1.0.0", Some("platforms")),
            ("protobuf", "33.4", Some("com_google_protobuf")),
            ("bazel_features", "1.42.1", None),
        ]);
        let resolve = |name: &str| mapping.get(&ApparentRepo::new(name)).cloned();
        assert_eq!(resolve(""), Some(MAIN_REPO));
        assert_eq!(resolve("bazel_tools"), Some(BAZEL_TOOLS_REPO));
        assert_eq!(resolve("platforms"), Some(CanonicalRepo::new("platforms")));
        assert_eq!(
            resolve("com_google_protobuf"),
            Some(CanonicalRepo::new("protobuf+"))
        );
        assert_eq!(resolve("protobuf"), None);
        assert_eq!(resolve("bazel_features"), None);
        assert_eq!(mapping.len(), 4);
    }

    #[tokio::test]
    async fn repository_reads_vendored_packages() {
        let repository = repository();
        assert_eq!(repository.canonical_name(), &BAZEL_TOOLS_REPO);
        let package = repository.read_package("tools/sh").await.unwrap();
        assert_eq!(package.build_file_name(), "BUILD");
        assert!(repository.read_file("MODULE.bazel").await.is_ok());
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
