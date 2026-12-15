//! A [`FileStore`] over a file tree in a remote CAS.

use super::client::RemoteClient;
use super::digest::{self, Hasher};
use crate::bazel::package::{Digest, DigestFunction, DirEntry, File, FileStore};
use bazel_remote_apis::build::bazel::remote::execution::v2 as reapi;
use bytes::Bytes;
use futures::future::{self, BoxFuture, FutureExt, Shared};
use futures::stream::{BoxStream, StreamExt, TryStreamExt};
use prost::Message;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex};
use tokio_util::io::StreamReader;
use tonic::{Code, Status};

/// The most symbolic links that resolving one path follows, like Linux's.
const MAX_SYMLINKS: usize = 40;

/// The files of a tree in a remote CAS, rooted at a `Directory` message.
///
/// Nothing is fetched before it is needed. Looking up a path fetches just the `Directory` messages
/// along it, and opening a file streams its contents from the CAS as they are read. Fetched
/// directories are kept, and shared by concurrent lookups, so each is fetched once.
#[derive(Clone, Debug)]
pub(crate) struct CasFileStore {
    inner: Arc<Inner>,
}

struct Inner {
    client: RemoteClient,
    root: Digest,
    directories: Mutex<HashMap<Digest, DirectoryFuture>>,
}

type DirectoryFuture = Shared<BoxFuture<'static, Result<Arc<Directory>, Status>>>;

impl fmt::Debug for Inner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CasFileStore")
            .field("instance_name", &self.client.instance_name())
            .field("root", &digest::display(&self.root).to_string())
            .finish_non_exhaustive()
    }
}

/// A `Directory` message, by name.
#[derive(Debug)]
struct Directory {
    entries: BTreeMap<String, Node>,
}

#[derive(Clone, Debug)]
enum Node {
    File { digest: Digest, is_executable: bool },
    Directory(Digest),
    Symlink(String),
}

/// How far a lookup has got: a directory, and the directories above it, for `..`.
#[derive(Clone)]
struct Cursor {
    /// The directories above, outermost first, each with the name in it of the next directory.
    parents: Vec<(Arc<Directory>, String)>,
    directory: Arc<Directory>,
}

impl Cursor {
    /// The directory's real path: its path from the root of the tree, without symbolic links.
    fn real_path(&self) -> String {
        let names = self.parents.iter().map(|(_, name)| name.as_str());
        names.collect::<Vec<_>>().join("/")
    }
}

/// What a path names.
enum Resolved {
    File { digest: Digest, is_executable: bool },
    Directory(Cursor),
}

/// Why a path doesn't name anything in the tree.
enum Unresolved {
    NotFound,
    /// A component of the path, other than its last, is a file.
    NotADirectory,
    /// The path leads through more than [`MAX_SYMLINKS`] symbolic links.
    SymlinkLoop,
    /// The path leads through a symbolic link with an absolute target, which is outside the tree.
    AbsoluteSymlink(String),
    /// A directory couldn't be fetched from the CAS.
    Fetch(io::Error),
}

impl Unresolved {
    fn into_io_error(self, path: &str) -> io::Error {
        match self {
            Self::NotFound => io::Error::new(
                ErrorKind::NotFound,
                format!("`{path}` not found in remote tree"),
            ),
            Self::NotADirectory => io::Error::new(
                ErrorKind::NotADirectory,
                format!("`{path}` is below a file in remote tree"),
            ),
            Self::SymlinkLoop => io::Error::other(format!(
                "`{path}` leads through too many symbolic links in remote tree"
            )),
            Self::AbsoluteSymlink(target) => io::Error::new(
                ErrorKind::NotFound,
                format!(
                    "`{path}` leads through a symbolic link to `{target}`, outside the remote tree"
                ),
            ),
            Self::Fetch(error) => error,
        }
    }
}

impl CasFileStore {
    /// The tree whose root directory's message has `root`, in `client`'s CAS. This fetches
    /// nothing yet.
    pub(crate) fn new(client: RemoteClient, root: Digest) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                root,
                directories: Mutex::default(),
            }),
        }
    }

    /// Fetches the directory with `digest`, unless it has been already.
    async fn directory(&self, digest: &Digest) -> io::Result<Arc<Directory>> {
        let fetch = self
            .inner
            .directories
            .lock()
            .unwrap()
            .entry(digest.clone())
            .or_insert_with(|| {
                let client = self.inner.client.clone();
                let digest = digest.clone();
                async move {
                    let message = client.read_blob(&digest).await?;
                    Directory::decode(&digest, message).map(Arc::new)
                }
                .boxed()
                .shared()
            })
            .clone();
        match fetch.clone().await {
            Ok(directory) => Ok(directory),
            Err(status) => {
                // Don't keep failures, so a later lookup can try again.
                let mut directories = self.inner.directories.lock().unwrap();
                if directories
                    .get(digest)
                    .is_some_and(|cached| cached.ptr_eq(&fetch))
                {
                    directories.remove(digest);
                }
                Err(fetch_error(status, "directory", digest))
            }
        }
    }

    async fn root(&self) -> Result<Cursor, Unresolved> {
        let directory = self
            .directory(&self.inner.root)
            .await
            .map_err(Unresolved::Fetch)?;
        Ok(Cursor {
            parents: Vec::new(),
            directory,
        })
    }

    /// Resolves `path` from `cursor`, following symbolic links.
    ///
    /// As in a file system, an empty component or `.` names the directory before it, and `..`
    /// the one above. Any component after a file's name, even an empty one, makes the path not
    /// a file's: so `file/` and `file/.` are not the file, but below it.
    async fn resolve(&self, mut cursor: Cursor, path: &str) -> Result<Resolved, Unresolved> {
        // The components left to resolve, last first.
        let mut pending: Vec<String> = components(path);
        let mut symlinks = 0;
        // The cursor is always at a directory here: resolution ends at a file.
        while let Some(name) = pending.pop() {
            match name.as_str() {
                "" | "." => continue,
                ".." => {
                    // As in a file system, the root is its own parent.
                    if let Some((parent, _)) = cursor.parents.pop() {
                        cursor.directory = parent;
                    }
                    continue;
                }
                _ => {}
            }
            match cursor.directory.entries.get(&name) {
                None => return Err(Unresolved::NotFound),
                Some(Node::Directory(digest)) => {
                    let child = self.directory(digest).await.map_err(Unresolved::Fetch)?;
                    let parent = std::mem::replace(&mut cursor.directory, child);
                    cursor.parents.push((parent, name));
                }
                Some(Node::File {
                    digest,
                    is_executable,
                }) => {
                    if !pending.is_empty() {
                        return Err(Unresolved::NotADirectory);
                    }
                    return Ok(Resolved::File {
                        digest: digest.clone(),
                        is_executable: *is_executable,
                    });
                }
                Some(Node::Symlink(target)) => {
                    symlinks += 1;
                    if symlinks > MAX_SYMLINKS {
                        return Err(Unresolved::SymlinkLoop);
                    }
                    if target.starts_with('/') {
                        return Err(Unresolved::AbsoluteSymlink(target.clone()));
                    }
                    // As in a file system, an empty target names nothing.
                    if target.is_empty() {
                        return Err(Unresolved::NotFound);
                    }
                    // A relative target is relative to the directory containing the link.
                    pending.extend(components(target));
                }
            }
        }
        Ok(Resolved::Directory(cursor))
    }

    async fn resolve_from_root(&self, path: &str) -> io::Result<Resolved> {
        let resolved = match self.root().await {
            Ok(root) => self.resolve(root, path).await,
            Err(unresolved) => Err(unresolved),
        };
        resolved.map_err(|unresolved| unresolved.into_io_error(path))
    }
}

/// The error for failing to fetch a blob of the tree from the CAS.
///
/// A blob missing from the CAS isn't a missing file, but an incomplete tree, so its error isn't
/// `NotFound`: callers mustn't take it to mean that there is no such file.
fn fetch_error(status: Status, what: &str, digest: &Digest) -> io::Error {
    if status.code() == Code::NotFound {
        io::Error::other(format!(
            "remote {what} {} is missing from CAS",
            digest::display(digest)
        ))
    } else {
        super::io_error(status)
    }
}

/// The components of a path, last first, for [`CasFileStore::resolve`] to pop.
fn components(path: &str) -> Vec<String> {
    path.split('/').rev().map(str::to_owned).collect()
}

impl Directory {
    fn decode(digest: &Digest, message: Bytes) -> Result<Self, Status> {
        let invalid = |problem: String| {
            Status::data_loss(format!(
                "invalid directory {} in CAS: {problem}",
                digest::display(digest)
            ))
        };
        let message = reapi::Directory::decode(message)
            .map_err(|error| invalid(format!("failed to decode: {error}")))?;
        let files = message.files.into_iter().map(|file| {
            let node = file.digest.map(|digest| Node::File {
                digest,
                is_executable: file.is_executable,
            });
            (file.name, node)
        });
        let directories = message
            .directories
            .into_iter()
            .map(|directory| (directory.name, directory.digest.map(Node::Directory)));
        let symlinks = message
            .symlinks
            .into_iter()
            .map(|symlink| (symlink.name, Some(Node::Symlink(symlink.target))));

        let mut entries = BTreeMap::new();
        for (name, node) in files.chain(directories).chain(symlinks) {
            if matches!(name.as_str(), "" | "." | "..") || name.contains('/') {
                return Err(invalid(format!("invalid name `{name}`")));
            }
            let node = node.ok_or_else(|| invalid(format!("`{name}` has no digest")))?;
            if entries.insert(name.clone(), node).is_some() {
                return Err(invalid(format!("`{name}` appears more than once")));
            }
        }
        Ok(Self { entries })
    }
}

impl FileStore for CasFileStore {
    type File = CasFile;

    fn read_file(&self, path: &str) -> BoxFuture<'_, io::Result<Self::File>> {
        let path = path.to_owned();
        async move {
            match self.resolve_from_root(&path).await? {
                Resolved::File {
                    digest,
                    is_executable,
                } => Ok(CasFile {
                    client: self.inner.client.clone(),
                    digest,
                    is_executable,
                }),
                Resolved::Directory(_) => Err(io::Error::new(
                    ErrorKind::IsADirectory,
                    format!("`{path}` is a directory in remote tree"),
                )),
            }
        }
        .boxed()
    }

    fn read_dir(&self, path: &str) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        let path = path.to_owned();
        async move {
            let Resolved::Directory(cursor) = self.resolve_from_root(&path).await? else {
                return Err(io::Error::new(
                    ErrorKind::NotADirectory,
                    format!("`{path}` is a file in remote tree"),
                ));
            };
            // Entries are sorted by name. Symbolic links are listed as what they lead to, and
            // broken links as files. Links to directories have those directories' real paths.
            let cursor = &cursor;
            let entries = cursor
                .directory
                .entries
                .iter()
                .map(|(name, node)| async move {
                    let name = name.clone();
                    Ok(match node {
                        Node::File { .. } => DirEntry::File(name),
                        Node::Directory(_) => DirEntry::Directory(name),
                        Node::Symlink(_) => match self.resolve(cursor.clone(), &name).await {
                            Ok(Resolved::Directory(target)) => DirEntry::DirectoryLink {
                                real_path: target.real_path(),
                                name,
                            },
                            Ok(Resolved::File { .. }) => DirEntry::File(name),
                            Err(Unresolved::Fetch(error)) => return Err(error),
                            Err(_) => DirEntry::File(name),
                        },
                    })
                });
            future::try_join_all(entries).await
        }
        .boxed()
    }

    fn local_path(&self, _path: &str) -> Option<std::path::PathBuf> {
        None
    }
}

/// A file in a [`CasFileStore`], whose contents are fetched when it is opened.
#[derive(Clone, Debug)]
pub(crate) struct CasFile {
    client: RemoteClient,
    digest: Digest,
    is_executable: bool,
}

impl CasFile {
    pub(crate) fn is_executable(&self) -> bool {
        self.is_executable
    }

    /// Streams the file's contents from the CAS. Errors in opening the stream, and in reading
    /// from it, are those of [`fetch_error`]: the CAS can lose a later part of the contents of a
    /// blob it had, such as by evicting it, which leaves the tree incomplete, not the file absent.
    async fn contents(&self) -> io::Result<BoxStream<'static, io::Result<Bytes>>> {
        let contents = self
            .client
            .read_blob_stream(&self.digest)
            .await
            .map_err(|status| fetch_error(status, "file", &self.digest))?;
        Ok(file_contents(contents, self.digest.clone()))
    }
}

/// The contents of the file with `digest` as they stream from the CAS, with [`fetch_error`]s.
fn file_contents(
    contents: BoxStream<'static, Result<Bytes, Status>>,
    digest: Digest,
) -> BoxStream<'static, io::Result<Bytes>> {
    contents
        .map_err(move |status| fetch_error(status, "file", &digest))
        .boxed()
}

/// Reads a blob as it streams from the CAS.
pub(crate) type BlobReader = StreamReader<BoxStream<'static, io::Result<Bytes>>, Bytes>;

impl File for CasFile {
    type AsyncRead = BlobReader;

    fn open(&self) -> BoxFuture<'_, io::Result<Self::AsyncRead>> {
        async move { Ok(StreamReader::new(self.contents().await?)) }.boxed()
    }

    /// The file's digest under `digest_function`. The tree has it under the client's digest
    /// function, so that needs no request. The CAS only has the contents under that function, so
    /// a digest under another is computed from the contents, which are fetched for it.
    fn digest(&self, digest_function: DigestFunction) -> BoxFuture<'_, io::Result<Digest>> {
        async move {
            let tree_function = self
                .client
                .digest_function()
                .await
                .map_err(super::io_error)?;
            if digest_function == tree_function {
                return Ok(self.digest.clone());
            }
            let size = u64::try_from(self.digest.size_bytes).unwrap_or(0);
            // Fail before fetching anything if razel can't compute the digest.
            let mut hasher = Hasher::new(digest_function, size)?;
            let mut contents = self.contents().await?;
            while let Some(chunk) = contents.try_next().await? {
                hasher.update(&chunk);
            }
            hasher.finish().ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "contents of {} don't match its size",
                        digest::display(&self.digest)
                    ),
                )
            })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rbe::digest::SUPPORTED;
    use crate::rbe::testing::{self, Input, digest};
    use crate::rbe::tree::TreeBuilder;
    use tokio::io::AsyncReadExt;

    /// A store of a tree of `inputs`, with razel's default choice of digest function.
    async fn store(inputs: &[testing::Input<'_>]) -> CasFileStore {
        store_with(testing::client(), inputs).await
    }

    async fn store_with(client: RemoteClient, inputs: &[testing::Input<'_>]) -> CasFileStore {
        let root = testing::upload_tree(&client, inputs, &[]).await;
        CasFileStore::new(client, root)
    }

    async fn contents(store: &CasFileStore, path: &str) -> io::Result<String> {
        let mut contents = String::new();
        store
            .read_file(path)
            .await?
            .open()
            .await?
            .read_to_string(&mut contents)
            .await?;
        Ok(contents)
    }

    /// The names of `entries`, with a `/` after directories' names, and real paths after
    /// links to directories.
    fn names(entries: &[DirEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                DirEntry::File(name) => name.clone(),
                DirEntry::Directory(name) => format!("{name}/"),
                DirEntry::DirectoryLink { name, real_path } => format!("{name}/ -> //{real_path}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn reads_files_and_directories() {
        for (client, function) in testing::clients() {
            reads_files_and_directories_with(client, function).await;
        }
    }

    async fn reads_files_and_directories_with(client: RemoteClient, function: DigestFunction) {
        let store = store_with(
            client,
            &[
                Input::File(
                    "MODULE.bazel",
                    b"module(name = \"reads_files_and_directories\")",
                ),
                Input::File("pkg/BUILD.bazel", b"filegroup(name = \"files\")"),
                Input::Executable("pkg/tool.sh", b"#!/bin/sh"),
                Input::File("pkg/sub/data.txt", b"data"),
                Input::Directory("pkg/empty"),
            ],
        )
        .await;

        assert_eq!(
            contents(&store, "MODULE.bazel").await.unwrap(),
            "module(name = \"reads_files_and_directories\")"
        );
        assert_eq!(contents(&store, "pkg/sub/data.txt").await.unwrap(), "data");
        assert!(
            store
                .read_file("pkg/tool.sh")
                .await
                .unwrap()
                .is_executable()
        );
        let build = store.read_file("pkg/BUILD.bazel").await.unwrap();
        assert!(!build.is_executable());
        assert_eq!(
            build.digest(function).await.unwrap(),
            digest(function, b"filegroup(name = \"files\")")
        );

        assert_eq!(
            names(&store.read_dir("").await.unwrap()),
            ["MODULE.bazel", "pkg/"]
        );
        for path in ["pkg", "pkg/", "./pkg", "pkg//sub/.."] {
            assert_eq!(
                names(&store.read_dir(path).await.unwrap()),
                ["BUILD.bazel", "empty/", "sub/", "tool.sh"],
                "{path}"
            );
        }
        assert!(store.read_dir("pkg/empty").await.unwrap().is_empty());
        assert_eq!(store.local_path("pkg/BUILD.bazel"), None);
    }

    #[tokio::test]
    async fn empty_files_and_trees_need_no_contents() {
        let store = store(&[Input::File("empty.txt", b"")]).await;
        assert_eq!(contents(&store, "empty.txt").await.unwrap(), "");

        let client = testing::client();
        let empty = client.digest_of(b"").await.unwrap();
        let store = CasFileStore::new(client, empty);
        assert!(store.read_dir("").await.unwrap().is_empty());
        assert_eq!(
            store.read_file("BUILD.bazel").await.unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[tokio::test]
    async fn missing_paths_are_not_found() {
        let store = store(&[Input::File("dir/file.txt", b"missing_paths_are_not_found")]).await;
        for path in ["missing", "dir/missing", "missing/file.txt"] {
            assert_eq!(
                store.read_file(path).await.unwrap_err().kind(),
                ErrorKind::NotFound,
                "{path}"
            );
            assert_eq!(
                store.read_dir(path).await.unwrap_err().kind(),
                ErrorKind::NotFound,
                "{path}"
            );
        }
        assert_eq!(
            store
                .read_file("dir/file.txt/below")
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            store.read_dir("dir/file.txt").await.unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            store.read_file("dir").await.unwrap_err().kind(),
            ErrorKind::IsADirectory
        );
    }

    #[tokio::test]
    async fn follows_symbolic_links() {
        let store = store(&[
            Input::File("real/file.txt", b"follows_symbolic_links"),
            Input::File("real/sub/nested.txt", b"nested"),
            Input::Symlink("to_file", "real/file.txt"),
            Input::Symlink("to_dir", "real"),
            Input::Symlink("real/sub/up", "../file.txt"),
            Input::Symlink("real/sub/chain", "../../to_dir/sub/up"),
            Input::Symlink("real/sub/back", "../../to_dir"),
            Input::Symlink("real/sub/self", "."),
            Input::Symlink("dangling", "nowhere"),
            Input::Symlink("empty", ""),
            Input::Symlink("absolute", "/etc/hosts"),
            Input::Symlink("loop_a", "loop_b"),
            Input::Symlink("loop_b", "loop_a"),
        ])
        .await;

        for path in [
            "to_file",
            "to_dir/file.txt",
            "real/sub/up",
            "real/sub/chain",
            "to_dir/sub/../file.txt",
        ] {
            assert_eq!(
                contents(&store, path).await.unwrap(),
                "follows_symbolic_links",
                "{path}"
            );
        }
        assert_eq!(
            contents(&store, "to_dir/sub/nested.txt").await.unwrap(),
            "nested"
        );
        assert_eq!(
            names(&store.read_dir("to_dir").await.unwrap()),
            ["file.txt", "sub/"]
        );
        assert_eq!(
            names(&store.read_dir("").await.unwrap()),
            [
                "absolute",
                "dangling",
                "empty",
                "loop_a",
                "loop_b",
                "real/",
                "to_dir/ -> //real",
                "to_file"
            ]
        );
        // Links list the real paths of the directories they lead to, through other links too.
        assert_eq!(
            names(&store.read_dir("to_dir/sub").await.unwrap()),
            [
                "back/ -> //real",
                "chain",
                "nested.txt",
                "self/ -> //real/sub",
                "up"
            ]
        );
        for path in ["dangling", "absolute", "empty"] {
            assert_eq!(
                store.read_file(path).await.unwrap_err().kind(),
                ErrorKind::NotFound,
                "{path}"
            );
        }
        let error = store.read_file("loop_a").await.unwrap_err();
        assert!(
            error.to_string().contains("too many symbolic links"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn paths_that_end_in_directory_names_need_directories() {
        let store = store(&[
            Input::File("dir/real.txt", b"paths_that_end_in_directory_names"),
            Input::Symlink("to_file", "dir/real.txt"),
            Input::Symlink("to_file_slash", "dir/real.txt/"),
            Input::Symlink("to_file_dot", "dir/real.txt/."),
            Input::Symlink("to_dir_slash", "dir/"),
            Input::Symlink("to_dir_dot", "dir/."),
        ])
        .await;

        for path in ["dir/real.txt", "to_file", "./dir//real.txt"] {
            assert!(store.read_file(path).await.is_ok(), "{path}");
        }
        for path in [
            "dir/real.txt/",
            "dir/real.txt/.",
            "dir/real.txt//",
            "dir/real.txt/..",
            "to_file/",
            "to_file/.",
            "to_file_slash",
            "to_file_dot",
        ] {
            assert_eq!(
                store.read_file(path).await.unwrap_err().kind(),
                ErrorKind::NotADirectory,
                "{path}"
            );
            assert_eq!(
                store.read_dir(path).await.unwrap_err().kind(),
                ErrorKind::NotADirectory,
                "{path}"
            );
        }
        for path in [
            "dir/",
            "dir/.",
            "dir//",
            "to_dir_slash",
            "to_dir_dot/",
            ".",
            "",
        ] {
            assert!(store.read_dir(path).await.is_ok(), "{path}");
        }
        // Links to files with directory suffixes are broken, so listed as files.
        assert_eq!(
            names(&store.read_dir("").await.unwrap()),
            [
                "dir/",
                "to_dir_dot/ -> //dir",
                "to_dir_slash/ -> //dir",
                "to_file",
                "to_file_dot",
                "to_file_slash"
            ]
        );
    }

    #[tokio::test]
    async fn fetches_only_what_is_used() {
        for (client, function) in testing::clients() {
            fetches_only_what_is_used_with(client, function).await;
        }
    }

    async fn fetches_only_what_is_used_with(client: RemoteClient, function: DigestFunction) {
        let unread = b"fetches_only_what_is_used: unread";
        let unlisted = b"fetches_only_what_is_used: unlisted";
        let digest_of = |data: &[u8]| digest(function, data);
        // The message of the `unlisted` directory is the root of a tree of its contents alone.
        let mut unlisted_tree = TreeBuilder::default();
        unlisted_tree
            .add_file("BUILD.bazel", digest_of(unlisted), false)
            .unwrap();
        let unlisted_tree = unlisted_tree.build(function).unwrap();
        // Leave the unused blobs out of the CAS, so the store fails if it fetches them.
        let root = testing::upload_tree(
            &client,
            &[
                Input::File("used/BUILD.bazel", b"fetches_only_what_is_used: used"),
                Input::File("unlisted/BUILD.bazel", unlisted),
                Input::File("unread.txt", unread),
            ],
            &[
                unlisted_tree.root.clone(),
                digest_of(unlisted),
                digest_of(unread),
            ],
        )
        .await;
        let store = CasFileStore::new(client.clone(), root);

        assert_eq!(
            contents(&store, "used/BUILD.bazel").await.unwrap(),
            "fetches_only_what_is_used: used"
        );
        assert_eq!(
            names(&store.read_dir("").await.unwrap()),
            ["unlisted/", "unread.txt", "used/"]
        );

        // Finding a file fetches none of its contents, nor does its digest under the tree's
        // digest function: opening it does.
        let file = store.read_file("unread.txt").await.unwrap();
        assert_eq!(file.digest(function).await.unwrap(), digest_of(unread));
        // Blobs missing from the CAS aren't missing files: the tree is incomplete.
        let Err(error) = file.open().await else {
            panic!("opened a file missing from the CAS");
        };
        assert_eq!(error.kind(), ErrorKind::Other);
        assert!(error.to_string().contains("missing from CAS"), "{error}");

        // A directory missing from the CAS fails to list, until it is uploaded.
        let error = store.read_dir("unlisted").await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        assert!(error.to_string().contains("missing from CAS"), "{error}");
        let error = store.read_file("unlisted/BUILD.bazel").await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        client
            .upload_blobs(
                unlisted_tree
                    .directories
                    .into_iter()
                    .chain([(digest_of(unlisted), Bytes::from_static(unlisted))]),
            )
            .await
            .unwrap();
        assert_eq!(
            names(&store.read_dir("unlisted").await.unwrap()),
            ["BUILD.bazel"]
        );
        assert_eq!(
            contents(&store, "unlisted/BUILD.bazel").await.unwrap(),
            "fetches_only_what_is_used: unlisted"
        );
    }

    #[tokio::test]
    async fn concurrent_lookups_share_fetches() {
        let store = store(&[
            Input::File("a/b/c/one.txt", b"concurrent_lookups_share_fetches: one"),
            Input::File("a/b/c/two.txt", b"concurrent_lookups_share_fetches: two"),
        ])
        .await;
        let (one, two, listing) = tokio::join!(
            contents(&store, "a/b/c/one.txt"),
            contents(&store, "a/b/c/two.txt"),
            store.read_dir("a/b/c"),
        );
        assert_eq!(one.unwrap(), "concurrent_lookups_share_fetches: one");
        assert_eq!(two.unwrap(), "concurrent_lookups_share_fetches: two");
        assert_eq!(names(&listing.unwrap()), ["one.txt", "two.txt"]);
        // The root and `a`, `a/b` and `a/b/c`.
        assert_eq!(store.inner.directories.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn computes_digests_under_other_functions_from_contents() {
        let contents = b"computes_digests_under_other_functions_from_contents";
        for (client, function) in testing::clients() {
            let store = store_with(client, &[Input::File("file.txt", contents)]).await;
            let file = store.read_file("file.txt").await.unwrap();
            for other in SUPPORTED {
                assert_eq!(
                    file.digest(other).await.unwrap(),
                    digest(other, contents),
                    "{function:?} tree, {other:?} digest"
                );
            }
            let error = file.digest(DigestFunction::Vso).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported);
        }
    }

    #[tokio::test]
    async fn rejects_invalid_directories() {
        let client = testing::client();
        let empty = client.digest_of(b"").await.unwrap();
        let file = reapi::FileNode {
            name: "twice".to_owned(),
            digest: Some(empty),
            ..Default::default()
        };
        for (directory, problem) in [
            (
                reapi::Directory {
                    files: vec![file.clone(), file.clone()],
                    ..Default::default()
                },
                "appears more than once",
            ),
            (
                reapi::Directory {
                    files: vec![reapi::FileNode {
                        name: "a/b".to_owned(),
                        ..file.clone()
                    }],
                    ..Default::default()
                },
                "invalid name",
            ),
            (
                reapi::Directory {
                    files: vec![reapi::FileNode {
                        digest: None,
                        ..file.clone()
                    }],
                    ..Default::default()
                },
                "has no digest",
            ),
        ] {
            let message = Bytes::from(directory.encode_to_vec());
            let digest = client.digest_of(&message).await.unwrap();
            client
                .upload_blobs([(digest.clone(), message)])
                .await
                .unwrap();
            let store = CasFileStore::new(client.clone(), digest);
            let error = store.read_dir("").await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
            assert!(error.to_string().contains(problem), "{error}");
        }
    }

    #[tokio::test]
    async fn sizes_that_cant_be_allocated_fail_as_missing_blobs() {
        let client = testing::client();
        let huge = Digest {
            size_bytes: i64::MAX,
            ..client
                .digest_of(b"sizes_that_cant_be_allocated_fail_as_missing_blobs")
                .await
                .unwrap()
        };
        let directory = reapi::Directory {
            files: vec![reapi::FileNode {
                name: "huge_file".to_owned(),
                digest: Some(huge.clone()),
                ..Default::default()
            }],
            directories: vec![reapi::DirectoryNode {
                name: "huge_directory".to_owned(),
                digest: Some(huge),
            }],
            ..Default::default()
        };
        let message = Bytes::from(directory.encode_to_vec());
        let root = client.digest_of(&message).await.unwrap();
        client
            .upload_blobs([(root.clone(), message)])
            .await
            .unwrap();
        let store = CasFileStore::new(client, root);

        let error = store.read_dir("huge_directory").await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        assert!(error.to_string().contains("missing from CAS"), "{error}");
        let file = store.read_file("huge_file").await.unwrap();
        let Err(error) = file.open().await else {
            panic!("opened a file missing from the CAS");
        };
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        let other = if file.client.digest_function().await.unwrap() == DigestFunction::Sha256 {
            DigestFunction::Blake3
        } else {
            DigestFunction::Sha256
        };
        let error = file.digest(other).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
    }

    #[tokio::test]
    async fn contents_lost_while_reading_are_missing_blobs() {
        // As when the CAS evicts a blob between the reads of two of its parts.
        let lost = digest(DigestFunction::Blake3, b"contents_lost_while_reading");
        let contents = futures::stream::iter([
            Ok(Bytes::from_static(b"contents_")),
            Err(Status::not_found("evicted")),
        ])
        .boxed();
        let mut reader = StreamReader::new(file_contents(contents, lost.clone()));
        let mut read = Vec::new();
        let error = reader.read_to_end(&mut read).await.unwrap_err();
        assert_eq!(read, b"contents_");
        assert_eq!(error.kind(), ErrorKind::Other, "{error}");
        assert!(error.to_string().contains("missing from CAS"), "{error}");

        // Other errors keep their kinds.
        let contents = futures::stream::iter([Err(Status::permission_denied("denied"))]).boxed();
        let mut contents = file_contents(contents, lost);
        let error = contents.try_next().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
    }
}
