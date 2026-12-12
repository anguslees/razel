//! Support for the [Remote Execution API] (REAPI), which remote caches and remote build execution
//! (RBE) services implement.
//!
//! [Remote Execution API]: https://github.com/bazelbuild/remote-apis

// Commands don't use remote services yet.
#![allow(dead_code)]

pub(crate) mod client;
pub(crate) mod digest;
pub(crate) mod file_store;
pub(crate) mod tree;

#[cfg(test)]
pub(crate) mod testenv;

use std::io::{self, ErrorKind};
use tonic::{Code, Status};

/// The I/O error that best describes a failed REAPI request, with the request's status as its
/// source.
pub(crate) fn io_error(status: Status) -> io::Error {
    let kind = match status.code() {
        Code::NotFound => ErrorKind::NotFound,
        Code::AlreadyExists => ErrorKind::AlreadyExists,
        Code::PermissionDenied | Code::Unauthenticated => ErrorKind::PermissionDenied,
        Code::InvalidArgument | Code::OutOfRange => ErrorKind::InvalidInput,
        Code::DeadlineExceeded => ErrorKind::TimedOut,
        Code::Cancelled => ErrorKind::Interrupted,
        Code::Unimplemented => ErrorKind::Unsupported,
        Code::DataLoss => ErrorKind::InvalidData,
        _ => ErrorKind::Other,
    };
    io::Error::new(kind, status)
}

/// Helpers for tests that use the RBE service of [`testenv`].
#[cfg(test)]
pub(crate) mod testing {
    use super::client::RemoteClient;
    use super::testenv;
    use super::tree::TreeBuilder;
    use crate::bazel::package::{Digest, DigestFunction};
    use bytes::Bytes;

    /// The digest functions that the test service supports.
    pub(crate) const DIGEST_FUNCTIONS: [DigestFunction; 2] =
        [DigestFunction::Blake3, DigestFunction::Sha256];

    /// A client of the test RBE service, which chooses its digest function as razel does by
    /// default. Make one per test: it only works in the Tokio runtime that made it.
    pub(crate) fn client() -> RemoteClient {
        let nativelink = testenv::nativelink();
        RemoteClient::connect_lazy(nativelink.endpoint(), nativelink.instance_name())
            .expect("the test RBE service's endpoint is valid")
    }

    /// A client of the test RBE service for each digest function it supports, for tests to run
    /// with each.
    pub(crate) fn clients() -> impl Iterator<Item = (RemoteClient, DigestFunction)> {
        DIGEST_FUNCTIONS
            .into_iter()
            .map(|function| (client().with_digest_function(function), function))
    }

    /// The digest of `data` under `function`.
    pub(crate) fn digest(function: DigestFunction, data: &[u8]) -> Digest {
        super::digest::digest_of(function, data).unwrap()
    }

    /// An entry of a tree for [`upload_tree`].
    pub(crate) enum Input<'a> {
        File(&'a str, &'a [u8]),
        Executable(&'a str, &'a [u8]),
        Symlink(&'a str, &'a str),
        Directory(&'a str),
    }

    /// Uploads a tree of `inputs` to the CAS, with the client's digest function: its directories
    /// and the contents of its files, except the blobs in `withheld`. Returns the digest of the
    /// root directory.
    pub(crate) async fn upload_tree(
        client: &RemoteClient,
        inputs: &[Input<'_>],
        withheld: &[Digest],
    ) -> Digest {
        let function = client.digest_function().await.unwrap();
        let mut builder = TreeBuilder::default();
        let mut blobs = Vec::new();
        for input in inputs {
            match *input {
                Input::File(path, contents) | Input::Executable(path, contents) => {
                    let digest = digest(function, contents);
                    let is_executable = matches!(input, Input::Executable(..));
                    builder
                        .add_file(path, digest.clone(), is_executable)
                        .unwrap();
                    blobs.push((digest, Bytes::copy_from_slice(contents)));
                }
                Input::Symlink(path, target) => builder.add_symlink(path, target).unwrap(),
                Input::Directory(path) => builder.add_directory(path).unwrap(),
            }
        }
        let tree = builder.build(function).unwrap();
        blobs.extend(tree.directories);
        blobs.retain(|(digest, _)| !withheld.contains(digest));
        client.upload_blobs(blobs).await.unwrap();
        tree.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_become_io_errors_of_similar_kinds() {
        for (code, kind) in [
            (Code::NotFound, ErrorKind::NotFound),
            (Code::Unauthenticated, ErrorKind::PermissionDenied),
            (Code::DeadlineExceeded, ErrorKind::TimedOut),
            (Code::DataLoss, ErrorKind::InvalidData),
            (Code::Unavailable, ErrorKind::Other),
        ] {
            let error = io_error(Status::new(code, "message"));
            assert_eq!(error.kind(), kind, "{code:?}");
            let status = error.get_ref().unwrap().downcast_ref::<Status>().unwrap();
            assert_eq!(status.code(), code);
            assert!(error.to_string().contains("message"), "{error}");
        }
    }
}
