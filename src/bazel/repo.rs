#![allow(dead_code, unused)]

use futures::future::{BoxFuture, FusedFuture, FutureExt};
use futures::stream::BoxStream;

use crate::{
    bazel::{
        bzlmod::canonical_repo_name,
        label::{ApparentRepo, BAZEL_TOOLS_REPO, CanonicalLabel, CanonicalRepo, Label, MAIN_REPO},
        package::{
            BoxFile, BoxFileStore, Digest, DigestFunction, DirEntry, DynFileStore, File, FileStore,
            Package, PackageId, PackageSource,
        },
    },
    workspace::Workspace,
};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use tokio::fs;
use tokio::io::AsyncReadExt;

#[derive(Debug)]
pub(crate) struct PackageNotFound {
    package: String,
}

impl std::fmt::Display for PackageNotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Package '{}' not found: missing BUILD or BUILD.bazel file",
            self.package
        )
    }
}

impl std::error::Error for PackageNotFound {}

#[derive(Debug, Clone)]
pub(crate) struct RepositoryMapping<'a> {
    repo_mapping: HashMap<ApparentRepo<'a>, CanonicalRepo<'a>>,
}

impl<'a> RepositoryMapping<'a> {
    fn resolve_repo<'repo>(
        &'repo self,
        apparent: &ApparentRepo<'repo>,
    ) -> Option<CanonicalRepo<'repo>>
    where
        'a: 'repo,
    {
        self.repo_mapping
            .get(apparent)
            .map(CanonicalRepo::as_borrowed)
    }

    pub fn resolve_label<'repo>(&'repo self, label: Label<'repo>) -> Option<CanonicalLabel<'repo>>
    where
        'a: 'repo,
    {
        label.into_canonical(|apparent| self.resolve_repo(apparent))
    }
}

/// A symbolic link leads back to a directory that contains it, as `self -> .` does, so recursive
/// package discovery through it would never end. Bazel reports these as infinite symlink
/// expansions.
#[derive(Debug)]
pub(crate) struct InfiniteSymlinkExpansion {
    /// Where discovery found the directory.
    path: String,
    /// The directory's real path, which is that of a directory that contains it.
    real_path: String,
}

impl std::fmt::Display for InfiniteSymlinkExpansion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Infinite symlink expansion, for {}, skipping: it leads to ",
            self.path
        )?;
        if self.real_path.is_empty() {
            formatter.write_str("the repository's root")?;
        } else {
            write!(formatter, "`{}`", self.real_path)?;
        }
        formatter.write_str(", a directory that contains it")
    }
}

impl std::error::Error for InfiniteSymlinkExpansion {}

/// A directory that recursive package discovery has yet to visit.
///
/// Paths are unique among the pending directories, so they alone order them: that's why `path`
/// comes first.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct PendingDirectory {
    path: String,
    real_paths: std::sync::Arc<RealPaths>,
    /// Whether the directory leads back to one that contains it, so discovery skips it.
    infinite: bool,
}

/// The real path of a directory that recursive package discovery visits, and those of the
/// directories that discovery found it in.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RealPaths {
    path: String,
    above: Option<std::sync::Arc<RealPaths>>,
}

impl RealPaths {
    fn contains(&self, path: &str) -> bool {
        let mut real_paths = Some(self);
        while let Some(RealPaths {
            path: real_path,
            above,
        }) = real_paths
        {
            if real_path == path {
                return true;
            }
            real_paths = above.as_deref();
        }
        false
    }

    /// For an entry of the directory with these real paths that is a directory, or a link to
    /// one: its name, its real paths, and whether it leads back to a directory that contains it.
    fn entry(
        self: &std::sync::Arc<Self>,
        entry: DirEntry,
    ) -> Option<(String, std::sync::Arc<Self>, bool)> {
        let (name, real_path, infinite) = match entry {
            DirEntry::File(_) => return None,
            DirEntry::Directory(name) => {
                let real_path = join(&self.path, &name);
                // Even a directory that isn't a link can lead back to one above it, if discovery
                // came through a link to it.
                let infinite = self.contains(&real_path);
                (name, real_path, infinite)
            }
            DirEntry::DirectoryLink { name, real_path } => {
                // A link leads back to a directory that contains it if it leads to one of the
                // directories that discovery came through, or to a directory that really contains
                // the link, wherever discovery came from.
                let location = join(&self.path, &name);
                let infinite = self.contains(&real_path) || contains_path(&real_path, &location);
                (name, real_path, infinite)
            }
        };
        let real_paths = std::sync::Arc::new(Self {
            path: real_path,
            above: Some(self.clone()),
        });
        Some((name, real_paths, infinite))
    }
}

/// `path` below the directory at `parent`.
fn join(parent: &str, path: &str) -> String {
    if parent.is_empty() {
        path.to_owned()
    } else {
        format!("{parent}/{path}")
    }
}

/// Whether `ancestor` is `path`, or a directory that contains it.
fn contains_path(ancestor: &str, path: &str) -> bool {
    ancestor.is_empty()
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A directory tree with a boundary marker file at its root, containing source files that can be used in a Bazel build. Often shortened to just repo.
///
/// A repo boundary marker file can be `MODULE.bazel` (signaling that this repo represents a Bazel module), `REPO.bazel` (see below), or in legacy contexts, `WORKSPACE` or `WORKSPACE.bazel`. Any repo boundary marker file will signify the boundary of a repo; multiple such files can coexist in a directory.
///
/// The "main" repository is the repository in which the current Bazel command is being run.
/// The root of the main repository is also known as the _workspace root_.
#[derive(Debug)]
pub struct Repository<'a> {
    repo_name: ApparentRepo<'a>,
    canonical_name: CanonicalRepo<'a>,
    repo_mapping: RepositoryMapping<'a>,
    files: BoxFileStore<'a>,
    // TODO: include info from REPO.bazel, and use in read_package()
}

impl<'a> Repository<'a> {
    pub async fn new(
        workspace: std::sync::Arc<Workspace>,
        canonical_name: CanonicalRepo<'static>,
        files: BoxFileStore<'static>,
    ) -> anyhow::Result<Repository<'static>>
    where
        'a: 'static,
    {
        let is_root = canonical_name == MAIN_REPO;
        // Pass the file store to eval_module to handle reading MODULE.bazel and includes
        let module = crate::bazel::bzlmod::eval_module(
            &files,
            "MODULE.bazel",
            is_root,
            workspace.invocation_options().ignore_dev_dependency,
        )
        .await?;

        if is_root {
            // TODO: copy overrides into Workspace
        }

        let mut repo_mapping = HashMap::with_capacity(module.bazel_deps.len() + 2);
        repo_mapping.insert(ApparentRepo::new(""), canonical_name.clone());
        // Like Bazel, every module sees @bazel_tools without depending on it.
        repo_mapping.insert(
            ApparentRepo::new(BAZEL_TOOLS_REPO.into_name()),
            BAZEL_TOOLS_REPO,
        );
        for dep in module.bazel_deps {
            // TODO: this should go via a Workspace method so we can pick up overrides.

            // Without multiple_version_override, there is one version of each module.
            let canonical_name = canonical_repo_name(&dep.name, None);
            repo_mapping.insert(
                ApparentRepo::new(dep.repo_name.clone()),
                canonical_name.clone(),
            );

            // Create Repository in Workspace (if it doesn't already exist)
            // TODO: This bit should move into a method on Workspace
            let repo = async {
                anyhow::bail!("Not implemented");
            };
            workspace.add_repository(canonical_name, repo);
        }

        let repo_name = ApparentRepo::new(module.repo_name);

        Ok(Self {
            repo_name,
            canonical_name,
            repo_mapping: RepositoryMapping { repo_mapping },
            files,
        })
    }

    /// A repository that razel provides itself, like `@bazel_tools`, with a fixed mapping
    /// instead of one from evaluating its `MODULE.bazel`.
    pub(crate) fn builtin(
        repo_name: ApparentRepo<'a>,
        canonical_name: CanonicalRepo<'a>,
        repo_mapping: HashMap<ApparentRepo<'a>, CanonicalRepo<'a>>,
        files: BoxFileStore<'a>,
    ) -> Self {
        Self {
            repo_name,
            canonical_name,
            repo_mapping: RepositoryMapping { repo_mapping },
            files,
        }
    }

    pub fn canonical_name(&self) -> &CanonicalRepo<'a> {
        &self.canonical_name
    }

    pub(crate) fn mapping(&self) -> &RepositoryMapping<'a> {
        &self.repo_mapping
    }

    /// Resolves an apparent repository name in this repository's mapping.
    pub fn resolve_repo<'repo>(
        &'repo self,
        apparent: &ApparentRepo<'repo>,
    ) -> Option<CanonicalRepo<'repo>>
    where
        'a: 'repo,
    {
        self.repo_mapping.resolve_repo(apparent)
    }

    /// Resolves the apparent repository portion of a label in this repository's mapping.
    pub fn resolve_label<'repo>(&'repo self, label: Label<'repo>) -> Option<CanonicalLabel<'repo>>
    where
        'a: 'repo,
    {
        self.repo_mapping.resolve_label(label)
    }

    pub fn files(&self) -> &BoxFileStore<'a> {
        &self.files
    }

    pub async fn read_package(
        &self,
        pkg: &str,
    ) -> Result<PackageSource<BoxFileStore<'a>>, std::io::Error> {
        let build_bazel_path = if pkg.is_empty() {
            "BUILD.bazel".to_string()
        } else {
            format!("{pkg}/BUILD.bazel")
        };
        match self.read_file(&build_bazel_path).await {
            Ok(file) => Ok(PackageSource::new(
                pkg.to_string(),
                "BUILD.bazel".to_string(),
                self.files.clone(),
                file,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let build_path = if pkg.is_empty() {
                    "BUILD".to_string()
                } else {
                    format!("{pkg}/BUILD")
                };
                match self.read_file(&build_path).await {
                    Ok(file) => Ok(PackageSource::new(
                        pkg.to_string(),
                        "BUILD".to_string(),
                        self.files.clone(),
                        file,
                    )),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            PackageNotFound {
                                package: pkg.to_owned(),
                            },
                        ))
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// The paths of the packages below `root`, as `//root/...` matches them, in order.
    ///
    /// Like Bazel, discovery follows symbolic links to directories. A directory that leads back
    /// to one that contains it, as `self -> .` does, would make discovery endless, so discovery
    /// skips it, with an [`InfiniteSymlinkExpansion`] error in its place. Errors don't end the
    /// stream, which continues with the other directories, so callers can choose to skip them as
    /// `--keep_going` does. Bazel finds the same cycles, though in some chains of several links it
    /// reports them a directory sooner.
    pub fn subpackage_paths<'repo>(
        &'repo self,
        root: &'repo str,
    ) -> BoxStream<'repo, anyhow::Result<String>> {
        Box::pin(async_stream::stream! {
            let (real_paths, infinite) = self.real_paths(root).await;
            let mut pending = BinaryHeap::from([Reverse(PendingDirectory {
                path: root.to_owned(),
                real_paths,
                infinite,
            })]);
            while let Some(Reverse(directory)) = pending.pop() {
                let current_dir = directory.path;
                // Discovery ignores the main repository's `external`, so it can't fail there.
                if self.canonical_name == MAIN_REPO
                    && (current_dir == "external" || current_dir.starts_with("external/"))
                {
                    continue;
                }
                if directory.infinite {
                    yield Err(InfiniteSymlinkExpansion {
                        path: current_dir,
                        real_path: directory.real_paths.path.clone(),
                    }
                    .into());
                    continue;
                }
                let entries = match self.read_dir(&current_dir).await {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        yield Err(error.into());
                        continue;
                    }
                };
                let has_build = entries.iter().any(|entry| {
                    matches!(entry, DirEntry::File(name) if name == "BUILD.bazel" || name == "BUILD")
                });
                for entry in entries {
                    if let Some((name, real_paths, infinite)) = directory.real_paths.entry(entry) {
                        pending.push(Reverse(PendingDirectory {
                            path: join(&current_dir, &name),
                            real_paths,
                            infinite,
                        }));
                    }
                }
                if current_dir != root && has_build {
                    yield Ok(current_dir);
                }
            }
        })
    }

    /// The real paths of the directory at `path` and of the directories above it, from the
    /// listings of those above, and whether it leads back to a directory that contains it.
    ///
    /// Where the listings don't tell, as when the store lists a link as a file, `path` stands in
    /// for its real path. Only a path through a link can differ from its real path, and then no
    /// real path is the same as it or as those below it, so discovery below it only finds a cycle
    /// that leads back into it a directory later.
    async fn real_paths(&self, path: &str) -> (std::sync::Arc<RealPaths>, bool) {
        let mut real_paths = std::sync::Arc::new(RealPaths {
            path: String::new(),
            above: None,
        });
        let mut parent = String::new();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let entry = match self.read_dir(&parent).await {
                Ok(entries) => entries.into_iter().find(|entry| entry.name() == name),
                Err(_) => None,
            };
            let Some((_, child, infinite)) = entry.and_then(|entry| real_paths.entry(entry)) else {
                let real_paths = RealPaths {
                    path: path.to_owned(),
                    above: None,
                };
                return (std::sync::Arc::new(real_paths), false);
            };
            if infinite {
                return (child, true);
            }
            real_paths = child;
            parent = join(&parent, name);
        }
        (real_paths, false)
    }

    pub async fn read_file(&self, path: &str) -> Result<BoxFile<'a>, std::io::Error> {
        self.files.read_file(path).await
    }

    pub async fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, std::io::Error> {
        self.files.read_dir(path).await
    }

    pub async fn eval_package(
        self: &std::sync::Arc<Self>,
        pkg: &PackageSource<BoxFileStore<'a>>,
        id: PackageId<'static>,
        workspace: std::sync::Arc<Workspace>,
    ) -> anyhow::Result<Package>
    where
        'a: 'static,
    {
        crate::starlark::eval::eval_build(workspace, self.clone(), id, pkg).await
    }
}

// Concrete FileStore implementations
#[derive(Debug, Clone)]
pub struct LocalFileStore {
    root: std::path::PathBuf,
}

impl LocalFileStore {
    pub fn new(root: std::path::PathBuf) -> Self {
        Self { root }
    }
}

impl FileStore for LocalFileStore {
    type File = LocalFile;

    fn read_file(&self, path: &str) -> BoxFuture<'_, Result<Self::File, std::io::Error>> {
        let full_path = self.root.join(path);
        async move {
            // Ensure path exists
            if !full_path.exists() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("File not found: {:?}", full_path),
                ));
            }
            Ok(LocalFile::new(full_path))
        }
        .boxed()
    }

    fn read_dir(&self, path: &str) -> BoxFuture<'_, Result<Vec<DirEntry>, std::io::Error>> {
        let full_path = self.root.join(path);
        async move {
            let mut read_dir = fs::read_dir(full_path).await?;
            let mut results = Vec::new();

            while let Some(entry) = read_dir.next_entry().await? {
                let name = entry.file_name().to_string_lossy().to_string();
                if entry.file_type().await?.is_dir() {
                    results.push(DirEntry::Directory(name));
                } else {
                    results.push(DirEntry::File(name));
                }
            }

            results.sort_by(|left, right| left.name().cmp(right.name()));

            Ok(results)
        }
        .boxed()
    }

    fn local_path(&self, path: &str) -> Option<std::path::PathBuf> {
        Some(self.root.join(path))
    }
}

#[derive(Debug)]
pub struct LocalFile {
    path: std::path::PathBuf,
}

impl LocalFile {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }
}

impl File for LocalFile {
    type AsyncRead = fs::File;

    fn open(&self) -> BoxFuture<'_, Result<Self::AsyncRead, std::io::Error>> {
        let path = self.path.clone();
        async move { fs::File::open(path).await }.boxed()
    }

    fn digest(
        &self,
        digest_function: DigestFunction,
    ) -> BoxFuture<'_, Result<Digest, std::io::Error>> {
        crate::rbe::digest::digest_file(self.path.clone(), digest_function).boxed()
    }
}

#[derive(Debug, Clone)]
pub struct InMemoryFileStore {
    files: HashMap<String, Vec<u8>>,
}

impl InMemoryFileStore {
    pub fn new(files: HashMap<String, Vec<u8>>) -> Self {
        Self { files }
    }
}

impl FileStore for InMemoryFileStore {
    type File = InMemoryFile;

    fn read_file(&self, path: &str) -> BoxFuture<'_, Result<Self::File, std::io::Error>> {
        let path_str = path.to_string();
        async move {
            // This files.get() is deliberately delayed until the future executes, since it represents the "expensive" read_file operation.
            let content = self.files.get(&path_str).cloned();
            if let Some(content) = content {
                Ok(InMemoryFile { content })
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("File not found: {}", path_str),
                ))
            }
        }
        .boxed()
    }

    fn read_dir(&self, path: &str) -> BoxFuture<'_, Result<Vec<DirEntry>, std::io::Error>> {
        let dir_path = std::path::PathBuf::from(path);
        async move {
            let mut entries = HashMap::new();
            for file_path_str in self.files.keys() {
                if let Ok(stripped) = std::path::Path::new(file_path_str).strip_prefix(&dir_path) {
                    let mut components = stripped.components();
                    if let Some(std::path::Component::Normal(name)) = components.next() {
                        let name_str = name.to_string_lossy().into_owned();
                        if components.next().is_some() {
                            entries.insert(name_str, true);
                        } else {
                            entries.entry(name_str).or_insert(false);
                        }
                    }
                }
            }
            let mut entries = entries
                .into_iter()
                .map(|(name, is_directory)| {
                    if is_directory {
                        DirEntry::Directory(name)
                    } else {
                        DirEntry::File(name)
                    }
                })
                .collect::<Vec<_>>();
            entries.sort_by(|left, right| left.name().cmp(right.name()));
            Ok(entries)
        }
        .boxed()
    }

    fn local_path(&self, _path: &str) -> Option<std::path::PathBuf> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct InMemoryFile {
    content: Vec<u8>,
}

impl File for InMemoryFile {
    type AsyncRead = std::io::Cursor<Vec<u8>>;

    fn open(&self) -> BoxFuture<'_, Result<Self::AsyncRead, std::io::Error>> {
        let content = self.content.clone();
        async move { Ok(std::io::Cursor::new(content)) }.boxed()
    }

    fn digest(
        &self,
        digest_function: DigestFunction,
    ) -> BoxFuture<'_, Result<Digest, std::io::Error>> {
        let digest = crate::rbe::digest::digest_of(digest_function, &self.content);
        futures::future::ready(digest.map_err(std::io::Error::from)).boxed()
    }
}

#[cfg(test)]
pub mod test {
    use super::*;
    use crate::bazel::label::Repo;
    use futures::StreamExt;
    use std::collections::HashMap;
    use tokio::io::{self};

    #[test]
    fn test_resolve_repo_and_label() {
        let files: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(InMemoryFileStore::new(HashMap::new())),
        )));
        let canonical_name = CanonicalRepo::new(String::from("root+"));
        let canonical_dep = CanonicalRepo::new(String::from("dep+"));
        let repo = Repository {
            repo_name: ApparentRepo::new("root"),
            canonical_name: canonical_name.clone(),
            repo_mapping: RepositoryMapping {
                repo_mapping: HashMap::from([
                    (ApparentRepo::new(""), canonical_name.clone()),
                    (ApparentRepo::new("dep_alias"), canonical_dep.clone()),
                ]),
            },
            files,
        };

        let apparent_name = String::from("dep_alias");
        let stored = repo
            .mapping()
            .repo_mapping
            .get(&ApparentRepo::new("dep_alias"))
            .unwrap();
        let resolved = repo
            .resolve_repo(&ApparentRepo::new(apparent_name.as_str()))
            .unwrap();
        assert_eq!(resolved, canonical_dep);
        assert!(std::ptr::eq(resolved.as_str(), stored.as_str()));
        assert_eq!(repo.resolve_repo(&ApparentRepo::new("unknown")), None);
        assert_eq!(
            repo.resolve_repo(&ApparentRepo::new("")),
            Some(canonical_name.clone())
        );

        let current_repo_label =
            Label::new(Repo::Apparent(ApparentRepo::new("")), "package", "target");
        assert_eq!(
            repo.resolve_label(current_repo_label).unwrap().repo,
            canonical_name
        );

        let apparent_label = Label::new(
            Repo::Apparent(ApparentRepo::new(apparent_name.as_str())),
            "package",
            "target",
        );
        let resolved_label = repo.resolve_label(apparent_label).unwrap();
        assert_eq!(resolved_label.repo, canonical_dep);
        assert_eq!(resolved_label.package, "package");
        assert_eq!(resolved_label.target, "target");

        let canonical_label = Label::new(
            Repo::Canonical(CanonicalRepo::new("already_canonical")),
            "package",
            "target",
        );
        assert_eq!(
            repo.resolve_label(canonical_label).unwrap().repo,
            CanonicalRepo::new("already_canonical")
        );

        let unknown_label = Label::new(
            Repo::Apparent(ApparentRepo::new("unknown")),
            "package",
            "target",
        );
        assert!(repo.resolve_label(unknown_label).is_none());
    }

    #[tokio::test]
    async fn test_in_memory_file_store_read_dir() {
        let files = HashMap::from([
            ("a/b".to_string(), vec![]),
            ("a/c".to_string(), vec![]),
            ("a/d/e".to_string(), vec![]),
            ("f".to_string(), vec![]),
        ]);

        let store = InMemoryFileStore::new(files);

        // Test root directory
        let mut root_entries: Vec<String> = store
            .read_dir("")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name().to_owned())
            .collect();
        root_entries.sort();
        assert_eq!(root_entries, vec!["a", "f"]);

        // Test subdirectory "a" (with and without trailing slash)
        for path in ["a", "a/"] {
            let mut entries: Vec<String> = store
                .read_dir(path)
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.name().to_owned())
                .collect();
            entries.sort();
            assert_eq!(entries, vec!["b", "c", "d"], "Failed for path: {path}");
        }

        // Test deeper subdirectory "a/d"
        let mut ad_entries: Vec<String> = store
            .read_dir("a/d")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name().to_owned())
            .collect();
        ad_entries.sort();
        assert_eq!(ad_entries, vec!["e"]);

        // Test non-existent directory
        let none_entries = store.read_dir("nonexistent").await.unwrap();
        assert!(none_entries.is_empty());
    }

    #[tokio::test]
    async fn read_package_prefers_build_bazel() {
        let files = HashMap::from([
            ("BUILD".to_owned(), b"legacy".to_vec()),
            ("BUILD.bazel".to_owned(), b"preferred".to_vec()),
        ]);
        let files: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(InMemoryFileStore::new(files)),
        )));
        let repository = Repository {
            repo_name: ApparentRepo::new("root"),
            canonical_name: MAIN_REPO,
            repo_mapping: RepositoryMapping {
                repo_mapping: HashMap::new(),
            },
            files,
        };

        let package = repository.read_package("").await.unwrap();
        assert_eq!(package.build_file_name(), "BUILD.bazel");
    }

    #[tokio::test]
    async fn recursive_discovery_includes_ordinary_hidden_and_tool_directories() {
        let files = HashMap::from([
            (".hidden/BUILD.bazel".to_owned(), Vec::new()),
            ("target/BUILD.bazel".to_owned(), Vec::new()),
            ("bazel-custom/BUILD.bazel".to_owned(), Vec::new()),
            ("external/BUILD.bazel".to_owned(), Vec::new()),
        ]);
        let files: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(InMemoryFileStore::new(files)),
        )));
        let repository = Repository {
            repo_name: ApparentRepo::new("root"),
            canonical_name: MAIN_REPO,
            repo_mapping: RepositoryMapping {
                repo_mapping: HashMap::new(),
            },
            files,
        };

        let mut packages = repository.subpackage_paths("");
        let mut paths = Vec::new();
        while let Some(path) = packages.next().await {
            paths.push(path.unwrap());
        }
        assert_eq!(paths, [".hidden", "bazel-custom", "target"]);
    }

    #[tokio::test]
    async fn recursive_discovery_is_lexicographic_by_complete_package_path() {
        let files = HashMap::from([
            ("a/BUILD.bazel".to_owned(), Vec::new()),
            ("a/child/BUILD.bazel".to_owned(), Vec::new()),
            ("a-/BUILD.bazel".to_owned(), Vec::new()),
            ("a0/BUILD.bazel".to_owned(), Vec::new()),
        ]);
        let files: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(InMemoryFileStore::new(files)),
        )));
        let repository = Repository {
            repo_name: ApparentRepo::new("root"),
            canonical_name: MAIN_REPO,
            repo_mapping: RepositoryMapping {
                repo_mapping: HashMap::new(),
            },
            files,
        };

        let paths = repository
            .subpackage_paths("")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(paths, ["a", "a-", "a/child", "a0"]);
    }

    #[tokio::test]
    async fn local_and_in_memory_files_have_digests() {
        use crate::rbe::digest::{SUPPORTED, digest_of};

        let contents = b"local_and_in_memory_files_have_digests".to_vec();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("file.txt"), &contents).unwrap();
        let local = LocalFileStore::new(directory.path().to_owned())
            .read_file("file.txt")
            .await
            .unwrap();
        let in_memory =
            InMemoryFileStore::new(HashMap::from([("file.txt".to_owned(), contents.clone())]))
                .read_file("file.txt")
                .await
                .unwrap();
        for function in SUPPORTED {
            let expected = digest_of(function, &contents).unwrap();
            assert_eq!(local.digest(function).await.unwrap(), expected);
            assert_eq!(in_memory.digest(function).await.unwrap(), expected);
        }
        let error = in_memory
            .digest(DigestFunction::Sha256tree)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        let error = local.digest(DigestFunction::Vso).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn repository_reads_packages_from_remote_cas() {
        use crate::rbe::file_store::CasFileStore;
        use crate::rbe::testing::{self, Input};

        let client = testing::client();
        let root = testing::upload_tree(
            &client,
            &[
                Input::File(
                    "MODULE.bazel",
                    b"module(name = \"repository_reads_packages_from_remote_cas\")",
                ),
                Input::File("BUILD.bazel", b""),
                Input::File("pkg/BUILD", b"filegroup(name = \"legacy\")"),
                Input::File("pkg/nested/BUILD.bazel", b""),
                Input::File("pkg/nested/data/file.txt", b""),
                Input::Symlink("linked", "pkg/nested"),
            ],
            &[],
        )
        .await;
        let files: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(CasFileStore::new(client, root)),
        )));
        let repository = Repository {
            repo_name: ApparentRepo::new("root"),
            canonical_name: MAIN_REPO,
            repo_mapping: RepositoryMapping {
                repo_mapping: HashMap::new(),
            },
            files,
        };

        let package = repository.read_package("pkg").await.unwrap();
        assert_eq!(package.build_file_name(), "BUILD");
        let mut contents = String::new();
        package
            .build_file()
            .open()
            .await
            .unwrap()
            .read_to_string(&mut contents)
            .await
            .unwrap();
        assert_eq!(contents, "filegroup(name = \"legacy\")");
        let error = repository
            .read_package("pkg/nested/data")
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);

        let paths = repository
            .subpackage_paths("")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<anyhow::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(paths, ["linked", "pkg", "pkg/nested"]);
    }

    /// A main repository of `inputs` in the test service's CAS.
    async fn cas_repository(inputs: &[crate::rbe::testing::Input<'_>]) -> Repository<'static> {
        cas_repository_named(MAIN_REPO, inputs).await
    }

    /// A repository named `canonical_name` of `inputs` in the test service's CAS.
    async fn cas_repository_named(
        canonical_name: CanonicalRepo<'static>,
        inputs: &[crate::rbe::testing::Input<'_>],
    ) -> Repository<'static> {
        use crate::rbe::file_store::CasFileStore;
        use crate::rbe::testing;

        let client = testing::client();
        let root = testing::upload_tree(&client, inputs, &[]).await;
        let files: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(CasFileStore::new(client, root)),
        )));
        Repository {
            repo_name: ApparentRepo::new("root"),
            canonical_name,
            repo_mapping: RepositoryMapping {
                repo_mapping: HashMap::new(),
            },
            files,
        }
    }

    /// The packages that discovery below `root` finds, and its errors, in order.
    async fn discover(repository: &Repository<'_>, root: &str) -> Vec<String> {
        repository
            .subpackage_paths(root)
            .map(|result| result.unwrap_or_else(|error| format!("error: {error}")))
            .collect()
            .await
    }

    #[tokio::test]
    async fn recursive_discovery_follows_directory_links_and_skips_cycles() {
        use crate::rbe::testing::Input;

        // As in Bazel, where `bazel query //... --keep_going` finds `//other`, `//pkg`,
        // `//pkg/alias` and `//pkg/sub`, and reports infinite symlink expansions for `pkg/sub/up`
        // and `self`.
        let repository = cas_repository(&[
            Input::File(
                "BUILD.bazel",
                b"recursive_discovery_follows_directory_links",
            ),
            Input::File("pkg/BUILD.bazel", b""),
            Input::File("pkg/sub/BUILD.bazel", b""),
            Input::File("other/BUILD.bazel", b""),
            Input::File("other/deep/BUILD.bazel", b""),
            Input::Symlink("self", "."),
            Input::Symlink("pkg/alias", "../other"),
            Input::Symlink("pkg/sub/up", ".."),
        ])
        .await;
        assert_eq!(
            discover(&repository, "").await,
            [
                "other",
                "other/deep",
                "pkg",
                "pkg/alias",
                "pkg/alias/deep",
                "pkg/sub",
                "error: Infinite symlink expansion, for pkg/sub/up, skipping: it leads to \
                 `pkg`, a directory that contains it",
                "error: Infinite symlink expansion, for self, skipping: it leads to the \
                 repository's root, a directory that contains it",
            ]
        );
        assert_eq!(
            discover(&repository, "pkg").await,
            [
                "pkg/alias",
                "pkg/alias/deep",
                "pkg/sub",
                "error: Infinite symlink expansion, for pkg/sub/up, skipping: it leads to \
                 `pkg`, a directory that contains it",
            ]
        );
        // Below a link, and below a directory that a link leads back to.
        assert_eq!(discover(&repository, "pkg/alias").await, ["pkg/alias/deep"]);
        assert_eq!(
            discover(&repository, "pkg/sub").await,
            [
                "error: Infinite symlink expansion, for pkg/sub/up, skipping: it leads to \
                 `pkg`, a directory that contains it"
            ]
        );
        // As in Bazel, there are no packages below a link that leads back to a directory that
        // contains it.
        for root in ["self", "self/pkg", "pkg/sub/up", "pkg/sub/up/sub"] {
            let [error] = &discover(&repository, root).await[..] else {
                panic!("found packages below {root}");
            };
            assert!(
                error.starts_with(&format!("error: Infinite symlink expansion, for {root},")),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn recursive_discovery_ignores_external_before_finding_cycles() {
        use crate::rbe::testing::Input;

        let inputs = [
            Input::File("BUILD.bazel", b"recursive_discovery_ignores_external"),
            Input::File("pkg/BUILD.bazel", b""),
            Input::Symlink("external", "."),
            // Only the main repository's top-level `external` is ignored.
            Input::Symlink("pkg/external", ".."),
        ];
        let cycle_below_pkg = "error: Infinite symlink expansion, for pkg/external, skipping: it \
                               leads to the repository's root, a directory that contains it";
        let repository = cas_repository(&inputs).await;
        assert_eq!(discover(&repository, "").await, ["pkg", cycle_below_pkg]);
        assert!(discover(&repository, "external").await.is_empty());

        // Other repositories' `external` is an ordinary directory.
        let repository = cas_repository_named(CanonicalRepo::new("other+"), &inputs).await;
        assert_eq!(
            discover(&repository, "").await,
            [
                "error: Infinite symlink expansion, for external, skipping: it leads to the \
                 repository's root, a directory that contains it",
                "pkg",
                cycle_below_pkg,
            ]
        );
    }

    #[tokio::test]
    async fn recursive_discovery_skips_cycles_through_several_links() {
        use crate::rbe::testing::Input;

        let repository = cas_repository(&[
            Input::File(
                "x/BUILD.bazel",
                b"recursive_discovery_skips_cycles_through_links",
            ),
            Input::File("y/BUILD.bazel", b""),
            Input::File("q/r/z/BUILD.bazel", b""),
            // Neither link leads to a directory that contains it, but together they lead back
            // to where they started.
            Input::Symlink("x/to_y", "../y"),
            Input::Symlink("y/to_x", "../x"),
            // Discovery reaches `q/r/z/up`, which leads to `q/r`, through `link` too.
            Input::Symlink("link", "q/r/z"),
            Input::Symlink("q/r/z/up", ".."),
        ])
        .await;
        assert_eq!(
            discover(&repository, "").await,
            [
                "link",
                "error: Infinite symlink expansion, for link/up, skipping: it leads to `q/r`, \
                 a directory that contains it",
                "q/r/z",
                "error: Infinite symlink expansion, for q/r/z/up, skipping: it leads to `q/r`, \
                 a directory that contains it",
                "x",
                "x/to_y",
                "error: Infinite symlink expansion, for x/to_y/to_x, skipping: it leads to `x`, \
                 a directory that contains it",
                "y",
                "y/to_x",
                "error: Infinite symlink expansion, for y/to_x/to_y, skipping: it leads to `y`, \
                 a directory that contains it",
            ]
        );
    }

    #[tokio::test]
    async fn test_type_erased_map() {
        // Create a map of type-erased FileStores
        let mut map: HashMap<String, BoxFileStore> = HashMap::new();

        // Add LocalFileStore
        let local_store = LocalFileStore::new(std::path::PathBuf::from("/tmp"));
        // Explicitly box the store to use the manual bridge implementation
        // Box<LocalFileStore> implements FileStore<File=BoxFile>
        let boxed_local: BoxFileStore = std::sync::Arc::from(DynFileStore::new_box(Box::new(
            crate::bazel::package::TypeErasingFileStore(local_store),
        )));
        map.insert("local".to_string(), boxed_local);

        // Add InMemoryFileStore
        let memory_files = HashMap::from([("foo".to_string(), b"bar".to_vec())]);
        let memory_store = InMemoryFileStore::new(memory_files);
        // InMemoryFileStore -> Box<InMemoryFileStore> -> FileStore -> DynFileStore -> Box<DynFileStore>
        let boxed_memory: BoxFileStore<'static> = std::sync::Arc::from(DynFileStore::new_box(
            Box::new(crate::bazel::package::TypeErasingFileStore(memory_store)),
        ));
        map.insert("memory".to_string(), boxed_memory);

        // Verify retrieval and usage
        let store = map.get("memory").unwrap();
        let file_content = store.read_file("foo").await.unwrap();

        use tokio::io::AsyncReadExt;
        let mut content = Vec::new();
        let mut reader = file_content.open().await.unwrap();
        reader.read_to_end(&mut content).await.unwrap();
        assert_eq!(content, b"bar");
    }
}
