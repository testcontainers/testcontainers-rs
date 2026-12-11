use std::fmt;

/// Selects image content by tag, digest, or a tag annotated with a digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSelection {
    /// A mutable tag, formatted as `repository:tag`.
    Tag(String),
    /// A digest including its algorithm, formatted as `repository@digest`.
    Digest(String),
    /// A descriptive tag and authoritative digest, formatted as `repository:tag@digest`.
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

/// A repository (including an optional registry) and its content selection.
///
/// This is a structural representation, not a validated reference. Construction
/// and formatting do not contact a registry or validate Docker reference syntax.
/// Docker reports invalid references when the request is pulled or created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReference {
    repository: String,
    selection: ImageSelection,
}

impl ImageReference {
    /// Combines a repository and selection without normalization or validation.
    pub fn new(repository: impl Into<String>, selection: ImageSelection) -> Self {
        Self {
            repository: repository.into(),
            selection,
        }
    }

    /// Repository path, including any explicit registry and port.
    pub fn repository(&self) -> &str {
        &self.repository
    }
    /// The complete content selection.
    pub fn selection(&self) -> &ImageSelection {
        &self.selection
    }
}

impl fmt::Display for ImageReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.selection {
            ImageSelection::Tag(tag) => write!(f, "{}:{tag}", self.repository),
            ImageSelection::Digest(digest) => write!(f, "{}@{digest}", self.repository),
            ImageSelection::TagAndDigest { tag, digest } => {
                write!(f, "{}:{tag}@{digest}", self.repository)
            }
        }
    }
}
