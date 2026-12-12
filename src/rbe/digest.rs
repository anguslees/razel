//! Content digests, by which the Remote Execution API identifies blobs.
//!
//! REAPI defines several digest functions. Razel computes each that has an implementation in Rust:
//! BLAKE3, SHA-256, SHA-384, SHA-512, SHA-1, MD5, MurmurHash3 and GITSHA1. It can't compute
//! SHA256TREE or VSO, which only have implementations in other languages.
//!
//! Each REAPI request names the one digest function that its digests use, and the server stores
//! and looks up blobs under it, so the same contents have separate digests, and separate blobs,
//! under each function. A `Directory`, `Command` or `Action` message contains the digests of what
//! it refers to, so a whole tree or action uses one function: an action's digest under one
//! function never matches the same action under another. Razel therefore uses one function with
//! each server, and computes digests under other functions only when asked for them.

use crate::bazel::package::{Digest, DigestFunction};
use sha2::Digest as _;
use std::fmt;
use std::hash::Hasher as _;
use std::io::{self, Read};
use std::path::PathBuf;

/// The digest function that razel prefers: [BLAKE3]. It is cryptographically secure like SHA-256,
/// and several times faster, using SIMD instructions on most CPUs. Bazel defaults to SHA-256.
///
/// [BLAKE3]: https://github.com/BLAKE3-team/BLAKE3
pub(crate) const DEFAULT: DigestFunction = PREFERRED[0];

/// The digest functions that razel chooses by itself, most preferred first. Each is
/// cryptographically secure, so contents can't be forged to collide with other contents and
/// poison a cache. Razel uses the others (MD5, SHA-1, GITSHA1 and MurmurHash3) only when asked to.
pub(crate) const PREFERRED: [DigestFunction; 4] = [
    DigestFunction::Blake3,
    DigestFunction::Sha256,
    DigestFunction::Sha512,
    DigestFunction::Sha384,
];

/// The digest functions that razel can compute.
pub(crate) const SUPPORTED: [DigestFunction; 8] = [
    DigestFunction::Blake3,
    DigestFunction::Sha256,
    DigestFunction::Sha512,
    DigestFunction::Sha384,
    DigestFunction::Sha1,
    DigestFunction::Md5,
    DigestFunction::Gitsha1,
    DigestFunction::Murmur3,
];

/// How much of a file [`digest_file`] reads at a time: enough for BLAKE3 to hash several chunks
/// of it in parallel.
const FILE_BUFFER_SIZE: usize = 256 * 1024;

/// The name of a digest function in REAPI, and in messages: `SHA256`, `BLAKE3`, ...
pub(crate) fn name(function: DigestFunction) -> &'static str {
    function.as_str_name()
}

/// The digest function named `name`, like Bazel's `--digest_function` takes: a REAPI name such as
/// `BLAKE3` or `SHA256`, or one of Bazel's names such as `SHA-256`, in any case.
pub(crate) fn parse(name: &str) -> anyhow::Result<DigestFunction> {
    let upper = name.to_ascii_uppercase();
    let canonical = match upper.as_str() {
        "SHA-1" => "SHA1",
        "SHA-256" => "SHA256",
        "SHA-384" => "SHA384",
        "SHA-512" => "SHA512",
        other => other,
    };
    match DigestFunction::from_str_name(canonical) {
        Some(function) if SUPPORTED.contains(&function) => Ok(function),
        _ => anyhow::bail!(
            "`{name}` is not a digest function that razel supports: use one of {}",
            names(SUPPORTED)
        ),
    }
}

/// The names of `functions`, separated by commas.
pub(crate) fn names(functions: impl IntoIterator<Item = DigestFunction>) -> String {
    functions
        .into_iter()
        .map(name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The error for a digest function that razel can't compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unsupported(pub(crate) DigestFunction);

impl fmt::Display for Unsupported {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "razel can't compute {} digests", name(self.0))
    }
}

impl std::error::Error for Unsupported {}

impl From<Unsupported> for io::Error {
    fn from(error: Unsupported) -> Self {
        io::Error::new(io::ErrorKind::Unsupported, error)
    }
}

/// Computes the digest of a blob of known size, from its contents, which may arrive in pieces.
pub(crate) struct Hasher {
    expected_size: u64,
    size: u64,
    state: State,
}

enum State {
    // BLAKE3's state is large, so keep it out of line.
    Blake3(Box<blake3::Hasher>),
    Sha256(sha2::Sha256),
    Sha384(sha2::Sha384),
    Sha512(sha2::Sha512),
    /// Also GITSHA1, which hashes a header before the contents.
    Sha1(sha1::Sha1),
    Md5(md5::Md5),
    Murmur3(mur3::Hasher128),
}

impl Hasher {
    /// A hasher of a blob of `size` bytes, under `function`.
    ///
    /// The size must be known before the contents, as GITSHA1 hashes it first.
    pub(crate) fn new(function: DigestFunction, size: u64) -> Result<Self, Unsupported> {
        let state = match function {
            DigestFunction::Blake3 => State::Blake3(Box::default()),
            DigestFunction::Sha256 => State::Sha256(sha2::Sha256::new()),
            DigestFunction::Sha384 => State::Sha384(sha2::Sha384::new()),
            DigestFunction::Sha512 => State::Sha512(sha2::Sha512::new()),
            DigestFunction::Sha1 => State::Sha1(sha1::Sha1::new()),
            DigestFunction::Gitsha1 => {
                // The header of a Git blob object.
                State::Sha1(sha1::Sha1::new_with_prefix(format!("blob {size}\0")))
            }
            DigestFunction::Md5 => State::Md5(md5::Md5::new()),
            // MurmurHash3's x64 128-bit variant, as REAPI specifies, with seed 0, as Guava's
            // `murmur3_128` and other common implementations use.
            DigestFunction::Murmur3 => State::Murmur3(mur3::Hasher128::with_seed(0)),
            DigestFunction::Unknown | DigestFunction::Sha256tree | DigestFunction::Vso => {
                return Err(Unsupported(function));
            }
        };
        Ok(Self {
            expected_size: size,
            size: 0,
            state,
        })
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.size += data.len() as u64;
        match &mut self.state {
            // Name BLAKE3's own methods: it also implements the `digest` traits, whose methods
            // would otherwise take precedence when another crate enables them.
            State::Blake3(hasher) => {
                blake3::Hasher::update(hasher, data);
            }
            State::Sha256(hasher) => hasher.update(data),
            State::Sha384(hasher) => hasher.update(data),
            State::Sha512(hasher) => hasher.update(data),
            State::Sha1(hasher) => hasher.update(data),
            State::Md5(hasher) => hasher.update(data),
            State::Murmur3(hasher) => hasher.write(data),
        }
    }

    /// How many bytes of contents have been hashed.
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// The digest of the contents, or `None` if they weren't the size given to [`Hasher::new`].
    pub(crate) fn finish(self) -> Option<Digest> {
        if self.size != self.expected_size {
            return None;
        }
        let hash = match self.state {
            State::Blake3(hasher) => blake3::Hasher::finalize(&hasher).to_hex().to_string(),
            State::Sha256(hasher) => hex::encode(hasher.finalize()),
            State::Sha384(hasher) => hex::encode(hasher.finalize()),
            State::Sha512(hasher) => hex::encode(hasher.finalize()),
            State::Sha1(hasher) => hex::encode(hasher.finalize()),
            State::Md5(hasher) => hex::encode(hasher.finalize()),
            State::Murmur3(hasher) => {
                // REAPI doesn't say how to write the 128 bits in hex. Write the two 64-bit halves
                // in order, each little-endian, as Guava does and as the reference implementation
                // lays them out in memory.
                let (first, second) = hasher.finish128();
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&first.to_le_bytes());
                bytes[8..].copy_from_slice(&second.to_le_bytes());
                hex::encode(bytes)
            }
        };
        Some(Digest {
            hash,
            size_bytes: i64::try_from(self.size).ok()?,
        })
    }
}

/// The digest of `data` under `function`.
pub(crate) fn digest_of(function: DigestFunction, data: &[u8]) -> Result<Digest, Unsupported> {
    let mut hasher = Hasher::new(function, data.len() as u64)?;
    hasher.update(data);
    Ok(hasher
        .finish()
        .expect("the contents are the size the hasher expects"))
}

/// The digest under `function` of the file at `path`, which is read on a blocking thread.
pub(crate) async fn digest_file(path: PathBuf, function: DigestFunction) -> io::Result<Digest> {
    let digest = tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Hasher::new(function, file.metadata()?.len())?;
        let mut buffer = vec![0; FILE_BUFFER_SIZE];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => hasher.update(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        hasher.finish().ok_or_else(|| {
            io::Error::other(format!(
                "`{}` changed size while razel computed its digest",
                path.display()
            ))
        })
    });
    digest.await.map_err(io::Error::other)?
}

/// Formats a digest as Bazel does in messages: `hash/size`.
pub(crate) fn display(digest: &Digest) -> impl fmt::Display + '_ {
    fmt::from_fn(move |formatter| write!(formatter, "{}/{}", digest.hash, digest.size_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(function: DigestFunction, data: &[u8]) -> String {
        digest_of(function, data).unwrap().hash
    }

    #[test]
    fn digests_match_known_answers() {
        // From `shasum`, `md5`, `git hash-object` and the `blake3` crate. The MurmurHash3 values
        // agree with the `murmur3` crate.
        for (function, empty, hello) in [
            (
                DigestFunction::Blake3,
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
                "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f",
            ),
            (
                DigestFunction::Sha256,
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
            ),
            (
                DigestFunction::Sha384,
                "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da\
                 274edebfe76f65fbd51ad2f14898b95b",
                "59e1748777448c69de6b800d7a33bbfb9ff1b463e44354c3553bcdb9c666fa90\
                 125a3c79f90397bdf5f6a13de828684f",
            ),
            (
                DigestFunction::Sha512,
                "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
                 47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
                "9b71d224bd62f3785d96d46ad3ea3d73319bfbc2890caadae2dff72519673ca7\
                 2323c3d99ba5c11d7c7acc6e14b8c5da0c4663475c2e5c3adef46f73bcdec043",
            ),
            (
                DigestFunction::Sha1,
                "da39a3ee5e6b4b0d3255bfef95601890afd80709",
                "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d",
            ),
            (
                DigestFunction::Gitsha1,
                "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
                "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0",
            ),
            (
                DigestFunction::Md5,
                "d41d8cd98f00b204e9800998ecf8427e",
                "5d41402abc4b2a76b9719d911017c592",
            ),
            (
                DigestFunction::Murmur3,
                "00000000000000000000000000000000",
                "029bbd41b3a7d8cb191dae486a901e5b",
            ),
        ] {
            assert_eq!(hash(function, b""), empty, "{function:?}");
            assert_eq!(hash(function, b"hello"), hello, "{function:?}");
            assert_eq!(digest_of(function, b"hello").unwrap().size_bytes, 5);
        }
        // Guava's known values: halves 0x629942693e10f867 and 0x92db0b82baeb5347, and
        // 0xe34bbc7bbc071b6c and 0x7a433ca9c49a9347.
        assert_eq!(
            hash(DigestFunction::Murmur3, b"hell"),
            "67f8103e694299624753ebba820bdb92"
        );
        assert_eq!(
            hash(
                DigestFunction::Murmur3,
                b"The quick brown fox jumps over the lazy dog"
            ),
            "6c1b07bc7bbc4be347939ac4a93c437a"
        );
    }

    #[test]
    fn hashers_accept_contents_in_pieces() {
        // Long enough for BLAKE3 and SHA-2 to see several blocks, with odd-sized pieces.
        let data = (0..10_000)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        for function in SUPPORTED {
            let mut hasher = Hasher::new(function, data.len() as u64).unwrap();
            for piece in data.chunks(7).chain([&[][..]]) {
                hasher.update(piece);
            }
            assert_eq!(hasher.size(), data.len() as u64);
            assert_eq!(
                hasher.finish(),
                Some(digest_of(function, &data).unwrap()),
                "{function:?}"
            );
        }
    }

    #[test]
    fn hashers_reject_contents_of_other_sizes() {
        for function in SUPPORTED {
            let mut hasher = Hasher::new(function, 4).unwrap();
            hasher.update(b"hello");
            assert_eq!(hasher.finish(), None, "{function:?}");
            let mut hasher = Hasher::new(function, 6).unwrap();
            hasher.update(b"hello");
            assert_eq!(hasher.finish(), None, "{function:?}");
        }
    }

    #[test]
    fn some_digest_functions_are_unsupported() {
        for function in [
            DigestFunction::Unknown,
            DigestFunction::Sha256tree,
            DigestFunction::Vso,
        ] {
            assert_eq!(digest_of(function, b"").unwrap_err(), Unsupported(function));
            assert!(!SUPPORTED.contains(&function));
        }
        let error = io::Error::from(Unsupported(DigestFunction::Vso));
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), "razel can't compute VSO digests");
        assert!(
            PREFERRED
                .iter()
                .all(|function| SUPPORTED.contains(function))
        );
        assert_eq!(DEFAULT, DigestFunction::Blake3);
    }

    #[test]
    fn parses_bazel_and_reapi_names() {
        for (name, function) in [
            ("BLAKE3", DigestFunction::Blake3),
            ("blake3", DigestFunction::Blake3),
            ("SHA256", DigestFunction::Sha256),
            ("SHA-256", DigestFunction::Sha256),
            ("sha-1", DigestFunction::Sha1),
            ("Sha512", DigestFunction::Sha512),
            ("SHA-384", DigestFunction::Sha384),
            ("GITSHA1", DigestFunction::Gitsha1),
            ("md5", DigestFunction::Md5),
            ("MURMUR3", DigestFunction::Murmur3),
        ] {
            assert_eq!(parse(name).unwrap(), function, "{name}");
        }
        for name in ["", "UNKNOWN", "SHA256TREE", "VSO", "SHA3", "SHA-3"] {
            let error = parse(name).unwrap_err().to_string();
            assert!(error.contains("BLAKE3, SHA256"), "{name}: {error}");
        }
    }

    #[tokio::test]
    async fn digests_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        let data = vec![7; 3 * FILE_BUFFER_SIZE / 2];
        std::fs::write(&path, &data).unwrap();
        for function in SUPPORTED {
            assert_eq!(
                digest_file(path.clone(), function).await.unwrap(),
                digest_of(function, &data).unwrap(),
                "{function:?}"
            );
        }
        let error = digest_file(path.clone(), DigestFunction::Vso)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let error = digest_file(directory.path().join("missing"), DigestFunction::Sha256)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn digests_display_as_hash_and_size() {
        let digest = digest_of(DigestFunction::Sha256, b"hello").unwrap();
        assert_eq!(
            display(&digest).to_string(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824/5"
        );
    }
}
