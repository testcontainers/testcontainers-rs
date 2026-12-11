use std::{fmt, str::FromStr};

/// Selects image content by tag, digest, or a tag annotated with a digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSelection {
    /// A mutable tag, formatted as `name:tag`.
    Tag(String),
    /// A digest including its algorithm, formatted as `name@digest`.
    Digest(String),
    /// A descriptive tag and authoritative digest, formatted as `name:tag@digest`.
    TagAndDigest { tag: String, digest: String },
}

impl ImageSelection {
    /// Interprets the legacy tag input, preserving `tag@digest` references.
    /// Docker validates the resulting reference when pulling or creating a container.
    pub fn from_tag(tag: impl Into<String>) -> Self {
        let tag = tag.into();
        match tag.split_once('@') {
            Some((tag, digest)) => Self::TagAndDigest {
                tag: tag.to_owned(),
                digest: digest.to_owned(),
            },
            None => Self::Tag(tag),
        }
    }
}

/// An image name and its content selection. The name may include a registry,
/// port, and namespace, but excludes tag and digest.
///
/// This is a structural representation, not a validated reference. Construction
/// with `new` and formatting do not validate Docker reference syntax.
/// Parsing with `str::parse` checks syntax without contacting a registry.
/// Docker reports invalid references when the request is pulled or created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReference {
    name: String,
    selection: ImageSelection,
}

impl ImageReference {
    /// Combines a name and selection without normalization or validation.
    pub fn new(name: impl Into<String>, selection: ImageSelection) -> Self {
        Self {
            name: name.into(),
            selection,
        }
    }

    pub(crate) fn into_parts(self) -> (String, ImageSelection) {
        (self.name, self.selection)
    }

    /// Image name, including any explicit registry, port, and namespace.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The complete content selection.
    pub fn selection(&self) -> &ImageSelection {
        &self.selection
    }
}

impl fmt::Display for ImageReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.selection {
            ImageSelection::Tag(tag) => write!(f, "{}:{tag}", self.name),
            ImageSelection::Digest(digest) => write!(f, "{}@{digest}", self.name),
            ImageSelection::TagAndDigest { tag, digest } => {
                write!(f, "{}:{tag}@{digest}", self.name)
            }
        }
    }
}

/// A failure to parse a complete Docker image reference.
#[derive(Debug, thiserror::Error)]
pub enum ParseImageReferenceError {
    /// The reference does not follow Docker reference syntax.
    #[error("invalid image reference at byte {position}: {detail}")]
    Syntax { position: usize, detail: String },
    /// The digest encoding or length does not match its algorithm.
    #[error("invalid image digest: {detail}")]
    Digest { detail: String },
}

impl FromStr for ImageReference {
    type Err = ParseImageReferenceError;

    /// Parses a complete reference, preserving its name without registry expansion.
    /// A name without a tag or digest selects `latest`, following Docker's convention.
    ///
    /// ```
    /// use testcontainers::core::{ImageReference, ImageSelection};
    /// let reference: ImageReference = "localhost:5000/team/redis:7.4".parse()?;
    /// assert_eq!(reference.name(), "localhost:5000/team/redis");
    /// assert_eq!(reference.selection(), &ImageSelection::Tag("7.4".into()));
    /// # Ok::<(), testcontainers::core::ParseImageReferenceError>(())
    /// ```
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        use container_image_dist_ref::{
            digest::{Compliance, Standard},
            ImgRef,
        };
        let parsed = ImgRef::new(input).map_err(|error| ParseImageReferenceError::Syntax {
            position: usize::from(error.index()),
            detail: format!("{:?}", error.kind()),
        })?;
        if let Some(digest) = parsed.digest() {
            if !digest.compliance().compliant_with(Standard::Distribution) {
                return Err(ParseImageReferenceError::Digest {
                    detail: "digest must follow Docker distribution syntax".into(),
                });
            }
            digest
                .encoded()
                .validate_algorithm(&digest.algorithm(), Compliance::Distribution)
                .map_err(|error| ParseImageReferenceError::Digest {
                    detail: format!("{:?}", error.kind()),
                })?;
        }
        let selection = match (parsed.tag(), parsed.digest()) {
            (Some(tag), Some(digest)) => ImageSelection::TagAndDigest {
                tag: tag.into(),
                digest: digest.to_str().into(),
            },
            (None, Some(digest)) => ImageSelection::Digest(digest.to_str().into()),
            (Some(tag), None) => ImageSelection::Tag(tag.into()),
            (None, None) => ImageSelection::Tag("latest".into()),
        };
        Ok(Self::new(parsed.name().to_str(), selection))
    }
}
