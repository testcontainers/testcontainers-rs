use std::fmt;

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
/// and formatting do not contact a registry or validate Docker reference syntax.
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
