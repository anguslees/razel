//! Versions of Bazel modules.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

/// The version of a Bazel module, in Bazel's relaxed form of SemVer.
///
/// A version is `RELEASE[-PRERELEASE][+BUILD]`. `RELEASE` and `PRERELEASE` are identifiers
/// separated by dots, and `BUILD` is ignored. Unlike in SemVer, a release has any number of
/// identifiers, which may have letters.
///
/// The empty version belongs to modules that are not in a registry: the root module, and modules
/// with a non-registry override. It is higher than every other version.
///
/// See <https://bazel.build/external/module#version_format>.
#[derive(Clone, Debug, Default)]
pub struct Version {
    /// `RELEASE[-PRERELEASE]`, which tells versions apart.
    normalized: String,
    release: Vec<Identifier>,
    prerelease: Vec<Identifier>,
}

/// A dot-separated part of a version. Its fields are in the order that compares identifiers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Identifier {
    /// Identifiers of digits alone are lower than the others.
    has_letters: bool,
    /// The number of an identifier of digits alone, otherwise zero.
    number: u64,
    text: String,
}

/// Why a string is not a version. These are Bazel's messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionError {
    Syntax(String),
    EmptyIdentifier(String),
    NumberTooLarge { version: String, identifier: String },
}

impl fmt::Display for VersionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(version) => {
                write!(formatter, "bad version (does not match regex): {version}")
            }
            Self::EmptyIdentifier(version) => {
                write!(
                    formatter,
                    "error parsing version: {version}: identifier is empty"
                )
            }
            Self::NumberTooLarge {
                version,
                identifier,
            } => write!(
                formatter,
                "error parsing version: {version}: numeric version segment is too large: \
                 {identifier}"
            ),
        }
    }
}

impl std::error::Error for VersionError {}

impl Version {
    /// The version of modules that are not in a registry.
    pub const EMPTY: Version = Version {
        normalized: String::new(),
        release: Vec::new(),
        prerelease: Vec::new(),
    };

    pub fn parse(version: &str) -> Result<Self, VersionError> {
        if version.is_empty() {
            return Ok(Self::EMPTY);
        }
        let syntax = || VersionError::Syntax(version.to_owned());
        let alphanumeric_or = |allowed: &'static str| {
            move |part: &str| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || allowed.contains(c))
            }
        };

        // Like Bazel's `([a-zA-Z0-9.]+)(?:-([a-zA-Z0-9.-]+))?(?:\+[a-zA-Z0-9.-]+)?`.
        let (main, build) = match version.split_once('+') {
            Some((main, build)) => (main, Some(build)),
            None => (version, None),
        };
        let (release, prerelease) = match main.split_once('-') {
            Some((release, prerelease)) => (release, Some(prerelease)),
            None => (main, None),
        };
        if !alphanumeric_or(".")(release)
            || !prerelease.is_none_or(alphanumeric_or(".-"))
            || !build.is_none_or(alphanumeric_or(".-"))
        {
            return Err(syntax());
        }

        let identifiers = |part: &str| {
            part.split('.')
                .map(|identifier| Identifier::parse(identifier, version))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            normalized: main.to_owned(),
            release: identifiers(release)?,
            prerelease: prerelease.map(identifiers).transpose()?.unwrap_or_default(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.normalized.is_empty()
    }

    /// The version without its build metadata. It is empty for the empty version.
    pub fn as_str(&self) -> &str {
        &self.normalized
    }

    /// The version as Bazel shows it next to a module's name, with `_` for the empty version.
    pub fn or_underscore(&self) -> &str {
        if self.is_empty() {
            "_"
        } else {
            &self.normalized
        }
    }
}

impl Identifier {
    fn parse(identifier: &str, version: &str) -> Result<Self, VersionError> {
        if identifier.is_empty() {
            return Err(VersionError::EmptyIdentifier(version.to_owned()));
        }
        let has_letters = !identifier.bytes().all(|byte| byte.is_ascii_digit());
        let number = if has_letters {
            0
        } else {
            identifier
                .parse()
                .map_err(|_| VersionError::NumberTooLarge {
                    version: version.to_owned(),
                    identifier: identifier.to_owned(),
                })?
        };
        Ok(Self {
            has_letters,
            number,
            text: identifier.to_owned(),
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.normalized)
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.normalized == other.normalized
    }
}

impl Eq for Version {}

impl Hash for Version {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.normalized.hash(state);
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        // The empty version is the highest, and a prerelease is lower than its release.
        (self.is_empty().cmp(&other.is_empty()))
            .then_with(|| self.release.cmp(&other.release))
            .then_with(|| self.prerelease.is_empty().cmp(&other.prerelease.is_empty()))
            .then_with(|| self.prerelease.cmp(&other.prerelease))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn version(version: &str) -> Version {
        Version::parse(version).unwrap()
    }

    #[test]
    fn orders_versions_like_bazel() {
        // Each version is lower than the next.
        let ascending = [
            "1.0-1",
            "1.0-alpha",
            "1.0-alpha.1",
            "1.0-alpha.beta",
            "1.0-beta.2",
            "1.0-beta.11",
            "1.0-rc.1",
            "1.0-rc1",
            "1.0",
            "1.0.0-rc",
            "1.0.0",
            "1.01",
            "1.1",
            "1.2",
            "1.10",
            "1.10.bcr.2",
            "1.10.bcr.10",
            "1.A",
            "1.a",
            "1.a1",
            "1.a10",
            "1.a2",
            "1.b",
            "2.0",
            "2024-07-02.bcr.1",
            "20250814.1",
            "",
        ];
        for (index, lower) in ascending.iter().enumerate() {
            assert_eq!(version(lower), version(lower));
            assert_eq!(version(lower).cmp(&version(lower)), Ordering::Equal);
            for higher in &ascending[index + 1..] {
                assert!(version(lower) < version(higher), "{lower} < {higher}");
                assert!(version(higher) > version(lower), "{higher} > {lower}");
                assert_ne!(version(lower), version(higher));
            }
        }
    }

    #[test]
    fn build_metadata_is_ignored() {
        assert_eq!(version("1.0+build.5"), version("1.0"));
        assert_eq!(version("1.0-rc.1+a-b").as_str(), "1.0-rc.1");
        assert_eq!(version("1.0+build").to_string(), "1.0");
        // Unlike in SemVer, these differ.
        assert_ne!(version("1.0"), version("1.0.0"));
        assert_ne!(version("1.01"), version("1.1"));
    }

    #[test]
    fn empty_version() {
        assert!(version("").is_empty());
        assert_eq!(version(""), Version::EMPTY);
        assert_eq!(Version::default(), Version::EMPTY);
        assert_eq!(version("").to_string(), "");
        assert_eq!(version("").or_underscore(), "_");
        assert_eq!(version("1.2").or_underscore(), "1.2");
    }

    #[test]
    fn accepts_bazel_versions() {
        for valid in [
            "v1.0",
            "1.0--",
            "18446744073709551615",
            "0.0.0-20241220-5e258e33",
            "1.3.1.bcr.5",
            "2024-07-02",
        ] {
            assert!(Version::parse(valid).is_ok(), "{valid}");
        }
    }

    #[test]
    fn rejects_what_bazel_rejects() {
        for invalid in ["1.0-", "-1", "1_0", "1.0+", "1.0+a+b", "1 0", "é", "+1"] {
            assert_eq!(
                Version::parse(invalid),
                Err(VersionError::Syntax(invalid.to_owned())),
                "{invalid}"
            );
        }
        assert_eq!(
            Version::parse("1_0").unwrap_err().to_string(),
            "bad version (does not match regex): 1_0"
        );

        for invalid in ["1..0", ".1", "1.", "1.0-a..b"] {
            assert_eq!(
                Version::parse(invalid),
                Err(VersionError::EmptyIdentifier(invalid.to_owned())),
                "{invalid}"
            );
        }
        assert_eq!(
            Version::parse("1..0").unwrap_err().to_string(),
            "error parsing version: 1..0: identifier is empty"
        );

        assert_eq!(
            Version::parse("1.18446744073709551616")
                .unwrap_err()
                .to_string(),
            "error parsing version: 1.18446744073709551616: numeric version segment is too \
             large: 18446744073709551616"
        );
    }

    proptest! {
        /// Versions that are equal are the ones that compare as equal, and SemVer versions
        /// compare as in SemVer.
        #[test]
        fn ordering_agrees_with_equality_and_semver(
            a in "[0-9]{1,2}(\\.[0-9a]{1,2}){0,2}(-[0-9a]{1,2}(\\.[0-9a]{1,2})?)?",
            b in "[0-9]{1,2}(\\.[0-9a]{1,2}){0,2}(-[0-9a]{1,2}(\\.[0-9a]{1,2})?)?",
        ) {
            let (left, right) = (version(&a), version(&b));
            prop_assert_eq!(left == right, left.cmp(&right) == Ordering::Equal);
            prop_assert_eq!(left.cmp(&right), right.cmp(&left).reverse());
        }

        #[test]
        fn semver_releases_compare_numerically(
            a in proptest::collection::vec(0u32..1000, 3),
            b in proptest::collection::vec(0u32..1000, 3),
        ) {
            let text = |parts: &[u32]| {
                parts.iter().map(u32::to_string).collect::<Vec<_>>().join(".")
            };
            prop_assert_eq!(version(&text(&a)).cmp(&version(&text(&b))), a.cmp(&b));
        }
    }
}
