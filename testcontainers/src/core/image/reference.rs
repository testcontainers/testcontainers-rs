use std::fmt;

/// Selects image content by tag, digest, or a tag annotated with a digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSelector {
    Tag(String),
    Digest(String),
    TagAndDigest { tag: String, digest: String },
}

impl ImageSelector {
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

/// A repository (including an optional registry) and its content selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReference {
    repository: String,
    selector: ImageSelector,
}

impl ImageReference {
    pub fn new(repository: impl Into<String>, selector: ImageSelector) -> Self {
        Self {
            repository: repository.into(),
            selector,
        }
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }
    pub fn selector(&self) -> &ImageSelector {
        &self.selector
    }
}

impl fmt::Display for ImageReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.selector {
            ImageSelector::Tag(tag) => write!(f, "{}:{tag}", self.repository),
            ImageSelector::Digest(digest) => write!(f, "{}@{digest}", self.repository),
            ImageSelector::TagAndDigest { tag, digest } => {
                write!(f, "{}:{tag}@{digest}", self.repository)
            }
        }
    }
}
