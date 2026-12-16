use super::env::Command;
use crate::{ContainerRequest, Image};

/// Automatic cleanup of a successfully initialized container.
/// Startup rollback is separate: even persistent containers must finish setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupPolicy {
    OnDrop,
    #[cfg(feature = "reusable-containers")]
    OnInterrupt,
    #[cfg(feature = "reusable-containers")]
    Persistent,
    Keep,
}

impl CleanupPolicy {
    pub(crate) fn for_request<I: Image>(command: Command, _request: &ContainerRequest<I>) -> Self {
        match command {
            Command::Keep => Self::Keep,
            Command::Remove => {
                #[cfg(feature = "reusable-containers")]
                {
                    match _request.reuse() {
                        crate::ReuseDirective::Never => Self::OnDrop,
                        crate::ReuseDirective::CurrentSession => Self::OnInterrupt,
                        crate::ReuseDirective::Always => Self::Persistent,
                    }
                }
                #[cfg(not(feature = "reusable-containers"))]
                Self::OnDrop
            }
        }
    }

    pub(crate) fn remove_on_drop(self) -> bool {
        match self {
            Self::OnDrop => true,
            #[cfg(feature = "reusable-containers")]
            Self::OnInterrupt | Self::Persistent => false,
            Self::Keep => false,
        }
    }

    #[cfg(feature = "watchdog")]
    pub(crate) fn remove_on_interrupt(self) -> bool {
        match self {
            Self::OnDrop => true,
            #[cfg(feature = "reusable-containers")]
            Self::OnInterrupt => true,
            #[cfg(feature = "reusable-containers")]
            Self::Persistent => false,
            Self::Keep => false,
        }
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) fn retain_networks(self) -> bool {
        match self {
            Self::OnInterrupt | Self::Persistent => true,
            Self::OnDrop | Self::Keep => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GenericImage;

    #[test]
    fn ordinary_containers_follow_the_global_command() {
        let request = ContainerRequest::from(GenericImage::new("alpine", "3.22"));
        assert_eq!(
            CleanupPolicy::for_request(Command::Remove, &request),
            CleanupPolicy::OnDrop
        );
        assert_eq!(
            CleanupPolicy::for_request(Command::Keep, &request),
            CleanupPolicy::Keep
        );
    }

    #[cfg(feature = "reusable-containers")]
    #[test]
    fn keep_overrides_every_reuse_directive() {
        use crate::{ImageExt, ReuseDirective};

        for (directive, policy) in [
            (ReuseDirective::Never, CleanupPolicy::OnDrop),
            (ReuseDirective::CurrentSession, CleanupPolicy::OnInterrupt),
            (ReuseDirective::Always, CleanupPolicy::Persistent),
        ] {
            let request = GenericImage::new("alpine", "3.22").with_reuse(directive);
            assert_eq!(
                CleanupPolicy::for_request(Command::Remove, &request),
                policy
            );
            assert_eq!(
                CleanupPolicy::for_request(Command::Keep, &request),
                CleanupPolicy::Keep
            );
        }
    }
}
