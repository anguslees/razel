//! Merkle trees of `Directory` messages, which is how the Remote Execution API represents a file
//! tree, such as an action's input root.

use super::digest::{self, Unsupported};
use crate::bazel::package::{Digest, DigestFunction};
use bazel_remote_apis::build::bazel::remote::execution::v2 as reapi;
use bytes::Bytes;
use prost::Message;
use std::collections::{BTreeMap, HashMap};

/// Builds the Merkle tree of a set of files, directories and symbolic links.
#[derive(Debug, Default)]
pub(crate) struct TreeBuilder {
    root: DirectoryBuilder,
}

#[derive(Debug, Default)]
struct DirectoryBuilder {
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug)]
enum Entry {
    File { digest: Digest, is_executable: bool },
    Directory(DirectoryBuilder),
    Symlink(String),
}

/// A Merkle tree of `Directory` messages.
#[derive(Debug)]
pub(crate) struct Tree {
    /// The digest of the root directory's message.
    pub(crate) root: Digest,
    /// Each directory's encoded message, by digest. Identical directories appear once.
    pub(crate) directories: HashMap<Digest, Bytes>,
}

impl TreeBuilder {
    /// Adds a file whose contents have `digest`, creating the directories above it.
    pub(crate) fn add_file(
        &mut self,
        path: &str,
        digest: Digest,
        is_executable: bool,
    ) -> anyhow::Result<()> {
        self.add(
            path,
            Entry::File {
                digest,
                is_executable,
            },
        )
    }

    /// Adds a directory, which may be empty, creating the directories above it.
    pub(crate) fn add_directory(&mut self, path: &str) -> anyhow::Result<()> {
        let (parent, name) = self.parent(path)?;
        match parent
            .entries
            .entry(name.to_owned())
            .or_insert_with(|| Entry::Directory(DirectoryBuilder::default()))
        {
            Entry::Directory(_) => Ok(()),
            _ => anyhow::bail!("`{path}` is already in the tree, and not as a directory"),
        }
    }

    /// Adds a symbolic link to `target`, creating the directories above it.
    pub(crate) fn add_symlink(
        &mut self,
        path: &str,
        target: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.add(path, Entry::Symlink(target.into()))
    }

    fn add(&mut self, path: &str, entry: Entry) -> anyhow::Result<()> {
        let (parent, name) = self.parent(path)?;
        if parent.entries.contains_key(name) {
            anyhow::bail!("`{path}` is already in the tree");
        }
        parent.entries.insert(name.to_owned(), entry);
        Ok(())
    }

    /// The directory that will contain `path`, created if need be, and the last component of
    /// `path`.
    fn parent<'path>(
        &mut self,
        path: &'path str,
    ) -> anyhow::Result<(&mut DirectoryBuilder, &'path str)> {
        let mut components = path.split('/');
        let name = components.next_back().unwrap_or_default();
        if path
            .split('/')
            .any(|component| matches!(component, "" | "." | ".."))
        {
            anyhow::bail!("invalid path `{path}` in tree: it must be relative and normalized");
        }
        let mut directory = &mut self.root;
        for component in components {
            let entry = directory
                .entries
                .entry(component.to_owned())
                .or_insert_with(|| Entry::Directory(DirectoryBuilder::default()));
            let Entry::Directory(child) = entry else {
                anyhow::bail!(
                    "`{component}` in `{path}` is already in the tree as a file or symlink"
                );
            };
            directory = child;
        }
        Ok((directory, name))
    }

    /// Encodes the tree's directories, and digests them with `function`, which must be the
    /// function of the digests of its files.
    pub(crate) fn build(self, function: DigestFunction) -> Result<Tree, Unsupported> {
        let mut directories = HashMap::new();
        let root = self.root.build(function, &mut directories)?;
        Ok(Tree { root, directories })
    }
}

impl DirectoryBuilder {
    fn build(
        self,
        function: DigestFunction,
        directories: &mut HashMap<Digest, Bytes>,
    ) -> Result<Digest, Unsupported> {
        // REAPI requires each kind of node to be sorted by name, which the entries already are.
        let mut message = reapi::Directory::default();
        for (name, entry) in self.entries {
            match entry {
                Entry::File {
                    digest,
                    is_executable,
                } => message.files.push(reapi::FileNode {
                    name,
                    digest: Some(digest),
                    is_executable,
                    ..Default::default()
                }),
                Entry::Directory(directory) => message.directories.push(reapi::DirectoryNode {
                    name,
                    digest: Some(directory.build(function, directories)?),
                }),
                Entry::Symlink(target) => message.symlinks.push(reapi::SymlinkNode {
                    name,
                    target,
                    ..Default::default()
                }),
            }
        }
        let encoded = Bytes::from(message.encode_to_vec());
        let digest = digest::digest_of(function, &encoded)?;
        directories.insert(digest.clone(), encoded);
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rbe::digest::SUPPORTED;

    fn decode(tree: &Tree, digest: &Digest) -> reapi::Directory {
        reapi::Directory::decode(tree.directories[digest].clone()).unwrap()
    }

    fn blake3(data: &[u8]) -> Digest {
        digest::digest_of(DigestFunction::Blake3, data).unwrap()
    }

    #[test]
    fn builds_sorted_directories_by_digest() {
        for function in SUPPORTED {
            let digest = |data: &[u8]| digest::digest_of(function, data).unwrap();
            let mut builder = TreeBuilder::default();
            builder.add_file("b.txt", digest(b"b"), false).unwrap();
            builder.add_file("a/tool", digest(b"tool"), true).unwrap();
            builder.add_symlink("link", "a/tool").unwrap();
            builder.add_directory("empty").unwrap();
            builder.add_file("a.txt", digest(b"a"), false).unwrap();
            let tree = builder.build(function).unwrap();

            assert_eq!(tree.root, digest(&tree.directories[&tree.root]));
            let root = decode(&tree, &tree.root);
            assert_eq!(
                root.files
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>(),
                ["a.txt", "b.txt"]
            );
            assert_eq!(
                root.directories
                    .iter()
                    .map(|directory| directory.name.as_str())
                    .collect::<Vec<_>>(),
                ["a", "empty"]
            );
            assert_eq!(root.symlinks[0].name, "link");
            assert_eq!(root.symlinks[0].target, "a/tool");

            let a = root.directories[0].digest.as_ref().unwrap();
            assert_eq!(*a, digest(&tree.directories[a]), "{function:?}");
            let a = decode(&tree, a);
            assert_eq!(a.files[0].name, "tool");
            assert!(a.files[0].is_executable);
            assert_eq!(a.files[0].digest, Some(digest(b"tool")));
            let empty = root.directories[1].digest.as_ref().unwrap();
            assert_eq!(*empty, digest(b""), "{function:?}");
            assert_eq!(decode(&tree, empty), reapi::Directory::default());
            assert_eq!(tree.directories.len(), 3);
        }
    }

    #[test]
    fn identical_directories_are_stored_once() {
        let mut builder = TreeBuilder::default();
        builder
            .add_file("x/same.txt", blake3(b"same"), false)
            .unwrap();
        builder
            .add_file("y/same.txt", blake3(b"same"), false)
            .unwrap();
        let tree = builder.build(DigestFunction::Blake3).unwrap();
        let root = decode(&tree, &tree.root);
        assert_eq!(root.directories[0].digest, root.directories[1].digest);
        assert_eq!(tree.directories.len(), 2);
    }

    #[test]
    fn rejects_invalid_and_conflicting_paths() {
        let mut builder = TreeBuilder::default();
        builder.add_file("dir/file", blake3(b""), false).unwrap();
        for path in ["", "/abs", "a//b", "./a", "a/../b", "trailing/"] {
            assert!(
                builder.add_file(path, blake3(b""), false).is_err(),
                "{path}"
            );
        }
        assert!(builder.add_file("dir/file", blake3(b""), false).is_err());
        assert!(
            builder
                .add_file("dir/file/below", blake3(b""), false)
                .is_err()
        );
        assert!(builder.add_symlink("dir", "elsewhere").is_err());
        assert!(builder.add_directory("dir/file").is_err());
        builder.add_directory("dir").unwrap();
    }

    #[test]
    fn empty_tree_has_an_empty_root() {
        let tree = TreeBuilder::default()
            .build(DigestFunction::Blake3)
            .unwrap();
        assert_eq!(tree.root, blake3(b""));
        assert_eq!(
            TreeBuilder::default()
                .build(DigestFunction::Vso)
                .unwrap_err(),
            Unsupported(DigestFunction::Vso)
        );
    }
}
